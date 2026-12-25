use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::{
    codec::{DeadlineMissEvidence, DecodeTiming},
    SendCodec, Stats,
};

const SAMPLE_INTERVAL: Duration = Duration::from_millis(250);
const STABLE_INTERVAL: Duration = Duration::from_secs(10);
const DEGRADED_INTERVAL: Duration = Duration::from_secs(2);
const RECOVERY_TIME: Duration = Duration::from_millis(750);
const SPIKE_PERMILLE: u16 = 50;
const RECOVERED_PERMILLE: u16 = 20;
const STAGE_MAX_AGE_MS: u32 = 1_500;

/// Publishes a value and sample time together without a lock.
#[derive(Default)]
pub(crate) struct StageSample(AtomicU64);

impl StageSample {
    pub(crate) fn record(&self, now_ms: u64, value: u32) {
        if let (Ok(now_ms), Some(nonzero)) = (u32::try_from(now_ms), value.checked_add(1)) {
            self.0.store(
                (u64::from(now_ms) << 32) | u64::from(nonzero),
                Ordering::Relaxed,
            );
        }
    }

    fn observation(&self, now_ms: u64) -> Option<(u32, u32)> {
        let sample = self.0.load(Ordering::Relaxed);
        let observed_ms = (sample >> 32) as u32;
        if now_ms.checked_sub(u64::from(observed_ms))? > u64::from(STAGE_MAX_AGE_MS) {
            return None;
        }
        Some((observed_ms, (sample as u32).checked_sub(1)?))
    }

    pub(crate) fn latest(&self, now_ms: u64) -> Option<u32> {
        self.observation(now_ms).map(|(_, value)| value)
    }

    pub(crate) fn latest_with_age(&self, now_ms: u64) -> Option<(u32, u32)> {
        self.observation(now_ms)
            .map(|(at, value)| (value, (now_ms - u64::from(at)) as u32))
    }

    pub(crate) fn clear(&self) {
        self.0.store(0, Ordering::Relaxed);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ReceiveStage {
    decode_us: u32,
    wait_us: u32,
    deadline_from_intake_us: i32,
    worker_offset_us: i32,
    hold_us: u32,
    buffered_packets: u8,
    age_ms: u32,
}

/// The receive worker publishes the timestamps and queue state from one original packet.
/// The decode duration is wall time spent inside the codec call, including preemption.
#[derive(Default)]
pub(crate) struct ReceiveStageSample {
    version: AtomicU64,
    timing: AtomicU64,
    waiting: AtomicU64,
    scheduler: AtomicU64,
}

impl ReceiveStageSample {
    fn words(start: Instant, timing: DecodeTiming) -> Option<[u64; 3]> {
        let DecodeTiming {
            elapsed,
            observed_at,
            received_at,
            deadline,
            hold,
            buffered_packets,
        } = timing;
        let observed_ms =
            u32::try_from(observed_at.checked_duration_since(start)?.as_millis()).ok()?;
        let decode = u32::try_from(elapsed.as_micros()).ok()?.checked_add(1)?;
        let wait =
            u32::try_from(observed_at.checked_duration_since(received_at)?.as_micros()).ok()?;
        let offset_us = |at: Instant, from: Instant| {
            let offset = if let Some(after) = at.checked_duration_since(from) {
                after.as_micros() as i128
            } else {
                -(from.duration_since(at).as_micros() as i128)
            };
            i32::try_from(offset).ok()
        };
        let schedule = || {
            let worker_offset = offset_us(observed_at, deadline)?;
            let lead = offset_us(deadline, received_at)?;
            let hold = u32::try_from(hold.as_micros())
                .ok()
                .filter(|us| *us <= 0xff_ffff)?;
            let depth = u8::try_from(buffered_packets).ok()?;
            let packed =
                (u64::from(worker_offset as u32) << 32) | (u64::from(hold) << 8) | u64::from(depth);
            Some((lead, packed))
        };
        // A selected original always has nonzero depth. Leaving its field at
        // zero suppresses an unrepresentable schedule while keeping base timing.
        let (lead, scheduler) = schedule().unwrap_or_default();
        Some([
            (u64::from(observed_ms) << 32) | u64::from(decode),
            (u64::from(wait) << 32) | u64::from(lead as u32),
            scheduler,
        ])
    }

    fn publish(&self, [timing, waiting, scheduler]: [u64; 3]) {
        // Only the receive worker writes or clears this sample. Sequentially
        // consistent operations bracket the words in a single order so a
        // reader can omit an overlapping write without taking a lock or retrying.
        self.version.fetch_add(1, Ordering::SeqCst);
        self.timing.store(timing, Ordering::SeqCst);
        self.waiting.store(waiting, Ordering::SeqCst);
        self.scheduler.store(scheduler, Ordering::SeqCst);
        self.version.fetch_add(1, Ordering::SeqCst);
    }

    pub(crate) fn record(&self, start: Instant, timing: DecodeTiming) {
        if let Some(words) = Self::words(start, timing) {
            self.publish(words);
        }
    }

    pub(crate) fn latest(&self, now_ms: u64) -> Option<ReceiveStage> {
        let version = self.version.load(Ordering::SeqCst);
        if version & 1 != 0 {
            return None;
        }
        let timing = self.timing.load(Ordering::SeqCst);
        let waiting = self.waiting.load(Ordering::SeqCst);
        let scheduler = self.scheduler.load(Ordering::SeqCst);
        if self.version.load(Ordering::SeqCst) != version {
            return None;
        }
        let age_ms = now_ms.checked_sub(timing >> 32)?;
        if age_ms > u64::from(STAGE_MAX_AGE_MS) {
            return None;
        }
        Some(ReceiveStage {
            decode_us: (timing as u32).checked_sub(1)?,
            wait_us: (waiting >> 32) as u32,
            deadline_from_intake_us: waiting as i32,
            worker_offset_us: (scheduler >> 32) as i32,
            hold_us: (scheduler as u32) >> 8,
            buffered_packets: scheduler as u8,
            age_ms: age_ms as u32,
        })
    }

    pub(crate) fn clear(&self) {
        self.publish([0; 3]);
    }
}

#[cfg(feature = "audio-latency")]
#[derive(Default)]
pub(crate) struct StageBounds(StageSample);

#[cfg(feature = "audio-latency")]
impl StageBounds {
    pub(crate) fn record(&self, now_ms: u64, elapsed_ns: u64, uncertainty_ns: u64) {
        // Store both bounds atomically in 100 us units and round outward.
        let lower = elapsed_ns.saturating_sub(uncertainty_ns) / 100_000;
        let upper = elapsed_ns.saturating_add(uncertainty_ns).div_ceil(100_000);
        if let (Ok(lower), Ok(upper)) = (u16::try_from(lower), u16::try_from(upper)) {
            self.0
                .record(now_ms, (u32::from(upper) << 16) | u32::from(lower));
        }
    }

    pub(crate) fn latest(&self, now_ns: u64, capture_after_ns: u64) -> Option<(u32, u32)> {
        let (capture_ms, sample) = self.0.observation(now_ns / 1_000_000)?;
        // Round the route-change fence upward so a source timestamp from the
        // preceding route cannot survive millisecond truncation.
        (u64::from(capture_ms) >= capture_after_ns.div_ceil(1_000_000))
            .then_some(((sample & 0xffff) * 100, (sample >> 16) * 100))
    }

    pub(crate) fn clear(&self) {
        self.0.clear();
    }
}

/// Local timing observations sampled with the peer state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TransitionAges {
    pub(crate) tx_audio_submit_age_ms: Option<u64>,
    pub(crate) rx_authenticated_audio_age_ms: Option<u64>,
    pub(crate) rx_liveness_control_age_ms: Option<u64>,
    pub(crate) rx_worker_iteration_gap_ms: Option<u64>,
}

/// Sender feedback decisions with fresh handled RTT and zero reported loss.
#[cfg(target_os = "linux")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ZeroLossRttDecisions {
    pub(crate) cuts: RttDecisionCounts,
    pub(crate) floor_clamps: RttDecisionCounts,
}

#[cfg(target_os = "linux")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct RttDecisionCounts {
    pub(crate) total: u64,
    // The remaining decisions have no qualified ingress comparison.
    pub(crate) comparable: u64,
    // Handled RTT exceeded the previous floor's clear limit; ingress did not.
    pub(crate) ingress_clear: u64,
}

#[cfg(target_os = "linux")]
impl ZeroLossRttDecisions {
    pub(crate) fn record(&mut self, reduced: bool, ingress_clear: Option<bool>) {
        let counts = if reduced {
            &mut self.cuts
        } else {
            &mut self.floor_clamps
        };
        counts.total = counts.total.saturating_add(1);
        if let Some(ingress_clear) = ingress_clear {
            counts.comparable = counts.comparable.saturating_add(1);
            counts.ingress_clear = counts.ingress_clear.saturating_add(u64::from(ingress_clear));
        }
    }
}

/// Cumulative codec, render and receive scheduling counters for one native session.
#[derive(Clone, Copy, Debug, Default)]
pub struct AudioEvidence {
    #[cfg(target_os = "linux")]
    pub(crate) sent_loss: Option<((SendCodec, u32), crate::SenderLossDiagnostic)>,
    // Successful codec primary handoffs over the session lifetime.
    #[cfg(not(target_os = "android"))]
    pub(crate) codec_primary_packets: u64,
    // Successful socket handoffs, including fixed IP/UDP headers, encryption,
    // codec headers and timing tags; excludes link-layer and control traffic.
    pub(crate) primary_wire_bytes: u64,
    // Subset of primary_wire_bytes, including the history-format prefix.
    pub(crate) history_payload_bytes: u64,
    pub(crate) repeat_wire_bytes: u64,
    pub(crate) repeat_packets: u64,
    // Explicit deadline checks only; fresh-audio/source cancellations excluded.
    pub(crate) repeat_deadline_expired: u64,
    pub(crate) original_frames: u64,
    pub(crate) fec_frames: u64,
    // Valid decoded source by exact-repair mechanism, not device presentation.
    pub(crate) repeat_frames: u64,
    pub(crate) history_frames: u64,
    // Subset of repeat_frames + history_frames whose carrier arrived too late.
    pub(crate) repair_after_deadline_frames: u64,
    pub(crate) plc_frames: u64,
    /// Distinct accepted 10 ms source slots purged by reanchor or direct expiry.
    pub(crate) reorder_discarded_slots: u64,
    // Subset retired by the output-admission expiry gate; reanchor can also
    // purge old blocks, so the difference is not a capacity-pressure diagnosis.
    pub(crate) direct_expiry_discarded_slots: u64,
    pub(crate) retired_silent_frames: u64,
    /// PCM frames rendered to the selected playback route.
    pub render_pcm_frames: u64,
    pub(crate) render_starved_frames: u64,
    pub(crate) render_priming_frames: u64,
    /// Deliberate PCM retirement before the Session first claims source output.
    pub(crate) render_startup_discarded_frames: u64,
    pub(crate) receive_worker_stall_us: u64,
    pub(crate) capture_fifo_frames: usize,
    pub(crate) playout_target_frames: usize,
    pub(crate) tx_packet_ms: Option<u32>,
    pub(crate) tx_encode_us: Option<u32>,
    pub(crate) rx_decode: Option<ReceiveStage>,
    // Corrected original-delivery cohort rate and oldest observation age.
    pub(crate) rx_quality: Option<(u16, u32)>,
    pub(crate) tx_capture_to_encode_us: Option<(u32, u32)>,
    pub(crate) capture_callback_conflict_frames: u64,
    pub(crate) render_callback_conflict_frames: u64,
    pub(crate) deadline_misses: DeadlineMissEvidence,
}

#[derive(Clone, Copy, Default)]
struct Counters {
    sent: u64,
    received: u64,
    lost: u64,
    late: u64,
    underruns: u64,
    capture_drops: u64,
    playback_drops: u64,
    recovery_spliced: u64,
}

impl Counters {
    fn from_stats(stats: &Stats) -> Self {
        Self {
            sent: stats.sent_packets,
            received: stats.received_packets,
            lost: stats.lost_packets,
            late: stats.late_packets,
            underruns: stats.playback_underruns,
            capture_drops: stats.dropped_capture_frames,
            playback_drops: stats.dropped_playback_frames,
            recovery_spliced: stats.playback_recovery_spliced_frames,
        }
    }

    fn since(self, previous: Self) -> Self {
        Self {
            sent: self.sent.saturating_sub(previous.sent),
            received: self.received.saturating_sub(previous.received),
            lost: self.lost.saturating_sub(previous.lost),
            late: self.late.saturating_sub(previous.late),
            underruns: self.underruns.saturating_sub(previous.underruns),
            capture_drops: self.capture_drops.saturating_sub(previous.capture_drops),
            playback_drops: self.playback_drops.saturating_sub(previous.playback_drops),
            recovery_spliced: self
                .recovery_spliced
                .saturating_sub(previous.recovery_spliced),
        }
    }

    fn inbound_error(self) -> Option<u16> {
        let bad = u128::from(self.lost) + u128::from(self.late);
        let total = u128::from(self.received) + bad;
        // Individual late packets are useful diagnostics but not a reliable rate.
        (total >= 4).then(|| ((bad * 1_000 + total / 2) / total) as u16)
    }
}

#[derive(Default)]
pub struct AudioDiagnostics {
    started: Option<Instant>,
    sampled: Option<Instant>,
    emitted: Option<Instant>,
    recovery_emitted: Option<Instant>,
    recovery_active: bool,
    counters: Counters,
    evidence: AudioEvidence,
    activity_since_emit: bool,
    linked: bool,
    degraded: bool,
    stable_since: Option<Instant>,
    peak_error: Option<u16>,
    last_rtt: Option<f32>,
}

/// A record suitable for a platform debug log. No network or media identifiers are retained.
pub struct AudioDiagnostic {
    event: &'static str,
    reason: &'static str,
    elapsed: Duration,
    interval: Duration,
    counts: Counters,
    totals: Counters,
    tx_signal_packets: u64,
    rx_signal_packets: u64,
    transition_ages: TransitionAges,
    evidence: AudioEvidence,
    receive_worker_stall_us: u64,
    capture_callback_conflict_frames: u64,
    render_callback_conflict_frames: u64,
    deadline_missing_slots_delta: u64,
    deadline_miss_runs_delta: u64,
    deadline_miss_multi_slot_runs_delta: u64,
    inbound_error: Option<u16>,
    peer_error: Option<u16>,
    quality_error: Option<u16>,
    peak_error: Option<u16>,
    rtt_ms: Option<f32>,
    queue_frames: usize,
    recovery_pending_frames: usize,
    lc3_target_bps: Option<u32>,
    tx_audio_encoding: Option<(SendCodec, u32)>,
}

impl fmt::Display for AudioDiagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // -1 distinguishes unmeasured fields from a measured zero.
        let metric = |value: Option<u16>| value.map_or(-1, i32::from);
        write!(f,
            "event={} reason={} session_ms={} window_ms={} tx_packets={} rx_packets={} rx_lost={} rx_late={} rx_error_permille={} tx_peer_sample_error_permille={} link_sample_error_permille={} episode_peak_error_permille={} rtt_ms={:.1} pcm_queue_frames={} playback_recovery_pending_frames={} playback_recovery_spliced_frames_delta={} underruns={} capture_drop_frames={} playback_drop_frames={} tx_lc3_target_bps={}",
            self.event, self.reason, self.elapsed.as_millis(), self.interval.as_millis(),
            self.counts.sent, self.counts.received, self.counts.lost, self.counts.late,
            metric(self.inbound_error), metric(self.peer_error), metric(self.quality_error), metric(self.peak_error),
            self.rtt_ms.unwrap_or(-1.0), self.queue_frames, self.recovery_pending_frames,
            self.counts.recovery_spliced, self.counts.underruns,
            self.counts.capture_drops, self.counts.playback_drops, self.lc3_target_bps.map_or(-1, i64::from),
        )?;
        #[cfg(target_os = "linux")]
        {
            // Age at journal formatting, including suspend, even if the last
            // consumed input is older than the limit for admitting new feedback.
            let loss = self.evidence.sent_loss
                .filter(|(encoding, _)| Some(*encoding) == self.tx_audio_encoding)
                .map(|(_, loss)| loss)
                .unwrap_or_default();
            let consumed = loss.consumed;
            let age = consumed.and_then(|(_, at)| crate::evidence_time::age_now()?.elapsed(at));
            write!(f, " tx_control_loss_permille={} tx_control_loss_age_ms={} tx_opus_expected_loss_pct={}",
                metric(consumed.map(|(loss, _)| loss)),
                age.map_or(-1, |age| age.as_millis() as i128),
                loss.opus_expected_loss_pct.map_or(-1, i32::from),
            )?;
            let log_counts = |counts: Option<RttDecisionCounts>| {
                counts.map_or([-1; 3], |counts| {
                    [counts.total, counts.comparable, counts.ingress_clear].map(i128::from)
                })
            };
            let [cuts, cuts_comparable, cuts_ingress_clear] =
                log_counts(loss.rtt_decisions.map(|decisions| decisions.cuts));
            let [clamps, clamps_comparable, clamps_ingress_clear] =
                log_counts(loss.rtt_decisions.map(|decisions| decisions.floor_clamps));
            write!(f,
                " tx_zero_loss_rtt_cuts_total={} tx_zero_loss_rtt_cuts_comparable_total={} tx_zero_loss_rtt_cuts_ingress_clear_total={} tx_zero_loss_rtt_floor_clamps_total={} tx_zero_loss_rtt_floor_clamps_comparable_total={} tx_zero_loss_rtt_floor_clamps_ingress_clear_total={}",
                cuts, cuts_comparable, cuts_ingress_clear, clamps, clamps_comparable, clamps_ingress_clear,
            )?;
        }
        if let Some((codec, bitrate)) = self.tx_audio_encoding {
            let name = match codec {
                SendCodec::Lc3 => "lc3",
                SendCodec::Opus => "opus",
                SendCodec::Pcm16 => "pcm16",
                SendCodec::Flac => "flac",
                SendCodec::Ldac => "ldac",
            };
            write!(f, " tx_audio_codec={name} tx_audio_target_bps={bitrate}")?;
        }
        write!(f,
            " tx_primary_wire_bytes_total={} tx_history_payload_bytes_total={} tx_repeat_wire_bytes_total={} tx_repeat_packets_total={} tx_repeat_deadline_expired_total={} rx_repeat_frames_total={} rx_history_frames_total={} rx_repair_after_deadline_frames_total={} rx_direct_expiry_discarded_slots_total={}",
            self.evidence.primary_wire_bytes, self.evidence.history_payload_bytes,
            self.evidence.repeat_wire_bytes, self.evidence.repeat_packets,
            self.evidence.repeat_deadline_expired, self.evidence.repeat_frames,
            self.evidence.history_frames, self.evidence.repair_after_deadline_frames,
            self.evidence.direct_expiry_discarded_slots,
        )?;
        write!(
            f,
            " rx_cohort_error_permille={} rx_cohort_age_ms={}",
            metric(self.evidence.rx_quality.map(|(rate, _)| rate)),
            self.evidence
                .rx_quality
                .map_or(-1, |(_, age)| i64::from(age)),
        )?;
        write!(f,
            " tx_packets_total={} rx_packets_total={} tx_signal_packets_total={} rx_signal_packets_total={} rx_finalized_missing_packets_total={} rx_late_packets_total={} rx_original_frames_total={} rx_repaired_frames_total={} rx_plc_frames_total={} rx_reorder_discarded_slots_total={} rx_retired_silent_frames_total={} render_pcm_frames_total={} render_starved_frames_total={} render_priming_frames_total={} playback_underruns_total={} capture_drop_frames_total={} playback_drop_frames_total={}",
            self.totals.sent, self.totals.received, self.tx_signal_packets, self.rx_signal_packets,
            self.totals.lost, self.totals.late, self.evidence.original_frames, self.evidence.fec_frames,
            self.evidence.plc_frames, self.evidence.reorder_discarded_slots, self.evidence.retired_silent_frames,
            self.evidence.render_pcm_frames, self.evidence.render_starved_frames,
            self.evidence.render_priming_frames, self.totals.underruns, self.totals.capture_drops,
            self.totals.playback_drops,
        )?;
        #[cfg(not(target_os = "android"))]
        write!(
            f,
            " tx_codec_primary_packets_total={}",
            self.evidence.codec_primary_packets,
        )?;
        if self.evidence.render_startup_discarded_frames != 0 {
            write!(f, " render_startup_discarded_frames_total={}",
                self.evidence.render_startup_discarded_frames)?;
        }
        write!(
            f,
            " rx_worker_stall_us_delta={} rx_worker_stall_us_total={}",
            self.receive_worker_stall_us, self.evidence.receive_worker_stall_us,
        )?;
        if matches!(self.event, "link_connected" | "link_lost") {
            let ages = self.transition_ages;
            let ms = |value: Option<u64>| value.map_or(-1, i128::from);
            write!(f,
                " tx_audio_submit_age_ms={} rx_authenticated_audio_age_ms={} rx_liveness_control_age_ms={} rx_worker_iteration_gap_ms={}",
                ms(ages.tx_audio_submit_age_ms), ms(ages.rx_authenticated_audio_age_ms),
                ms(ages.rx_liveness_control_age_ms), ms(ages.rx_worker_iteration_gap_ms),
            )?;
        }
        let stage = |value: Option<u32>| value.map_or(-1, i64::from);
        let capture = self.evidence.tx_capture_to_encode_us;
        let receive = self.evidence.rx_decode;
        write!(
            f,
            " app_capture_fifo_frames={} app_playout_target_frames={} tx_lc3_packet_ms={} tx_lc3_encode_us={} rx_lc3_decode_us={} rx_packet_to_decode_wait_us={} tx_capture_to_encode_lower_us={} tx_capture_to_encode_upper_us={}",
            self.evidence.capture_fifo_frames,
            self.evidence.playout_target_frames,
            stage(self.evidence.tx_packet_ms),
            stage(self.evidence.tx_encode_us),
            stage(receive.map(|sample| sample.decode_us)),
            stage(receive.map(|sample| sample.wait_us)),
            stage(capture.map(|bounds| bounds.0)),
            stage(capture.map(|bounds| bounds.1)),
        )?;
        if let Some(sample) = receive.filter(|sample| sample.buffered_packets != 0) {
            write!(
                f,
                " rx_decode_deadline_from_intake_us={} rx_decode_worker_offset_us={} rx_decode_applied_hold_us={} rx_decode_buffered_packets={} rx_decode_sample_age_ms={}",
                sample.deadline_from_intake_us,
                sample.worker_offset_us,
                sample.hold_us,
                sample.buffered_packets,
                sample.age_ms,
            )?;
        }
        write!(
            f,
            " capture_callback_conflict_frames_delta={} capture_callback_conflict_frames_total={} render_callback_conflict_frames_delta={} render_callback_conflict_frames_total={}",
            self.capture_callback_conflict_frames,
            self.evidence.capture_callback_conflict_frames,
            self.render_callback_conflict_frames,
            self.evidence.render_callback_conflict_frames,
        )?;
        write!(
            f,
            " rx_deadline_missing_slots_delta={} rx_deadline_missing_slots_total={} rx_deadline_miss_runs_delta={} rx_deadline_miss_runs_total={} rx_deadline_miss_multi_slot_runs_delta={} rx_deadline_miss_multi_slot_runs_total={} rx_deadline_miss_run_max_slots={}",
            self.deadline_missing_slots_delta,
            self.evidence.deadline_misses.slots,
            self.deadline_miss_runs_delta,
            self.evidence.deadline_misses.runs,
            self.deadline_miss_multi_slot_runs_delta,
            self.evidence.deadline_misses.multi_slot_runs,
            self.evidence.deadline_misses.longest_run_slots,
        )
    }
}

impl AudioDiagnostics {
    /// Observe a polled session snapshot. Call only from the app's non-audio worker.
    pub fn observe(
        &mut self,
        now: Instant,
        stats: &Stats,
        evidence: AudioEvidence,
        route_failed: bool,
    ) -> Option<AudioDiagnostic> {
        let started = *self.started.get_or_insert(now);
        let linked = stats.peer.is_some() && !stats.remote_disconnected;
        let link_changed = linked != self.linked;
        let interval = self.sampled.map_or(Duration::ZERO, |sampled| {
            now.saturating_duration_since(sampled)
        });
        if !link_changed && (!linked || interval < SAMPLE_INTERVAL) {
            return None;
        }
        self.sampled = Some(now);
        let counts = Counters::from_stats(stats);
        let delta = counts.since(self.counters);
        self.counters = counts;
        let render_progress = evidence.render_pcm_frames > self.evidence.render_pcm_frames;
        let receive_worker_stall_us = evidence
            .receive_worker_stall_us
            .saturating_sub(self.evidence.receive_worker_stall_us);
        let capture_callback_conflict_frames = evidence
            .capture_callback_conflict_frames
            .saturating_sub(self.evidence.capture_callback_conflict_frames);
        let render_callback_conflict_frames = evidence
            .render_callback_conflict_frames
            .saturating_sub(self.evidence.render_callback_conflict_frames);
        let deadline_missing_slots_delta = evidence
            .deadline_misses
            .slots
            .saturating_sub(self.evidence.deadline_misses.slots);
        let deadline_miss_runs_delta = evidence
            .deadline_misses
            .runs
            .saturating_sub(self.evidence.deadline_misses.runs);
        let deadline_miss_multi_slot_runs_delta = evidence
            .deadline_misses
            .multi_slot_runs
            .saturating_sub(self.evidence.deadline_misses.multi_slot_runs);
        self.evidence = evidence;
        let recovery_active = stats.playback_recovery_pending_frames > 0;
        let inbound_error = delta.inbound_error();
        let rtt = stats.rtt_ms.filter(|value| value.is_finite());
        let rtt_jump = rtt
            .zip(self.last_rtt)
            .is_some_and(|(now, prior)| now - prior >= 35.0);
        self.last_rtt = rtt;

        let (event, reason) = if link_changed {
            self.linked = linked;
            self.degraded = false;
            self.stable_since = None;
            self.recovery_active = recovery_active;
            self.recovery_emitted = None;
            if linked {
                ("link_connected", "authenticated")
            } else if stats.remote_disconnected {
                ("link_lost", "remote_disconnect")
            } else {
                ("link_lost", "transport_interrupted")
            }
        } else {
            let quality = inbound_error.max(stats.audio_error_permille);
            let progressed = delta.sent > 0 || delta.received > 0 || render_progress;
            let has_audio = quality.is_some() || progressed;
            // A periodic row can fall in a quiet short sample between active polls.
            self.activity_since_emit |= progressed;
            let reason = if route_failed {
                Some("audio_route")
            } else if render_callback_conflict_frames > 0 {
                Some("playback_callback_conflict")
            } else if capture_callback_conflict_frames > 0 {
                Some("capture_callback_conflict")
            } else if delta.underruns > 0 {
                Some("playback_underrun")
            } else if quality.is_some_and(|rate| rate >= SPIKE_PERMILLE) {
                Some("packet_errors")
            } else if delta.capture_drops > 0 || delta.playback_drops > 0 {
                Some("pcm_queue_drop")
            } else if rtt_jump && has_audio {
                Some("rtt_increase")
            } else {
                None
            };
            let recovery = self.sample_recovery(now, recovery_active, delta.recovery_spliced);
            self.sample_health(now, reason, quality, has_audio)
                .or(recovery)
                .or_else(|| {
                    let periodic_reason = if self.activity_since_emit {
                        "periodic"
                    } else {
                        "connected_idle"
                    };
                    (self.since_emit(now) >= STABLE_INTERVAL)
                        .then_some(("audio_sample", periodic_reason))
                })?
        };

        self.emitted = Some(now);
        self.activity_since_emit = false;
        let peak_error = self.peak_error;
        if !self.degraded {
            self.peak_error = None;
        }
        Some(AudioDiagnostic {
            event,
            reason,
            elapsed: now.saturating_duration_since(started),
            interval,
            counts: delta,
            totals: counts,
            tx_signal_packets: stats.sent_signal_packets,
            rx_signal_packets: stats.received_signal_packets,
            transition_ages: stats.transition_ages,
            evidence,
            receive_worker_stall_us,
            capture_callback_conflict_frames,
            render_callback_conflict_frames,
            deadline_missing_slots_delta,
            deadline_miss_runs_delta,
            deadline_miss_multi_slot_runs_delta,
            inbound_error,
            peer_error: stats.peer_error_permille,
            quality_error: stats.audio_error_permille,
            peak_error,
            rtt_ms: rtt,
            queue_frames: stats.queued_frames,
            recovery_pending_frames: stats.playback_recovery_pending_frames,
            lc3_target_bps: stats.lc3_target_bps,
            tx_audio_encoding: stats.tx_audio_encoding,
        })
    }

    fn sample_recovery(
        &mut self,
        now: Instant,
        active: bool,
        spliced: u64,
    ) -> Option<(&'static str, &'static str)> {
        let reason = if active != self.recovery_active {
            self.recovery_active = active;
            if active {
                "splice_pending"
            } else {
                "splice_settled"
            }
        } else if spliced > 0
            && self
                .recovery_emitted
                .is_none_or(|last| now.saturating_duration_since(last) >= DEGRADED_INTERVAL)
        {
            "frames_spliced"
        } else {
            return None;
        };
        self.recovery_emitted = Some(now);
        Some(("audio_pitch_recovery", reason))
    }

    fn sample_health(
        &mut self,
        now: Instant,
        reason: Option<&'static str>,
        quality: Option<u16>,
        has_audio: bool,
    ) -> Option<(&'static str, &'static str)> {
        let since_emit = self.since_emit(now);
        if let Some(reason) = reason {
            self.peak_error = self.peak_error.max(quality);
            self.stable_since = None;
            if !self.degraded {
                self.degraded = true;
                return Some(("audio_spike", reason));
            }
            return (since_emit >= DEGRADED_INTERVAL).then_some(("audio_degraded", reason));
        }

        if self.degraded && quality.is_some_and(|rate| rate <= RECOVERED_PERMILLE) {
            let stable_since = *self.stable_since.get_or_insert(now);
            if now.saturating_duration_since(stable_since) >= RECOVERY_TIME {
                self.degraded = false;
                self.stable_since = None;
                return Some(("audio_recovered", "stable_samples"));
            }
        } else {
            self.stable_since = None;
        }
        (has_audio && since_emit >= STABLE_INTERVAL).then_some(("audio_sample", "periodic"))
    }

    fn since_emit(&self, now: Instant) -> Duration {
        self.emitted.map_or(Duration::MAX, |emitted| {
            now.saturating_duration_since(emitted)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cohort_diagnostic_preserves_observation_age_separately_from_raw_counter_error() {
        let sample = StageSample::default();
        sample.record(260, 250);
        assert_eq!(sample.latest_with_age(750), Some((250, 490)));
        assert_eq!(sample.latest_with_age(1_000), Some((250, 740)));
        assert_eq!(sample.latest_with_age(1_761), None);
        sample.clear();
        assert_eq!(sample.latest_with_age(750), None);
        let stats = Stats {
            peer: Some("127.0.0.1:49761".parse().unwrap()),
            ..Stats::default()
        };
        let evidence = AudioEvidence {
            rx_quality: Some((250, 490)),
            ..AudioEvidence::default()
        };
        let line = AudioDiagnostics::default()
            .observe(Instant::now(), &stats, evidence, false)
            .unwrap()
            .to_string();
        assert!(line.contains("rx_error_permille=-1"));
        assert!(line.contains("rx_cohort_error_permille=250 rx_cohort_age_ms=490"));
    }

    #[test]
    fn link_transitions_report_measured_ages_and_distinguish_missing_observations() {
        let start = Instant::now();
        let mut log = AudioDiagnostics::default();
        let mut stats = Stats {
            peer: Some("127.0.0.1:49761".parse().unwrap()),
            ..Stats::default()
        };
        let evidence = AudioEvidence::default();
        let connected = log
            .observe(start, &stats, evidence, false)
            .unwrap()
            .to_string();
        assert!(connected.contains("tx_audio_submit_age_ms=-1 rx_authenticated_audio_age_ms=-1 rx_liveness_control_age_ms=-1 rx_worker_iteration_gap_ms=-1 "));

        stats.transition_ages = TransitionAges {
            tx_audio_submit_age_ms: Some(0),
            rx_authenticated_audio_age_ms: Some(1_234),
            rx_liveness_control_age_ms: Some(77),
            rx_worker_iteration_gap_ms: Some(42),
        };
        let ordinary = log
            .observe(start + STABLE_INTERVAL, &stats, evidence, false)
            .unwrap()
            .to_string();
        for key in [
            "tx_audio_submit_age_ms=",
            "rx_authenticated_audio_age_ms=",
            "rx_liveness_control_age_ms=",
            "rx_worker_iteration_gap_ms=",
        ] {
            assert!(!ordinary.contains(key));
        }

        stats.peer = None;
        let lost = log
            .observe(
                start + STABLE_INTERVAL + SAMPLE_INTERVAL,
                &stats,
                evidence,
                false,
            )
            .unwrap()
            .to_string();
        assert!(lost.contains("tx_audio_submit_age_ms=0 rx_authenticated_audio_age_ms=1234 rx_liveness_control_age_ms=77 rx_worker_iteration_gap_ms=42 "));
    }

    #[test]
    fn deadline_miss_format_separates_slice_counts_and_session_maximum() {
        let mut log = AudioDiagnostics::default();
        let now = Instant::now();
        let stats = Stats {
            peer: Some("192.0.2.42:49761".parse().unwrap()),
            ..Stats::default()
        };
        let mut evidence = AudioEvidence::default();
        assert!(log.observe(now, &stats, evidence, false).is_some());
        evidence.deadline_misses = DeadlineMissEvidence {
            slots: 7,
            runs: 3,
            multi_slot_runs: 2,
            longest_run_slots: 4,
        };
        let row = log
            .observe(now + STABLE_INTERVAL, &stats, evidence, false)
            .unwrap()
            .to_string();
        assert!(row.contains("rx_deadline_missing_slots_delta=7 rx_deadline_missing_slots_total=7"));
        assert!(row.contains("rx_deadline_miss_runs_delta=3 rx_deadline_miss_runs_total=3"));
        assert!(row.contains(
            "rx_deadline_miss_multi_slot_runs_delta=2 rx_deadline_miss_multi_slot_runs_total=2"
        ));
        assert!(row.contains("rx_deadline_miss_run_max_slots=4"));
        let row = log
            .observe(now + 2 * STABLE_INTERVAL, &stats, evidence, false)
            .unwrap()
            .to_string();
        assert!(row.contains("rx_deadline_missing_slots_delta=0 rx_deadline_missing_slots_total=7"));
        assert!(row.contains("rx_deadline_miss_run_max_slots=4"));
    }

    #[test]
    fn callback_conflicts_emit_separate_frame_counts_and_reasons() {
        let now = Instant::now();
        let stats = Stats {
            peer: Some("192.0.2.42:49761".parse().unwrap()),
            ..Stats::default()
        };
        for (capture, render, reason) in [
            (120, 0, "capture_callback_conflict"),
            (0, 240, "playback_callback_conflict"),
        ] {
            let mut log = AudioDiagnostics::default();
            let mut evidence = AudioEvidence::default();
            assert!(log.observe(now, &stats, evidence, false).is_some());
            evidence.capture_callback_conflict_frames = capture;
            evidence.render_callback_conflict_frames = render;
            let row = log
                .observe(now + SAMPLE_INTERVAL, &stats, evidence, false)
                .unwrap();
            assert_eq!(row.reason, reason);
            let message = row.to_string();
            assert!(message.contains(&format!(
                "capture_callback_conflict_frames_delta={capture} capture_callback_conflict_frames_total={capture}"
            )));
            assert!(message.contains(&format!(
                "render_callback_conflict_frames_delta={render} render_callback_conflict_frames_total={render}"
            )));
            let next = log
                .observe(
                    now + SAMPLE_INTERVAL + STABLE_INTERVAL,
                    &stats,
                    evidence,
                    false,
                )
                .unwrap();
            assert_eq!(next.capture_callback_conflict_frames, 0);
            assert_eq!(next.render_callback_conflict_frames, 0);
        }
    }

    #[test]
    fn active_receive_stalls_distinguish_spike_context_without_new_log_events() {
        let now = Instant::now();
        let mut stats = Stats {
            peer: Some("192.0.2.42:49761".parse().unwrap()),
            ..Stats::default()
        };
        for stalled in [false, true] {
            let mut log = AudioDiagnostics::default();
            let mut evidence = AudioEvidence::default();
            assert!(log.observe(now, &stats, evidence, false).is_some());
            evidence.receive_worker_stall_us = u64::from(stalled) * 18_000;
            let mut spike = stats.clone();
            spike.received_packets += 8;
            spike.lost_packets += 2;
            let record = log
                .observe(now + SAMPLE_INTERVAL, &spike, evidence, false)
                .unwrap();
            assert_eq!(record.reason, "packet_errors");
            assert_eq!(record.inbound_error, Some(200));
            let message = record.to_string();
            assert!(message.contains(&format!(
                "rx_worker_stall_us_delta={}",
                evidence.receive_worker_stall_us
            )));
            // Accumulating a scheduling interval alone retains the usual log cadence.
            evidence.receive_worker_stall_us += 12_000;
            assert!(log
                .observe(now + 2 * SAMPLE_INTERVAL, &spike, evidence, false)
                .is_none());
            stats = spike;
        }
    }

    #[test]
    fn authenticated_idle_snapshots_are_bounded_and_discovery_stays_quiet() {
        let start = Instant::now();
        let mut stats = Stats::default();
        let evidence = AudioEvidence::default();
        let mut log = AudioDiagnostics::default();
        assert!(log.observe(start, &stats, evidence, false).is_none());
        assert!(log
            .observe(start + STABLE_INTERVAL, &stats, evidence, false)
            .is_none());

        let connected = start + 2 * STABLE_INTERVAL;
        stats.peer = Some("192.0.2.42:49761".parse().unwrap());
        let baseline = log.observe(connected, &stats, evidence, false).unwrap();
        assert_eq!(
            (baseline.event, baseline.reason),
            ("link_connected", "authenticated")
        );
        assert!(log
            .observe(
                connected + STABLE_INTERVAL - SAMPLE_INTERVAL,
                &stats,
                evidence,
                false
            )
            .is_none());
        let idle = log
            .observe(connected + STABLE_INTERVAL, &stats, evidence, false)
            .unwrap();
        assert_eq!(
            (idle.event, idle.reason),
            ("audio_sample", "connected_idle")
        );
        let line = idle.to_string();
        assert!(!line.contains("192.0.2.42"));
        assert!(!line.contains("49761"));
        assert!(log
            .observe(
                connected + STABLE_INTERVAL + SAMPLE_INTERVAL,
                &stats,
                evidence,
                false
            )
            .is_none());

        let disconnected = connected + STABLE_INTERVAL + 2 * SAMPLE_INTERVAL;
        stats.peer = None;
        assert_eq!(
            log.observe(disconnected, &stats, evidence, false)
                .unwrap()
                .event,
            "link_lost"
        );
        assert!(log
            .observe(disconnected + 2 * STABLE_INTERVAL, &stats, evidence, true)
            .is_none());
    }

    #[test]
    fn retained_activity_keeps_periodic_sample_active_at_mismatched_poll_cadence() {
        let start = Instant::now();
        let poll = Duration::from_millis(350);
        let mut stats = Stats {
            peer: Some("127.0.0.1:49761".parse().unwrap()),
            ..Stats::default()
        };
        let evidence = AudioEvidence::default();
        let mut log = AudioDiagnostics::default();
        log.observe(start, &stats, evidence, false).unwrap();
        for tick in 1..=29 {
            if tick % 2 == 0 {
                stats.received_packets += 1;
            }
            let row = log.observe(start + tick * poll, &stats, evidence, false);
            if tick < 29 {
                assert!(row.is_none());
            } else {
                let row = row.unwrap();
                assert_eq!((row.event, row.reason), ("audio_sample", "periodic"));
                assert_eq!(row.counts.received, 0);
                assert_eq!(row.totals.received, 14);
            }
        }
    }

    #[test]
    fn recovery_event_keeps_priority_over_retained_activity() {
        let start = Instant::now();
        let mut stats = Stats {
            peer: Some("127.0.0.1:49761".parse().unwrap()),
            ..Stats::default()
        };
        let evidence = AudioEvidence::default();
        let mut log = AudioDiagnostics::default();
        log.observe(start, &stats, evidence, false).unwrap();
        stats.sent_packets = 1;
        assert!(log
            .observe(start + SAMPLE_INTERVAL, &stats, evidence, false)
            .is_none());
        stats.playback_recovery_pending_frames = 144;
        let row = log
            .observe(start + STABLE_INTERVAL, &stats, evidence, false)
            .unwrap();
        assert_eq!(
            (row.event, row.reason),
            ("audio_pitch_recovery", "splice_pending")
        );
    }

    #[test]
    fn bursts_emit_immediately_then_recover_after_continuous_clean_samples() {
        let start = Instant::now();
        let mut stats = Stats {
            peer: Some("192.0.2.42:49761".parse().unwrap()),
            ..Stats::default()
        };
        let mut log = AudioDiagnostics::default();
        assert_eq!(
            log.observe(start, &stats, AudioEvidence::default(), false)
                .unwrap()
                .event,
            "link_connected"
        );

        stats.received_packets = 5;
        stats.lost_packets = 5;
        stats.rtt_ms = Some(12.5);
        stats.lc3_target_bps = Some(32_000);
        let spike = log
            .observe(
                start + SAMPLE_INTERVAL,
                &stats,
                AudioEvidence::default(),
                false,
            )
            .unwrap();
        assert_eq!(
            (spike.event, spike.reason),
            ("audio_spike", "packet_errors")
        );
        let line = spike.to_string();
        assert!(line.contains("rx_error_permille=500"));
        assert!(line.contains("rtt_ms=12.5"));
        assert!(line.contains("tx_lc3_target_bps=32000"));
        assert!(!line.contains("192.0.2.42"));

        stats.received_packets += 3;
        stats.late_packets = 9;
        assert!(log
            .observe(
                start + 2 * SAMPLE_INTERVAL,
                &stats,
                AudioEvidence::default(),
                false
            )
            .is_none());

        for tick in 3..=6 {
            stats.received_packets += 10;
            let event = log.observe(
                start + tick * SAMPLE_INTERVAL,
                &stats,
                AudioEvidence::default(),
                false,
            );
            if tick < 6 {
                assert!(event.is_none());
            } else {
                let recovered = event.unwrap();
                assert_eq!(recovered.event, "audio_recovered");
                assert_eq!(recovered.peak_error, Some(750));
            }
        }

        stats.playback_underruns = 1;
        assert_eq!(
            log.observe(
                start + 7 * SAMPLE_INTERVAL,
                &stats,
                AudioEvidence::default(),
                false
            )
            .unwrap()
            .reason,
            "playback_underrun",
        );
        stats.remote_disconnected = true;
        assert_eq!(
            log.observe(
                start + 7 * SAMPLE_INTERVAL,
                &stats,
                AudioEvidence::default(),
                false
            )
            .unwrap()
            .reason,
            "remote_disconnect",
        );
    }

    #[test]
    fn sustained_spike_and_idle_followups_are_bounded() {
        let now = Instant::now();
        let mut stats = Stats {
            peer: Some("127.0.0.1:49761".parse().unwrap()),
            ..Stats::default()
        };
        let mut log = AudioDiagnostics::default();
        log.observe(now, &stats, AudioEvidence::default(), false)
            .unwrap();
        stats.audio_error_permille = Some(750);
        stats.peer_error_permille = Some(750);
        assert_eq!(
            log.observe(
                now + SAMPLE_INTERVAL,
                &stats,
                AudioEvidence::default(),
                false
            )
            .unwrap()
            .event,
            "audio_spike"
        );
        assert!(log
            .observe(
                now + DEGRADED_INTERVAL,
                &stats,
                AudioEvidence::default(),
                false
            )
            .is_none());
        let sustained = log
            .observe(
                now + DEGRADED_INTERVAL + SAMPLE_INTERVAL,
                &stats,
                AudioEvidence::default(),
                false,
            )
            .unwrap();
        assert_eq!(sustained.event, "audio_degraded");
        assert!(sustained
            .to_string()
            .contains("tx_peer_sample_error_permille=750"));

        stats.audio_error_permille = None;
        stats.peer_error_permille = None;
        let idle = log
            .observe(
                now + 2 * STABLE_INTERVAL,
                &stats,
                AudioEvidence::default(),
                false,
            )
            .unwrap();
        assert_eq!(
            (idle.event, idle.reason),
            ("audio_sample", "connected_idle")
        );
        stats.received_packets = 12;
        assert!(log
            .observe(
                now + 2 * STABLE_INTERVAL + SAMPLE_INTERVAL,
                &stats,
                AudioEvidence::default(),
                false,
            )
            .is_none());
        let sample = log
            .observe(
                now + 3 * STABLE_INTERVAL,
                &stats,
                AudioEvidence::default(),
                false,
            )
            .unwrap();
        assert_eq!((sample.event, sample.reason), ("audio_sample", "periodic"));
        assert_eq!(sample.inbound_error, None);
    }

    #[test]
    fn five_percent_packet_spike_is_observable_without_an_underrun() {
        let now = Instant::now();
        let mut stats = Stats {
            peer: Some("127.0.0.1:49761".parse().unwrap()),
            ..Stats::default()
        };
        let mut log = AudioDiagnostics::default();
        log.observe(now, &stats, AudioEvidence::default(), false)
            .unwrap();
        stats.received_packets = 19;
        stats.late_packets = 1;
        let event = log
            .observe(
                now + SAMPLE_INTERVAL,
                &stats,
                AudioEvidence::default(),
                false,
            )
            .unwrap();
        assert_eq!(
            (event.event, event.reason),
            ("audio_spike", "packet_errors")
        );
        assert_eq!(event.inbound_error, Some(50));
        assert_eq!(event.counts.underruns, 0);
    }

    #[test]
    fn pitch_recovery_logs_pending_and_completed_splice_counts() {
        let now = Instant::now();
        let mut stats = Stats {
            peer: Some("127.0.0.1:49761".parse().unwrap()),
            ..Stats::default()
        };
        let mut log = AudioDiagnostics::default();
        log.observe(now, &stats, AudioEvidence::default(), false)
            .unwrap();
        stats.playback_recovery_pending_frames = 144;
        let pending = log
            .observe(
                now + SAMPLE_INTERVAL,
                &stats,
                AudioEvidence::default(),
                false,
            )
            .unwrap();
        assert_eq!(
            (pending.event, pending.reason),
            ("audio_pitch_recovery", "splice_pending")
        );
        assert!(pending
            .to_string()
            .contains("playback_recovery_pending_frames=144"));

        stats.playback_recovery_spliced_frames = 48;
        stats.playback_recovery_pending_frames = 96;
        assert!(log
            .observe(
                now + 2 * SAMPLE_INTERVAL,
                &stats,
                AudioEvidence::default(),
                false
            )
            .is_none());

        stats.playback_recovery_spliced_frames = 144;
        stats.playback_recovery_pending_frames = 0;
        let settled = log
            .observe(
                now + 3 * SAMPLE_INTERVAL,
                &stats,
                AudioEvidence::default(),
                false,
            )
            .unwrap();
        assert_eq!(settled.reason, "splice_settled");
        assert!(settled
            .to_string()
            .contains("playback_recovery_spliced_frames_delta=96"));
    }

    #[test]
    fn cumulative_counts_keep_activity_from_suppressed_windows() {
        let start = Instant::now();
        let mut stats = Stats {
            peer: Some("192.0.2.42:49761".parse().unwrap()),
            ..Stats::default()
        };
        let mut log = AudioDiagnostics::default();
        let mut evidence = AudioEvidence::default();
        log.observe(start, &stats, evidence, false).unwrap();

        for tick in 1..=3 {
            stats.received_packets += 8;
            stats.received_signal_packets += 7;
            stats.late_packets += 2;
            evidence.original_frames += 3_840;
            evidence.fec_frames += 480;
            evidence.plc_frames += 480;
            evidence.reorder_discarded_slots += 2;
            evidence.primary_wire_bytes += 1_300;
            evidence.history_payload_bytes += 100;
            evidence.repeat_wire_bytes += 150;
            evidence.repeat_packets += 1;
            evidence.repeat_deadline_expired += 1;
            evidence.repeat_frames += 240;
            evidence.history_frames += 240;
            evidence.repair_after_deadline_frames += 120;
            evidence.direct_expiry_discarded_slots += 1;
            evidence.render_pcm_frames += 4_800;
            let elapsed = match tick {
                1 => SAMPLE_INTERVAL,
                2 => 2 * SAMPLE_INTERVAL,
                _ => DEGRADED_INTERVAL + SAMPLE_INTERVAL,
            };
            let event = log.observe(start + elapsed, &stats, evidence, false);
            if tick == 2 {
                assert!(event.is_none());
            } else if tick == 3 {
                let line = event.unwrap().to_string();
                assert!(line.contains(" rx_packets=8 "));
                assert!(line.contains(" rx_packets_total=24 "));
                assert!(line.contains(" rx_signal_packets_total=21 "));
                assert!(line.contains(" rx_late_packets_total=6 "));
                assert!(line.contains(" rx_repaired_frames_total=1440 "));
                assert!(line.contains(" rx_plc_frames_total=1440 "));
                assert!(line.contains(" rx_reorder_discarded_slots_total=6 "));
                assert!(line.contains(" tx_primary_wire_bytes_total=3900 "));
                assert!(line.contains(" tx_history_payload_bytes_total=300 "));
                assert!(line.contains(" tx_repeat_wire_bytes_total=450 "));
                assert!(line.contains(" tx_repeat_packets_total=3 "));
                assert!(line.contains(" tx_repeat_deadline_expired_total=3 "));
                assert!(line.contains(" rx_repeat_frames_total=720 "));
                assert!(line.contains(" rx_history_frames_total=720 "));
                assert!(line.contains(" rx_repair_after_deadline_frames_total=360 "));
                assert!(line.contains(" rx_direct_expiry_discarded_slots_total=3 "));
                assert!(line.contains(" render_pcm_frames_total=14400 "));
                assert!(!line.contains("192.0.2.42"));
            }
        }
    }

    #[test]
    fn accumulating_zero_fill_during_a_sender_pause_does_not_start_an_error() {
        let start = Instant::now();
        let stats = Stats {
            peer: Some("127.0.0.1:49761".parse().unwrap()),
            ..Stats::default()
        };
        let mut log = AudioDiagnostics::default();
        let mut evidence = AudioEvidence::default();
        log.observe(start, &stats, evidence, false).unwrap();
        evidence.render_pcm_frames = 480;
        assert!(log
            .observe(start + SAMPLE_INTERVAL, &stats, evidence, false)
            .is_none());
        evidence.render_starved_frames = 48_000;
        let last_active = log
            .observe(start + 2 * STABLE_INTERVAL, &stats, evidence, false)
            .unwrap();
        assert_eq!(
            (last_active.event, last_active.reason),
            ("audio_sample", "periodic")
        );
        evidence.render_starved_frames += 48_000;
        let idle = log
            .observe(start + 3 * STABLE_INTERVAL, &stats, evidence, false)
            .unwrap();
        assert_eq!(
            (idle.event, idle.reason),
            ("audio_sample", "connected_idle")
        );
        assert!(!log.degraded);
    }
}
#[test]
fn stage_sample_retains_measured_zero_and_rejects_stale_or_future_time() {
    let sample = StageSample::default();
    assert_eq!(sample.latest(0), None);
    sample.record(10, 0);
    assert_eq!(sample.latest(9), None);
    assert_eq!(sample.latest(10), Some(0));
    assert_eq!(sample.latest(1_510), Some(0));
    assert_eq!(sample.latest(1_511), None);
    assert_eq!(sample.latest((1u64 << 32) + 10), None);
    sample.clear();
    assert_eq!(sample.latest(10), None);
}

#[test]
fn receive_stage_separates_large_holdover_from_worker_lateness() {
    let start = Instant::now();
    let at = |ms| start + Duration::from_millis(ms);
    let sample = ReceiveStageSample::default();
    assert_eq!(sample.latest(0), None);
    sample.record(
        start,
        DecodeTiming {
            elapsed: Duration::from_micros(320),
            observed_at: at(116),
            received_at: at(20),
            deadline: at(113),
            hold: Duration::from_millis(8),
            buffered_packets: 5,
        },
    );
    assert_eq!(sample.latest(115), None);
    assert_eq!(
        sample.latest(129),
        Some(ReceiveStage {
            decode_us: 320,
            wait_us: 96_000,
            deadline_from_intake_us: 93_000,
            worker_offset_us: 3_000,
            hold_us: 8_000,
            buffered_packets: 5,
            age_ms: 13,
        })
    );
    assert!(sample.latest(1_616).is_some());
    assert_eq!(sample.latest(1_617), None);
    assert_eq!(sample.latest((1u64 << 32) + 116), None);
    sample.clear();
    assert_eq!(sample.latest(129), None);
}

#[test]
fn receive_stage_keeps_signed_and_measured_zero_values_in_a_native_row() {
    let start = Instant::now();
    let received = start + Duration::from_millis(10);
    let sample = ReceiveStageSample::default();
    sample.record(
        start,
        DecodeTiming {
            elapsed: Duration::ZERO,
            observed_at: received,
            received_at: received,
            deadline: received - Duration::from_micros(1),
            hold: Duration::from_millis(8),
            buffered_packets: 1,
        },
    );
    let stats = Stats {
        peer: Some("192.0.2.42:49761".parse().unwrap()),
        ..Stats::default()
    };
    let observe = |rx_decode| {
        AudioDiagnostics::default()
            .observe(
                received,
                &stats,
                AudioEvidence {
                    rx_decode,
                    ..AudioEvidence::default()
                },
                false,
            )
            .unwrap()
            .to_string()
    };
    let row = observe(sample.latest(10));
    assert!(row.contains("rx_lc3_decode_us=0 rx_packet_to_decode_wait_us=0"));
    assert!(row.contains("rx_decode_deadline_from_intake_us=-1 rx_decode_worker_offset_us=1"));
    assert!(row.contains(
        "rx_decode_applied_hold_us=8000 rx_decode_buffered_packets=1 rx_decode_sample_age_ms=0"
    ));

    // A read from a partially published tuple must report no stage data.
    sample.version.fetch_add(1, Ordering::SeqCst);
    let row = observe(sample.latest(10));
    assert!(row.contains("rx_lc3_decode_us=-1 rx_packet_to_decode_wait_us=-1"));
    assert!(!row.contains("rx_decode_deadline_from_intake_us="));
}

#[test]
fn receive_stage_keeps_early_decode_and_high_applied_hold() {
    let start = Instant::now();
    let at = |ms| start + Duration::from_millis(ms);
    let sample = ReceiveStageSample::default();
    let capture = |hold| DecodeTiming {
        elapsed: Duration::from_micros(300),
        observed_at: at(80),
        received_at: at(5),
        deadline: at(85),
        hold,
        buffered_packets: 12,
    };
    sample.record(start, capture(Duration::from_millis(80)));
    let timing = sample.latest(80).unwrap();
    assert_eq!(timing.worker_offset_us, -5_000);
    assert_eq!(timing.wait_us, 75_000);
    assert_eq!(timing.deadline_from_intake_us, 80_000);
    assert_eq!(timing.hold_us, 80_000);
    assert_eq!(timing.buffered_packets, 12);

    sample.record(start, capture(Duration::from_secs(17)));
    let timing = sample.latest(80).unwrap();
    assert_eq!(timing.decode_us, 300);
    assert_eq!(timing.wait_us, 75_000);
    assert_eq!(timing.buffered_packets, 0);
}

#[cfg(feature = "audio-latency")]
#[test]
fn tagged_capture_bounds_round_outward_and_expire_at_route_change() {
    let sample = StageBounds::default();
    sample.record(8, 3_027_010, 182_009);
    assert_eq!(sample.latest(11_000_000, 8_000_000), Some((2_800, 3_300)));
    assert_eq!(sample.latest(11_000_000, 8_000_001), None);
    assert_eq!(sample.latest(1_509_000_000, 0), None);
}
