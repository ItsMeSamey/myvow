use std::collections::VecDeque;
use std::time::{Duration, Instant};

mod admission;
pub(crate) use admission::OutputCapacity;
use admission::{admit_output, Admission};
mod primary_decode;
pub(crate) mod linear;
mod flac;
mod ldac;
const MAX_OPUS: usize = 769;
mod demand_source;
pub(crate) use demand_source::{DemandCondition, DemandOutput};
#[cfg(test)]
mod cue_source_tests;
mod provisional_playout;
mod paired_standby;
mod measured_hold;
#[cfg(test)]
mod measured_transition_tests;
use measured_hold::{MeasuredHold, MeasuredPcm, MissedOriginal};
#[cfg(test)]
mod standby_accounting_tests;
pub(crate) use provisional_playout::{StagedSlot, StandbyOutput};
use provisional_playout::{OpenSource, Selection, StandbyPoll};
mod primary_encode;
pub(crate) mod repair;
pub(crate) mod repair_budget;
pub(crate) mod repair_repeat;
#[cfg(test)]
mod scheduling_tests;
mod silence;
mod quiet_playout;
mod startup_prefix;
use quiet_playout::{QuietHistory, QuietPoll};
pub(crate) use primary_decode::PrimaryDecoder;
pub(crate) use primary_encode::{PrimaryEncoder, PrimaryEncoding};
mod opus_fixture;
mod opus_repeat;
use opus_repeat::{OPUS_REPEAT_WINDOW, OpusCapacityRetry, OpusRepeat};
pub(crate) use opus_repeat::is_opus_record;
#[cfg(test)]
use libopus_sys as opus;
pub(crate) use opus_fixture::{Decoder, Encoder};
#[cfg(test)]
mod primary_tests;
#[cfg(test)]
mod quality_hook_tests;
#[cfg(test)]
mod quality_tests;
#[cfg(test)]
mod recovery_tests;
#[cfg(test)]
mod repeat_provenance_tests;
#[cfg(test)]
mod silence_integration_tests;
#[cfg(all(test, feature = "audio-latency"))]
mod silence_repair_tests;

#[cfg(feature = "audio-latency")]
pub(super) use crate::latency::AudioTag;
#[cfg(feature = "receive-burst-diagnostics")]
use crate::receive_burst::{
    ConcealCause, Control as BurstControl, Kind as BurstKind, Observer as BurstObserver,
};
use crate::{CHANNELS, SAMPLE_RATE};
#[cfg(not(feature = "audio-latency"))]
pub(super) type AudioTag = ();

pub(crate) const FRAME_SAMPLES: usize = SAMPLE_RATE as usize / 100 * CHANNELS;
const RAMP_FRAMES: usize = SAMPLE_RATE as usize / 1000 * 2;
pub(crate) const MAX_SAMPLES: usize = FRAME_SAMPLES * 2;
pub(crate) const MAX_PACKET: usize = 240;
pub(crate) const MIN_LC3_UNIT_BYTES: usize = 20;
pub(crate) const HEADER: usize = 4;
// Sample at most once per 250 ms of source time, on the codec worker.
const STAGE_SAMPLE_SLOTS: u64 = 25;
const SIGNAL: u32 = 1 << 31;
pub(crate) const LONG_NEXT: u32 = 1 << 30;
const FORMAT_SHIFT: u32 = 27;
const REPAIR: u32 = 1 << 26;
const SEQUENCE_MODULUS: u64 = 1 << 26;
pub(crate) const SEQUENCE_MASK: u32 = (SEQUENCE_MODULUS - 1) as u32;
const FIRST_HISTORY_HOLD: Duration = Duration::from_millis(12);
const JITTER_HOLD: Duration = Duration::from_millis(8);
const LATE_GRACE: Duration = Duration::from_millis(40);
const HOLD_DECAY: Duration = Duration::from_secs(2);
const FRAMES_PER_MS: usize = SAMPLE_RATE as usize / 1000;
const MAX_EXTRA_FRAMES: usize = 8 * FRAMES_PER_MS;
// Late originals earn a small reserve. Bursts in a recorded stream recurred
// 3.61 s apart despite clean intervals, so keep this step for four seconds.
const LATE_HOLD_STEP: usize = 2 * FRAMES_PER_MS;
const LATE_HOLD_WINDOW: Duration = Duration::from_secs(4);
pub(crate) const SLEW_FRAMES: usize = 6;
const FRAME_TIME: Duration = Duration::from_millis(10);
const DEADLINE_CORRECTION: Duration = Duration::from_micros(300);
const FEEDBACK_INTERVAL: Duration = Duration::from_millis(250);
const MAX_REORDER: u64 = 12;
// Intact consecutive audio may borrow one ordinary playout reserve beyond the
// disorder window. The renderer still keeps its existing PCM ceiling.
const REORDER_FRAMES: usize = MAX_REORDER as usize * FRAME_SAMPLES / CHANNELS;
const READY_FRAMES: usize = REORDER_FRAMES + crate::PLAYOUT_TARGET_FRAMES;
const MAX_READY_SLOTS: usize = 28;
const OUTPUT_CEILING: usize = crate::PLAYOUT_TARGET_FRAMES + crate::playout::BACKLOG_HEADROOM;
// Estimate at most five seconds of unobserved sequence space per discontinuity.
const MAX_GAP_SLOTS: u64 = 500;
pub(super) const MAX_CONCEAL: u8 = 6;
const MIN_RATE: i32 = 24_000;
const START_RATE: i32 = 64_000;
// At a one-eighth repair reserve, 184 kb/s carries two 100-byte LC3 channels per 10 ms.
const MAX_RATE: i32 = 184_000;

pub(crate) fn sample_stage(sequence: u64) -> bool {
    sequence.is_multiple_of(STAGE_SAMPLE_SLOTS)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Rate {
    pub(crate) bitrate: i32,
    loss_percent: i32,
}

impl Rate {
    pub(crate) fn primary_encoding(self, protection: u8) -> PrimaryEncoding {
        PrimaryEncoding::with_budget(
            self.bitrate,
            repair::primary_bitrate(self.bitrate, protection),
            1,
        )
    }
}

impl Default for Rate {
    fn default() -> Self {
        Self {
            bitrate: START_RATE,
            loss_percent: 0,
        }
    }
}

mod rtt_floor;
use rtt_floor::{Delay, RttFloor};

pub(crate) const RTT_FRESHNESS_MS: u64 = 750;
#[cfg(test)]
mod primary_rate_tests;
#[cfg(all(test, feature = "audio-latency"))]
mod priority_render_tests;
#[cfg(test)]
mod protection_preference_tests;

#[derive(Default)]
pub(crate) struct RateControl {
    pub(crate) rate: Rate,
    rtt_floor: RttFloor,
    clean: u8,
    primary_kbps: u16,
    stable_rtt_reports: u8,
    last_stable_rtt_ms: Option<u64>,
}

impl RateControl {
    pub(crate) fn unconfirmed_rate(&self) -> Rate {
        Rate {
            bitrate: if self.primary_kbps == 0 {
                self.rate.bitrate.min(START_RATE)
            } else {
                self.start()
            },
            loss_percent: 0,
        }
    }

    /// Manual targets include a separate one-eighth repair allowance. A new
    /// choice takes effect on the next packet, even during link recovery.
    pub(crate) fn select_bitrate(&mut self, kbps: u16) {
        if kbps != self.primary_kbps {
            *self = Self {
                primary_kbps: kbps,
                ..Self::default()
            };
            self.rate.bitrate = self.start();
        }
    }

    fn start(&self) -> i32 {
        if self.primary_kbps == 0 {
            START_RATE
        } else {
            ((i32::from(self.primary_kbps) * 8000 + 6) / 7).clamp(MIN_RATE, MAX_RATE)
        }
    }

    #[cfg(any(test, not(target_os = "linux")))]
    pub(crate) fn observe(&mut self, loss_permille: u16, rtt: Option<(u64, u64)>) {
        self.apply_feedback(
            loss_permille,
            rtt,
            #[cfg(target_os = "linux")]
            |_| {},
        );
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn observe_with_rtt_diagnostics(
        &mut self,
        loss_permille: u16,
        rtt: Option<(u64, u64)>,
        ingress_rtt_us: Option<std::num::NonZeroU32>,
        decisions: &mut crate::diagnostics::ZeroLossRttDecisions,
    ) {
        let clear_limit = self.rtt_floor.clear_limit_us();
        self.apply_feedback(loss_permille, rtt, |reduced| {
            let ingress_clear = clear_limit
                .zip(ingress_rtt_us)
                .map(|(limit, ingress)| u64::from(ingress.get()) <= limit);
            decisions.record(reduced, ingress_clear);
        });
    }

    fn apply_feedback(
        &mut self,
        loss_permille: u16,
        rtt: Option<(u64, u64)>,
        #[cfg(target_os = "linux")] record_rtt_decision: impl FnOnce(bool),
    ) {
        self.rate.loss_percent = i32::from(loss_permille.div_ceil(10)).min(25);
        // Preserve loss feedback for Opus FEC without overriding a fixed rate.
        if self.primary_kbps != 0 {
            return;
        }
        let clean = loss_permille <= 10;
        let delay = self.rtt_floor.observe(rtt, clean);
        // A single missing 10 ms unit in a typical 250 ms report is about
        // 40 permille. On a level path, an isolated loss need not derate a
        // healthy link. Require four clean reports to earn this again.
        let isolated = (30..=50).contains(&loss_permille)
            && self.stable_rtt_reports >= 4
            && rtt.is_some()
            && delay == Delay::Clear;
        if let Some((at, _)) = rtt.filter(|_| clean && delay == Delay::Clear) {
            if self.last_stable_rtt_ms != Some(at) {
                self.stable_rtt_reports = self.stable_rtt_reports.saturating_add(1);
            }
            self.last_stable_rtt_ms = Some(at);
        } else {
            self.stable_rtt_reports = 0;
            self.last_stable_rtt_ms = rtt.map(|(at, _)| at);
        }
        if isolated {
            return;
        }
        if loss_permille >= 30 || delay == Delay::Rising {
            self.clean = 0;
            // Small loss bursts are common on Wi-Fi. Preserve most of the
            // primary budget unless the path also shows a growing queue.
            let retained_percent = match loss_permille {
                180.. => 75,
                100.. => 80,
                _ if delay == Delay::Rising => 80,
                _ => 95,
            };
            #[cfg(target_os = "linux")]
            let previous_bitrate = self.rate.bitrate;
            self.rate.bitrate =
                (self.rate.bitrate * retained_percent / 100 / 1000 * 1000).max(MIN_RATE);
            #[cfg(target_os = "linux")]
            if loss_permille == 0 && delay == Delay::Rising {
                record_rtt_decision(self.rate.bitrate < previous_bitrate);
            }
        } else if clean && delay == Delay::Clear {
            self.clean = self.clean.saturating_add(1);
            if self.clean >= 4 {
                let step = if self.rate.bitrate < START_RATE { 8_000 } else { 16_000 };
                self.rate.bitrate = (self.rate.bitrate + step).min(MAX_RATE);
                self.clean = 0;
            }
        } else {
            self.clean = 0;
        }
    }
}

mod primary_format;
pub(crate) use primary_format::PrimaryFormat;

/// Borrow unprotected audio unless a reversible compact record is available.
/// The encoder's overlapping tail is preserved even for zero capture samples.
pub(crate) fn plain_payload<'a>(
    format: PrimaryFormat,
    signal: bool,
    encoded: &'a [u8],
    output: &'a mut [u8],
) -> &'a [u8] {
    if !signal {
        if let Some(len) = format
            .minimum_lc3_bytes()
            .and_then(|minimum| silence::compact(encoded, minimum, output))
        {
            return &output[..len];
        }
    }
    encoded
}

/// Previous copy-based unprotected writer, retained only for regression tests.
#[cfg(test)]
pub(crate) fn write_plain(
    format: PrimaryFormat,
    signal: bool,
    encoded: &[u8],
    output: &mut [u8],
) -> usize {
    if !signal {
        if let Some(len) = format
            .minimum_lc3_bytes()
            .and_then(|minimum| silence::compact(encoded, minimum, output))
        {
            return len;
        }
    }
    output[..encoded.len()].copy_from_slice(encoded);
    encoded.len()
}

/// Recognize only an exact dictionary entry. Compressible literal suffixes
/// may still contain the overlapping tail of an earlier audible unit.
pub(crate) fn canonical_unit(format: PrimaryFormat, encoded: &[u8]) -> Option<u8> {
    if format == PrimaryFormat::Opus {
        let profile = match encoded {
            [toc] if toc & 3 == 0 => *toc | 1,
            [toc, 0xff, 0xfe] if toc & 3 == 0 => *toc,
            _ => return None,
        };
        return opus_quiet_packet(profile).map(|_| profile);
    }
    let mut dictionary = [0];
    silence::compact(encoded, format.minimum_lc3_bytes()?, &mut dictionary)?;
    Some(dictionary[0])
}

/// A single 10 ms TOC with no payload (native DTX), or CELT's exact
/// three-byte digital silence packet. Bit zero distinguishes these forms.
pub(crate) fn opus_quiet_packet(profile: u8) -> Option<([u8; 3], usize)> {
    let toc = profile & !1;
    let config = toc >> 3;
    if toc & 3 != 0 || !matches!(config, 0 | 4 | 8 | 12 | 14 | 18 | 22 | 26 | 30) {
        return None;
    }
    if profile & 1 == 1 {
        Some(([toc, 0, 0], 1))
    } else if config >= 16 {
        Some(([toc, 0xff, 0xfe], 3))
    } else {
        None
    }
}

pub(crate) fn typed_header(
    sequence: u64,
    signal: bool,
    next_slots: u8,
    format: PrimaryFormat,
    has_repair: bool,
) -> [u8; HEADER] {
    (((sequence as u32) & SEQUENCE_MASK)
        | ((format as u32) << FORMAT_SHIFT)
        | if has_repair { REPAIR } else { 0 }
        | if signal { SIGNAL } else { 0 }
        | if next_slots == 2 { LONG_NEXT } else { 0 })
    .to_le_bytes()
}

#[cfg(test)]
pub(crate) fn header(sequence: u64, signal: bool, next_slots: u8) -> [u8; HEADER] {
    typed_header(sequence, signal, next_slots, PrimaryFormat::Opus, false)
}

#[derive(Clone, Copy)]
enum Delivery {
    Original,
    Repeat,
    // When the worker is catching up, this slot's exact deadline becomes
    // known only after rendering the slots preceding it.
    RepeatThenOriginal(Instant),
}

struct Block {
    ingress: Option<crate::EvidenceTime>,
    delivery: Delivery,
    signal: bool,
    format: PrimaryFormat,
    sequence: u64,
    received: Instant,
    first_received: Instant,
    expires: Instant,
    repeat_decision_limit: Option<Instant>,
    slots: u8,
    next_slots: u8,
    data: [u8; linear::MAX_SOURCE],
    len: usize,
    protected: bool,
    tag: Option<AudioTag>,
}

impl Block {
    fn decision_expiry(&self, deadline: Instant) -> Instant {
        // A native original can still supersede an exact repeat until this
        // source's deadline. Only the hold paid at its first receipt may
        // cover that decision; duplicates and PCM retries cannot renew it.
        match self.repeat_decision_limit {
            Some(limit) if self.expires < deadline && deadline <= limit => limit,
            _ => self.expires,
        }
    }

    fn parts(&self) -> repair::FrameParts<'_> {
        repair::split(&self.data[..self.len], self.protected)
            .expect("queued codec payload was validated before storage")
    }

    fn previous_at(&self, sequence: u64, slots: u8) -> Option<(PrimaryFormat, &[u8])> {
        if !self.protected || self.slots != slots {
            return None;
        }
        let distance = self.sequence.checked_sub(sequence)?;
        let width = u64::from(slots);
        if !distance.is_multiple_of(width) {
            return None;
        }
        let parts = self.parts();
        let bytes = parts.repair(usize::try_from(distance / width).ok()?)?;
        Some((parts.earlier_format(self.format), bytes))
    }
}

// Only a gap-free suffix can lead into the carrier without extra concealment.
fn restart_source(
    frontier: u64,
    primary: u64,
    expected_slots: u8,
    mut has_source: impl FnMut(u64) -> bool,
) -> u64 {
    let floor = frontier.max(primary.saturating_sub(repair::MAX_HISTORY as u64));
    let mut start = primary;
    while expected_slots == 1 && start > floor && has_source(start - 1) {
        start -= 1;
    }
    start
}

#[derive(Clone, Copy)]
struct RestartHistory {
    primary: u64,
    expires: Instant,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Arrival {
    Accepted { signal: bool },
    // The worker will count this receipt once playback chooses this source.
    Standby,
    // A distant packet would reset the predictor for an already-published source.
    SettleBeforeRestart,
    Repeat,
    Ignored,
    Late,
}

// The repeat already settled playout, quality and packet finalization. Only
// native rate feedback remains open until the ordinary loss grace expires.
const REPEAT_RATE_CAPACITY: usize = 16;

// An observation without an identity makes its rate interval unavailable. Only overflow uses
// 1 ms bins, rounded upward relative to its first decision on the local clock.
const OVERFLOW_BINS: usize = LATE_GRACE.as_millis() as usize + 1;
struct UntrackedRateObservations {
    origin: Option<Instant>,
    first_due: Option<Instant>,
    bins: [Option<Instant>; OVERFLOW_BINS],
}
impl Default for UntrackedRateObservations {
    fn default() -> Self {
        Self { origin: None, first_due: None, bins: [None; OVERFLOW_BINS] }
    }
}
impl UntrackedRateObservations {
    fn record(&mut self, decision: Instant) {
        let origin = *self.origin.get_or_insert(decision);
        let expiry = decision + LATE_GRACE;
        let nanos = expiry.duration_since(origin).as_nanos();
        let tick = nanos.div_ceil(1_000_000);
        let due = expiry + Duration::from_nanos((tick * 1_000_000 - nanos) as u64);
        let index = (tick % OVERFLOW_BINS as u128) as usize;
        // drain_admitted expires old loss before deciding any group. At most
        // 41 future integer boundaries exist within this 40 ms local horizon.
        let prior = self.bins[index].get_or_insert(due);
        debug_assert_eq!(*prior, due);
        self.first_due = Some(self.first_due.map_or(due, |at| at.min(due)));
    }

    fn mature(&mut self, now: Instant) -> bool {
        if self.first_due.is_none_or(|at| at > now) { return false }
        self.first_due = None;
        for bin in &mut self.bins {
            if let Some(due) = *bin {
                if due <= now {
                    *bin = None;
                } else {
                    self.first_due = Some(self.first_due.map_or(due, |at| at.min(due)));
                }
            }
        }
        true
    }
}

struct RepeatRateObservation {
    format: PrimaryFormat,
    slots: u8,
    next_slots: u8,
    tag: Option<AudioTag>,
    valid_slots: u32,
    primary: [u8; MAX_PACKET],
    len: usize,
    live: bool,
}

struct MissingSlot {
    repeat_rate: Option<u8>,
    confirmed_by_repeat: bool,
    near_deadline_repair: Option<PublishedRepair>,
    sequence: u64,
    packet: u64,
    expires: Instant,
    missed_original: Option<MissedOriginal>,
}

const MAX_TAIL_HOLD_US: i64 = 24_000;
const TAIL_WINDOW: usize = 80;
const CLOSED_SLOTS: u64 = 64;
const REORDER_SLOTS: u64 = 8;

struct ArrivalTail {
    origin: Option<(u64, Instant)>,
    offsets: [i64; TAIL_WINDOW],
    ends: [u64; TAIL_WINDOW],
    newest: u64,
    received: u128,
    count: usize,
    cursor: usize,
}

// Prefer evidence from the newest output route when an older source finalizes late.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct PublishedRepair {
    route: u64,
    received: Instant,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct HoldOriginal {
    received: Instant,
    release_slack: Option<(usize, Duration)>,
}

// A loss report can be zero after late originals arrive, so it cannot establish
// that the decoder's extra hold is no longer useful. Keep a bounded receipt
// window independently of diagnostics and consume it at each feedback boundary.
#[derive(Default)]
struct HoldRecoveryEvidence {
    originals: [Option<HoldOriginal>; 10],
    cursor: usize,
    release_slots_since_boundary: usize,
    adverse: bool,
    near_deadline_repair: Option<PublishedRepair>,
}

impl HoldRecoveryEvidence {
    fn original(&mut self, received: Instant, slots: u8, release_slack: Option<(usize, Duration)>) {
        for _ in 0..slots {
            // A multi-slot primary must reach its earliest source deadline.
            // Its later slots do not establish any room beyond that deadline.
            self.originals[self.cursor] = Some(HoldOriginal { received, release_slack });
            self.cursor = (self.cursor + 1) % self.originals.len();
        }
        self.release_slots_since_boundary =
            (self.release_slots_since_boundary + usize::from(slots)).min(self.originals.len());
    }

    fn healthy(&self, now: Instant) -> bool {
        !self.adverse
            && self.originals.iter().all(|received| {
                received.is_some_and(|original| {
                    now.checked_duration_since(original.received)
                        .is_some_and(|age| age <= FEEDBACK_INTERVAL)
                })
            })
    }

    fn can_reduce(&self, applied: usize, advance: Duration) -> bool {
        if advance.is_zero() {
            return true;
        }
        if self.release_slots_since_boundary < self.originals.len() {
            return false;
        }
        let Some(first) = self.originals[0] else {
            return false;
        };
        let (mut earliest, mut latest) = (first.received, first.received);
        for entry in self.originals {
            let Some(source) = entry.filter(|source| {
                source.release_slack.is_some_and(|(at_hold, slack)| {
                    at_hold == applied && slack >= advance
                })
            }) else {
                return false;
            };
            earliest = earliest.min(source.received);
            latest = latest.max(source.received);
        }
        // Ten slots span 100 ms of media. Require real receipts to span at
        // least half that even when the scheduler never identifies a batch.
        latest.duration_since(earliest) >= Duration::from_millis(50)
    }

    fn invalidate_release_proof(&mut self) {
        // Keep observations of earlier native deliveries. An earlier deadline
        // needs a complete window on the new timing basis, replacing each slot.
        self.release_slots_since_boundary = 0;
    }

    fn clear(&mut self) {
        *self = Self::default();
    }
}

impl Default for ArrivalTail {
    fn default() -> Self {
        Self {
            origin: None,
            offsets: [0; TAIL_WINDOW],
            ends: [0; TAIL_WINDOW],
            newest: 0,
            received: 0,
            count: 0,
            cursor: 0,
        }
    }
}

impl ArrivalTail {
    fn extra_frames(&mut self, end: u64, slots: u8, at: Instant) -> usize {
        if end > self.newest {
            let shift = end - self.newest;
            self.received = if shift >= 128 {
                0
            } else {
                self.received << shift
            };
            self.newest = end;
        }
        let age = self.newest - end;
        if age < 128 {
            self.received |= ((1u128 << slots) - 1) << age;
        }
        self.ends[self.cursor] = end;
        let (first, origin) = *self.origin.get_or_insert((end, at));
        let media = (i128::from(end) - i128::from(first)) * 10_000;
        let current = (at.saturating_duration_since(origin).as_micros() as i128 - media)
            .clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64;
        self.offsets[self.cursor] = current;
        self.cursor = (self.cursor + 1) % TAIL_WINDOW;
        self.count = (self.count + 1).min(TAIL_WINDOW);
        // Let 80 ms elapse before treating an unreceived media slot as a gap.
        // The additional reserve is for fully delivered, moderate jitter only.
        if ((self.received >> REORDER_SLOTS) as u64) != u64::MAX {
            return 0;
        }
        let last = self.newest.saturating_sub(REORDER_SLOTS);
        let first = last.saturating_sub(CLOSED_SLOTS);
        let mut work = [0i64; CLOSED_SLOTS as usize];
        let mut n = 0;
        for i in 0..self.count {
            if self.ends[i] > first && self.ends[i] <= last {
                if n == work.len() {
                    return 0;
                }
                work[n] = self.offsets[i];
                n += 1;
            }
        }
        if n < 2 {
            return 0;
        }
        let values = &mut work[..n];
        values.sort_unstable();
        let median = values[n / 2];
        let limit = median.saturating_add(MAX_TAIL_HOLD_US);
        if current > limit || values[n - 1] > limit {
            return 0;
        }
        let tail = current.min(values[n - 2]).saturating_sub(median);
        let extra = tail.saturating_sub(JITTER_HOLD.as_micros() as i64).max(0) as usize;
        (extra * FRAMES_PER_MS).div_ceil(1000)
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct DeadlineMissEvidence {
    // Counts 10 ms media slots with absent primaries at a decode decision.
    // Evidence from later received media excludes unconfirmed pause tails.
    pub(crate) slots: u64,
    pub(crate) runs: u64,
    pub(crate) multi_slot_runs: u64,
    pub(crate) longest_run_slots: u64,
}

#[derive(Default)]
struct DeadlineMissRun {
    // Missing slots at the live edge may be the tail of a deliberate pause.
    pending: Option<(u64, u64)>,
    confirmed_run_slots: u64,
    evidence: DeadlineMissEvidence,
}

impl DeadlineMissRun {
    fn miss(&mut self, first: u64, slots: u8, later_sequence: Option<u64>) {
        if self.pending.is_some_and(|(_, end)| end != first) {
            self.end();
        }
        let pending_start = self.pending.map_or(first, |(start, _)| start);
        self.pending = Some((pending_start, first + u64::from(slots)));
        if let Some(later_sequence) = later_sequence {
            self.confirm_through(later_sequence);
        }
    }

    fn confirm_through(&mut self, end: u64) {
        let Some((start, end_of_misses)) = self.pending else {
            return;
        };
        let confirmed_end = end.min(end_of_misses);
        let slots = confirmed_end.saturating_sub(start);
        if slots == 0 {
            return;
        }
        self.pending = (confirmed_end < end_of_misses).then_some((confirmed_end, end_of_misses));
        let previous = self.confirmed_run_slots;
        let current = previous.saturating_add(slots);
        self.confirmed_run_slots = current;
        self.evidence.slots = self.evidence.slots.saturating_add(slots);
        self.evidence.runs += u64::from(previous == 0);
        self.evidence.multi_slot_runs += u64::from(previous < 2 && current >= 2);
        self.evidence.longest_run_slots = self.evidence.longest_run_slots.max(current);
    }

    fn end(&mut self) {
        self.pending = None;
        self.confirmed_run_slots = 0;
    }
}

#[derive(Clone, Copy)]
struct ProtectionWait {
    source: u64,
    cutoff: Instant,
    route: u64,
}

#[derive(Clone, Copy)]
struct OriginalFrontier {
    next: u64,
    route: u64,
    received: Instant,
    grew_output: bool,
    supply_callback: Option<(u64, usize)>,
}

#[derive(Clone, Copy)]
struct DeferredPressure {
    sequence: u64,
    received: Instant,
    slot: StagedSlot,
}

#[derive(Clone, Copy)]
struct PaidPressure {
    origin: DeferredPressure,
    prior_target: usize,
    raw_target: usize,
    frames: usize,
}

#[derive(Default)]
struct OutputSchedule {
    startup_prefix: Option<startup_prefix::StartupPrefix>,
    deferred_pressure: Option<DeferredPressure>,
    paid_pressure: Option<PaidPressure>,
    can_wait_for_history: bool,
    original_frontier: Option<OriginalFrontier>,
    restart_history: Option<RestartHistory>,
    protection: Option<ProtectionWait>,
    wake: Option<Instant>,
    waiting_for_output: bool,
    opus_retry: Option<OpusCapacityRetry>,
    awaiting_first_reader: bool,
    buffered_source: bool,
    prior_silent: bool,
    last_silence_cut: Option<Instant>,
}

struct IdleBoundary {
    next: u64,
    drained_concealment: bool,
}

pub(crate) struct Playback {
    pub(crate) fragments: linear::Fragments,
    decoder: PrimaryDecoder,
    opus_repeats: [Option<OpusRepeat>; OPUS_REPEAT_WINDOW],
    opus_repeat_decoder: Option<Decoder>,
    opus_repeat_ready: bool,
    standby_decoder: Option<PrimaryDecoder>,
    cue_buffer: Option<Box<demand_source::CueBuffer>>,
    open_source: Option<OpenSource>,
    pair_standby: Option<paired_standby::PairStandby>,
    pair_decoder: Option<PrimaryDecoder>,
    #[cfg(feature = "receive-burst-diagnostics")]
    burst: BurstObserver,
    blocks: Vec<Block>,
    quiet: QuietHistory,
    next: Option<u64>,
    deadline: Option<Instant>,
    expected_slots: u8,
    concealed: u8,
    good: u32,
    missing: u32,
    // Preserve the original playout-adversity interval independently of rate maturity.
    hold_observed_loss: bool,
    feedback_at: Instant,
    fade_in: bool,
    // Allow reordered packets to settle before classifying a concealed slot as lost.
    provisional: VecDeque<MissingSlot>,
    repeat_rates: [Option<RepeatRateObservation>; REPEAT_RATE_CAPACITY],
    untracked_rate: UntrackedRateObservations,
    rate_sample_incomplete: bool,
    finalized_packets: u64,
    decode_evidence: DecodeEvidence,
    #[cfg(test)]
    adjacent_native_cadence_disabled: bool,
    quality: crate::quality::SourceQuality,
    deadline_misses: DeadlineMissRun,
    highest_received: Option<u64>,
    last_original_end: Option<u64>,
    unconfirmed_tail: VecDeque<(u64, u8)>,
    stalled_after: Option<IdleBoundary>,
    arrivals: ArrivalTail,
    target_extra: usize,
    measured_hold: MeasuredHold,
    measured_pcm: MeasuredPcm,
    protection_preference: u8,
    floor_enabled: bool,
    floor_participated: bool,
    applied_extra: usize,
    schedule: OutputSchedule,
    decay_at: Instant,
    late_hold_until: Option<Instant>,
    hold_recovery: HoldRecoveryEvidence,
}

#[derive(Default)]
pub(crate) enum ReceivedEncodingUpdate {
    #[default]
    Unchanged,
    Reset,
    Decoded(crate::ReceivedAudioEncoding, Instant),
}

#[derive(Default)]
pub(crate) struct DecodeEvidence {
    #[cfg(test)]
    pub(crate) native_commits: Vec<(u64, Instant, Instant, Instant, u64, Option<usize>)>,
    pub(crate) received_encoding: ReceivedEncodingUpdate,
    pub(crate) playback_original: Option<(u64, crate::EvidenceTime)>,
    pub(crate) upgraded_signal_packets: u64,
    pub(crate) standby_received_packets: u64,
    pub(crate) standby_received_signal_packets: u64,
    pub(crate) standby_late_packets: u64,
    pub(crate) original_frames: u64,
    pub(crate) fec_frames: u64,
    pub(crate) repeat_frames: u64,
    pub(crate) history_frames: u64,
    // Subset of exact repair whose carrier arrived after the source deadline.
    // All frame counts describe decoded PCM, not downstream presentation.
    pub(crate) repair_after_deadline_frames: u64,
    pub(crate) plc_frames: u64,
    pub(crate) reorder_discarded_slots: u64,
    pub(crate) direct_expiry_discarded_slots: u64,
    pub(crate) retired_silent_frames: u64,
    pub(crate) primary_timing: Option<DecodeTiming>,
    pub(crate) deadline_misses: DeadlineMissEvidence,
}

pub(crate) struct DecodeTiming {
    pub(crate) elapsed: Duration,
    pub(crate) observed_at: Instant,
    pub(crate) received_at: Instant,
    pub(crate) deadline: Instant,
    pub(crate) hold: Duration,
    pub(crate) buffered_packets: usize,
}

/// Source of an ordinary single-slot PCM interval before it enters the output FIFO.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DecodedSource {
    pub(crate) sequence: u64,
    pub(crate) arrival: u8,
    pub(crate) decision: u8,
}

#[derive(Clone, Copy)]
pub(crate) struct OutputState {
    pub(crate) buffered: bool,
    pub(crate) interrupts_clean_playback: bool,
    pub(crate) measured_recovery: Option<(u64, usize)>,
    pub(crate) timing_recovery: usize,
}

impl OutputState {
    pub(crate) fn recovery_for_route(self, route: u64, frames: usize) -> (usize, usize) {
        match self.measured_recovery {
            Some((owner, measured)) if route == owner => (frames, measured + self.timing_recovery),
            Some((_, measured)) => (frames - measured, self.timing_recovery),
            None => (frames, self.timing_recovery),
        }
    }
}

impl Playback {
    pub(crate) fn new(decoder: PrimaryDecoder, now: Instant) -> Self {
        Self {
            decoder,
            fragments: Default::default(),
            opus_repeats: std::array::from_fn(|_| None),
            opus_repeat_decoder: None,
            opus_repeat_ready: false,
            standby_decoder: None,
            cue_buffer: None,
            open_source: None,
            pair_standby: None,
            pair_decoder: None,
            #[cfg(feature = "receive-burst-diagnostics")]
            burst: BurstObserver::default(),
            blocks: Vec::with_capacity(MAX_READY_SLOTS),
            quiet: QuietHistory::default(),
            next: None,
            deadline: None,
            expected_slots: 1,
            concealed: 0,
            good: 0,
            missing: 0,
            hold_observed_loss: false,
            feedback_at: now + FEEDBACK_INTERVAL,
            fade_in: true,
            provisional: VecDeque::with_capacity(16),
            repeat_rates: std::array::from_fn(|_| None),
            untracked_rate: UntrackedRateObservations::default(),
            rate_sample_incomplete: false,
            finalized_packets: 0,
            decode_evidence: DecodeEvidence::default(),
            #[cfg(test)]
            adjacent_native_cadence_disabled: false,
            quality: crate::quality::SourceQuality::default(),
            deadline_misses: DeadlineMissRun::default(),
            highest_received: None,
            last_original_end: None,
            stalled_after: None,
            unconfirmed_tail: VecDeque::with_capacity(usize::from(MAX_CONCEAL)),
            arrivals: ArrivalTail::default(),
            target_extra: 0,
            measured_hold: MeasuredHold::default(),
            measured_pcm: MeasuredPcm::default(),
            protection_preference: 100,
            floor_enabled: false,
            floor_participated: false,
            applied_extra: 0,
            schedule: OutputSchedule::default(),
            decay_at: now + HOLD_DECAY,
            late_hold_until: None,
            hold_recovery: HoldRecoveryEvidence::default(),
        }
    }

    pub(crate) fn reset(&mut self, now: Instant) {
        self.fragments = Default::default();
        self.opus_repeats = std::array::from_fn(|_| None);
        self.opus_repeat_decoder = None;
        self.opus_repeat_ready = false;
        self.open_source = None;
        self.pair_standby = None;
        self.detach_cue();
        self.decoder.reset();
        self.standby_decoder = None;
        self.blocks.clear();
        self.quiet = QuietHistory::default();
        self.schedule = OutputSchedule::default();
        self.next = None;
        self.deadline = None;
        self.expected_slots = 1;
        self.concealed = 0;
        self.good = 0;
        self.missing = 0;
        self.hold_observed_loss = false;
        self.feedback_at = now + FEEDBACK_INTERVAL;
        self.fade_in = true;
        self.provisional.clear();
        self.repeat_rates = std::array::from_fn(|_| None);
        self.untracked_rate = UntrackedRateObservations::default();
        self.rate_sample_incomplete = false;
        self.finalized_packets = 0;
        self.decode_evidence = DecodeEvidence::default();
        self.quality = crate::quality::SourceQuality::default();
        self.deadline_misses = DeadlineMissRun::default();
        self.highest_received = None;
        self.last_original_end = None;
        self.stalled_after = None;
        self.unconfirmed_tail.clear();
        self.arrivals = ArrivalTail::default();
        self.target_extra = 0;
        self.measured_hold = MeasuredHold::default();
        self.measured_pcm = MeasuredPcm::default();
        self.applied_extra = 0;
        self.late_hold_until = None;
        self.decay_at = now + HOLD_DECAY;
        self.hold_recovery.clear();
        self.floor_participated = false;
        self.seed_protection_floor();
    }

    pub(crate) fn with_protection_floor(mut self, protection: u8) -> Self {
        self.floor_enabled = true;
        self.set_protection_preference(protection);
        self
    }

    /// Apply the selected source reserve using the existing committed slew.
    pub(crate) fn set_protection_preference(&mut self, protection: u8) {
        let protection = protection.min(100);
        if self.protection_preference != protection {
            self.schedule.opus_retry = None;
            self.schedule.paid_pressure = None;
            self.hold_recovery.invalidate_release_proof();
        }
        self.protection_preference = protection;
        self.seed_protection_floor();
    }

    fn seed_protection_floor(&mut self) {
        if self.floor_enabled && self.next.is_none() && self.deadline.is_none()
            && self.highest_received.is_none()
        {
            let ordinary = self.protected_targets(self.target_extra, self.measured_hold.target);
            let extra = self.floor_frames().saturating_sub(ordinary);
            self.applied_extra = ordinary + extra;
            self.measured_pcm.seed_timing(extra);
            self.floor_participated = extra != 0;
        }
    }

    fn floor_frames(&self) -> usize {
        if self.floor_enabled {
            (28 * FRAMES_PER_MS * usize::from(self.protection_preference)).div_ceil(100)
        } else {
            0
        }
    }

    fn receipt_hold_frames(&self) -> usize {
        if self.floor_frames() != 0 || self.floor_participated {
            self.applied_extra.min(self.protected_targets(self.target_extra, self.measured_hold.target))
        } else {
            self.applied_extra
        }
    }

    #[cfg(test)]
    pub(crate) fn disable_adjacent_native_cadence_for_test(&mut self) {
        self.adjacent_native_cadence_disabled = true;
    }

    // Preserve the ordinary cadence when the live route already holds the
    // exact adjacent original through that deadline.
    fn adjacent_native_conceal_due(
        &self, now: Instant, ordinary_due: Instant,
        reset_due: Instant, next: u64, slots: u8, retire: bool,
        published: Option<u64>, capacity: Option<OutputCapacity>,
    ) -> Instant {
        #[cfg(test)]
        if self.adjacent_native_cadence_disabled {
            return reset_due;
        }
        let first = self.blocks.iter().min_by_key(|block| block.sequence);
        let playing = capacity.and_then(|capacity| capacity.playing_route);
        let eligible = !retire && slots == 1 && self.expected_slots == 1
            && now <= ordinary_due && ordinary_due <= reset_due
            && published.is_some() && published == playing
            && first.is_some_and(|block| {
                block.sequence == next && block.slots == 1 && block.next_slots == 1
                    && !block.protected && matches!(block.delivery, Delivery::Original)
                    && block.received <= now && block.expires >= ordinary_due
                    && block.format.channels().is_some_and(|channels|
                        crate::lc3::valid_original(channels, block.parts().primary()))
            });
        if eligible { ordinary_due } else { reset_due }
    }

    fn effective_target_extra(&self) -> usize {
        self.protected_target(self.target_extra)
    }

    fn protected_target(&self, extra: usize) -> usize {
        self.protected_targets(extra, self.measured_hold.target).max(self.floor_frames())
    }

    fn protected_targets(&self, extra: usize, measured: usize) -> usize {
        let protection = usize::from(self.protection_preference);
        let ordinary = extra * (100 + protection);
        let learned = measured.saturating_sub(extra);
        (ordinary + 2 * protection * learned).div_ceil(200).max(extra.min(LATE_HOLD_STEP))
    }

    pub(crate) fn set_measured_hold_route(&mut self, route: u64) {
        self.measured_pcm.set_route(route);
        if self.measured_hold.route != Some(route) {
            self.reset_measured_hold();
            self.measured_hold.route = Some(route);
        }
    }

    fn reset_measured_hold(&mut self) {
        self.schedule.opus_retry = None;
        self.opus_repeats = std::array::from_fn(|_| None);
        self.opus_repeat_ready = false;
        self.measured_hold = MeasuredHold::default();
        self.hold_recovery.invalidate_release_proof();
        for slot in &mut self.provisional {
            slot.missed_original = None;
        }
    }

    fn observe_missed_original(
        &mut self,
        sequence: u64,
        slots: u8,
        format: PrimaryFormat,
        primary: &[u8],
        received: Instant,
        route: u64,
    ) {
        let Some(miss) = self.provisional.iter().find_map(|slot| {
            (slot.packet == sequence && slot.sequence == sequence && received < slot.expires)
                .then_some(slot.missed_original).flatten()
        }) else { return };
        if self.measured_hold.route != Some(route) || miss.route != route || slots != 1
            || self.highest_received.is_none_or(|highest| highest <= sequence)
            || !format.channels().is_some_and(|channels| crate::lc3::valid_original(channels, primary))
        {
            return;
        }
        let prior = self.effective_target_extra();
        if self.measured_hold.observe(sequence, received, miss) && self.effective_target_extra() != prior {
            self.schedule.opus_retry = None;
            self.schedule.paid_pressure = None;
        }
    }

    fn retire_repeat_rate_scope(&mut self) {
        for rate in self.repeat_rates.iter_mut().flatten() {
            rate.live = false;
        }
    }

    fn finalize_missing(&mut self, now: Instant) {
        self.rate_sample_incomplete |= self.untracked_rate.mature(now);
        while self
            .provisional
            .front()
            .is_some_and(|slot| slot.expires <= now)
        {
            let slot = self.provisional.pop_front().unwrap();
            if let Some(key) = slot.repeat_rate {
                let rate = self.repeat_rates[usize::from(key)].take().unwrap();
                self.missing = self.missing.saturating_add(u32::from(rate.slots));
                continue;
            }
            // Concealment continues briefly when capture stops. A later sequence
            // must prove that media crossed the gap before either metric counts it.
            if slot.confirmed_by_repeat || self
                .highest_received
                .is_some_and(|highest| highest > slot.packet)
            {
                self.hold_recovery.near_deadline_repair = self
                    .hold_recovery
                    .near_deadline_repair
                    .max(slot.near_deadline_repair);
                self.missing = self.missing.saturating_add(1);
                self.hold_observed_loss = true;
                self.quality
                    .resolve(slot.packet, crate::quality::Outcome::Error);
                if self
                    .provisional
                    .front()
                    .is_none_or(|next| next.repeat_rate.is_some() || next.packet != slot.packet)
                {
                    self.finalized_packets += 1;
                }
            } else if let Some((_, slots)) = self
                .unconfirmed_tail
                .back_mut()
                .filter(|(packet, _)| *packet == slot.packet)
            {
                *slots += 1;
            } else {
                self.unconfirmed_tail.push_back((slot.packet, 1));
            }
        }
    }

    fn record_gap(&mut self, first: u64, end: u64, packet_slots: u8) {
        let mut cursor = first;
        for i in 0..self.quiet.spans.len() {
            let proof = self.quiet.spans[i].span;
            if proof.end <= cursor || proof.first >= end {
                continue;
            }
            self.record_missing_range(cursor, proof.first.min(end), packet_slots);
            cursor = proof.end.min(end);
        }
        self.record_missing_range(cursor, end, packet_slots);
    }

    fn record_missing_range(&mut self, first: u64, end: u64, packet_slots: u8) {
        let slots = end.saturating_sub(first).min(MAX_GAP_SLOTS);
        self.quality
            .missing_range(first, first + slots, packet_slots);
        self.missing = self.missing.saturating_add(slots as u32);
        self.hold_observed_loss |= slots != 0;
        // A missing packet has no header. Use the preceding packet's duration
        // announcement for the number of datagrams in an unobserved interval.
        self.finalized_packets += slots.div_ceil(u64::from(packet_slots));
    }

    pub(crate) fn take_lost_packets(&mut self) -> u64 {
        std::mem::take(&mut self.finalized_packets)
    }

    #[cfg(test)]
    pub(crate) fn source_deadline_for_test(&self) -> Option<(u64, Instant)> {
        self.next.zip(self.deadline)
    }
    #[cfg(test)]
    pub(crate) fn recovery_margin_for_test(&self) -> (usize, usize, usize) {
        (self.target_extra, self.effective_target_extra(), self.applied_extra)
    }
    #[cfg(test)]
    pub(crate) fn stream_hold_snapshot_for_test(&self) -> (usize, usize) {
        (self.measured_hold.target, self.receipt_hold_frames())
    }
    #[cfg(test)]
    pub(crate) fn feedback_at_for_test(&self) -> Instant { self.feedback_at }

    pub(crate) fn take_decode_evidence(&mut self) -> DecodeEvidence {
        self.decode_evidence.deadline_misses = std::mem::take(&mut self.deadline_misses.evidence);
        std::mem::take(&mut self.decode_evidence)
    }

    fn hold(&self) -> Duration {
        JITTER_HOLD + frame_duration(self.applied_extra)
    }

    fn retain_hold_after_adversity(&mut self, now: Instant) {
        self.decay_at = now + HOLD_DECAY;
        self.hold_recovery.adverse = true;
    }

    fn observe_original_timing(&mut self, received: Instant, deadline: Instant, now: Instant) {
        if received > deadline {
            // Even if a delayed worker can decode the original, its lateness
            // does not qualify the route for faster reserve decay.
            self.retain_hold_after_adversity(now);
            return;
        }
        if self.late_hold_until.is_some_and(|until| now < until)
            && self.applied_extra != 0
            && self.applied_extra <= LATE_HOLD_STEP
            && self.effective_target_extra() == self.applied_extra
            && deadline - received <= Duration::from_millis(1)
        {
            self.late_hold_until = self.late_hold_until.max(Some(received + LATE_HOLD_WINDOW));
        }
    }

    fn credit_late_native(&mut self, sequence: u64, slots: u8, recovered: usize, now: Instant) {
        self.quality
            .resolve(sequence, crate::quality::Outcome::Error);
        // A real late packet can confirm the slots it actually carried.
        self.deadline_misses
            .confirm_through(sequence + u64::from(slots));
        self.good += recovered as u32;
        if self.target_extra <= MAX_EXTRA_FRAMES {
            self.target_extra = (self.target_extra + LATE_HOLD_STEP).min(MAX_EXTRA_FRAMES);
        }
        self.late_hold_until = Some(now + LATE_HOLD_WINDOW);
        self.retain_hold_after_adversity(now);
        self.observe_tail(sequence + u64::from(slots), slots, now);
    }

    /// Frames actually added to committed native audio for a rescued source.
    pub(super) fn paid_pressure_frames(
        &self,
        standby: Option<&dyn StandbyOutput>,
        capacity: OutputCapacity,
        now: Instant,
    ) -> usize {
        let Some(paid) = self.schedule.paid_pressure else { return 0 };
        if self.protection_preference == 0 || self.target_extra != paid.raw_target
            || capacity.playing_route != Some(paid.origin.slot.route)
            || now.saturating_duration_since(paid.origin.received) > LATE_HOLD_WINDOW
            || !standby.is_some_and(|sink| sink.standby_route_current(paid.origin.slot))
        {
            return 0;
        }
        paid.frames.min(self.applied_extra.saturating_sub(paid.prior_target))
    }

    fn payable_pressure(
        &mut self,
        sink: Option<&dyn StandbyOutput>,
        capacity: Option<OutputCapacity>,
        sequence: u64,
        now: Instant,
        frames: usize,
    ) -> Option<(DeferredPressure, usize)> {
        let held = self.schedule.deferred_pressure?;
        // A capped request buys no additional reserve. Retire it without
        // postponing decay of the reserve already held by this route.
        if self.target_extra >= MAX_EXTRA_FRAMES
            || !sink.is_some_and(|sink| sink.standby_route_current(held.slot))
            || now.saturating_duration_since(held.received) > LATE_HOLD_WINDOW {
            self.schedule.deferred_pressure = None;
            return None;
        }
        let capacity = capacity?;
        if capacity.playing_route.is_some_and(|route| route != held.slot.route) {
            self.schedule.deferred_pressure = None;
            return None;
        }
        if sequence <= held.sequence || capacity.playing_route.is_none() {
            return None;
        }
        let target = (self.target_extra + LATE_HOLD_STEP).min(MAX_EXTRA_FRAMES);
        let effective = self.protected_target(target);
        if self.effective_target_extra() > self.protected_targets(self.target_extra, 0)
            && effective <= self.effective_target_extra()
        {
            self.schedule.deferred_pressure = None;
            return None;
        }
        let slew = effective.saturating_sub(self.applied_extra).min(SLEW_FRAMES);
        let needed = frames + slew;
        (capacity.writable_frames >= needed
            && capacity.route_frames.saturating_add(needed) <= OUTPUT_CEILING.saturating_sub(capacity.staging_advance))
            .then_some((held, target))
    }

    fn observe_tail(&mut self, end: u64, slots: u8, at: Instant) {
        let extra = self.arrivals.extra_frames(end, slots, at);
        if extra > MAX_EXTRA_FRAMES && extra >= self.target_extra {
            self.target_extra = extra;
            self.decay_at = at + HOLD_DECAY;
        }
    }

    pub(crate) fn active(&self) -> bool {
        self.next_wake().is_some()
    }

    #[cfg(feature = "receive-burst-diagnostics")]
    pub(crate) fn before_burst_intake(&mut self, control: &BurstControl) {
        self.burst.before_intake(control);
    }

    #[cfg(feature = "receive-burst-diagnostics")]
    pub(crate) fn burst_publication_scope(
        &self,
        control: &BurstControl,
        now: Instant,
    ) -> Option<crate::receive_burst::PublicationScope> {
        self.burst.publication_scope(control, now)
    }

    #[cfg(feature = "receive-burst-diagnostics")]
    pub(crate) fn begin_burst_poll(
        &mut self,
        control: &BurstControl,
        epoch: Instant,
        now: Instant,
        observation: impl FnOnce() -> crate::PollScalars,
    ) -> u64 {
        let active = self.active();
        if let Some(ordinal) = self.burst.begin(control, epoch, now, active) {
            self.burst.observe_poll(control, now, ordinal, observation);
        }
        self.deadline_misses.evidence.slots
    }

    #[cfg(feature = "receive-burst-diagnostics")]
    pub(crate) fn finish_burst_poll(&mut self, control: &BurstControl, now: Instant, before: u64) {
        self.burst
            .finish(now, self.deadline_misses.evidence.slots > before, control);
    }

    #[cfg(test)]
    pub(crate) fn ingest(&mut self, body: &[u8], now: Instant) -> Arrival {
        self.ingest_tagged(body, now, None)
    }

    #[cfg(test)]
    pub(crate) fn ingest_tagged(
        &mut self,
        body: &[u8],
        now: Instant,
        tag: Option<AudioTag>,
    ) -> Arrival {
        self.ingest_record(body, now, tag, false, None)
    }

    #[cfg(test)]
    pub(crate) fn ingest_repeat(
        &mut self,
        body: &[u8],
        now: Instant,
        tag: Option<AudioTag>,
    ) -> Arrival {
        self.ingest_record(body, now, tag, true, None)
    }

    #[cfg(test)]
    pub(crate) fn ingest_record(
        &mut self,
        body: &[u8],
        now: Instant,
        tag: Option<AudioTag>,
        repeat: bool,
        capacity: Option<OutputCapacity>,
    ) -> Arrival {
        self.ingest_record_at(body, now, tag, repeat, capacity, None)
    }

    pub(crate) fn ingest_record_at(
        &mut self,
        body: &[u8],
        now: Instant,
        tag: Option<AudioTag>,
        repeat: bool,
        capacity: Option<OutputCapacity>,
        ingress: Option<crate::EvidenceTime>,
    ) -> Arrival {
        let Some((header, bytes)) = body.split_at_checked(HEADER) else {
            return Arrival::Ignored;
        };
        let word = u32::from_le_bytes(header.try_into().unwrap());
        let Some(format) = PrimaryFormat::from_header(word) else {
            return Arrival::Ignored;
        };
        if repeat && format == PrimaryFormat::Opus {
            return self.ingest_opus_repeat(word, bytes, tag, now, capacity);
        }
        let protected = word & REPAIR != 0;
        let signal = word & SIGNAL != 0;
        if bytes.len() > linear::MAX_SOURCE
            || (bytes.len() > MAX_PACKET && format.is_lc3())
            || protected && !format.is_lc3()
            || repeat && (protected || !signal || !format.is_lc3())
        {
            return Arrival::Ignored;
        }
        let mut expanded;
        let bytes = if let Some(minimum) = format
            .minimum_lc3_bytes()
            .filter(|&minimum| !protected && word & SIGNAL == 0 && bytes.len() < minimum)
        {
            expanded = [0; MAX_PACKET];
            let Some(len) = silence::expand(bytes, minimum, &mut expanded) else {
                return Arrival::Ignored;
            };
            &expanded[..len]
        } else {
            bytes
        };
        let Some(parts) = repair::split(bytes, protected) else {
            return Arrival::Ignored;
        };
        let Some(slots) = parts.slots(format) else {
            return Arrival::Ignored;
        };
        #[cfg(feature = "audio-latency")]
        let tag = tag.filter(|tag| tag.frame < usize::from(slots) * FRAME_SAMPLES / CHANNELS);

        let sequence = unwrap_sequence(
            u64::from(word & SEQUENCE_MASK),
            self.next.or(self.highest_received),
        );
        if self.schedule.awaiting_first_reader && self.next.is_some_and(|next| sequence >= next) {
            // A later packet proves a gap but may have overtaken its predecessor.
            // The unopened device gives us the normal reorder opportunity.
            self.deadline = Some(now + self.hold());
            self.schedule.awaiting_first_reader = false;
        }
        if self.admit_quiet_boundary(sequence, now, repeat) {
            return Arrival::SettleBeforeRestart;
        }
        let next_slots = if word & LONG_NEXT == 0 { 1 } else { 2 };
        #[cfg(feature = "receive-burst-diagnostics")]
        let before_gap = self.deadline_misses.evidence.slots;
        #[cfg(feature = "receive-burst-diagnostics")]
        macro_rules! burst_arrival {
            ($kind:expr) => {
                self.burst.arrival(
                    now,
                    sequence,
                    slots,
                    next_slots,
                    $kind,
                    self.deadline_misses.evidence.slots > before_gap,
                )
            };
        }
        // A paused sender resumes at its next original slot, even after
        // concealment advances the cursor and clears the playout deadline.
        if self.deadline.is_none()
            && (self.last_original_end.is_some_and(|end| sequence < end)
                || self.next.is_some_and(|floor| sequence < floor))
        {
            #[cfg(feature = "receive-burst-diagnostics")]
            burst_arrival!(BurstKind::Ignore);
            return Arrival::Ignored;
        }
        // A resumed native primary may overlap speculative concealment. Its
        // carried predecessors can resume only at positions that never played.
        let restart_at = self.stalled_after.as_ref().map_or(sequence, |boundary| {
            if self.deadline.is_none()
                && self.next.is_none()
                && boundary.drained_concealment
                && self
                    .highest_received
                    .is_some_and(|last| last < boundary.next)
            {
                restart_source(boundary.next, sequence, self.expected_slots, |source| {
                    slots == 1
                        && parts
                            .repair((sequence - source) as usize)
                            .is_some_and(|unit| parts.earlier_format(format).slots(unit) == Some(1))
                })
            } else {
                sequence
            }
        });
        let first_lc3 = self.highest_received.is_none() && self.next.is_none()
            && !self.quiet.engaged() && format.is_lc3();
        let next = self.next.unwrap_or(sequence);
        let make_block = |age: Duration, applied_extra: usize| {
            let mut data = [0; linear::MAX_SOURCE];
            data[..bytes.len()].copy_from_slice(bytes);
            let lifetime = age + crate::ACTIVE_RECEIVE_WAIT;
            let max_lifetime = FRAME_TIME * MAX_READY_SLOTS as u32;
            Block {
                ingress,
                signal,
                delivery: if repeat {
                    Delivery::Repeat
                } else {
                    Delivery::Original
                },
                format,
                sequence,
                received: now,
                first_received: now,
                expires: now + lifetime.min(max_lifetime),
                repeat_decision_limit: (repeat && capacity.is_some() && applied_extra > 0)
                    .then(|| now + (lifetime + frame_duration(applied_extra)).min(max_lifetime)),
                slots,
                next_slots,
                data,
                len: bytes.len(),
                protected,
                tag,
            }
        };
        if sequence < next && !repeat && format.is_lc3()
            && self.admit_startup_original(sequence, slots, next_slots, now, capacity)
        {
            self.queue_startup_original(make_block(FRAME_TIME * MAX_REORDER as u32, self.receipt_hold_frames()));
            #[cfg(feature = "receive-burst-diagnostics")]
            burst_arrival!(BurstKind::Accept);
            return Arrival::Accepted { signal };
        }
        // The unsigned capture timeline has no predecessor before zero. A
        // truncated negative value cannot establish a forward discontinuity.
        if self.schedule.startup_prefix.is_some() && next < MAX_REORDER
            && sequence.saturating_sub(next) >= SEQUENCE_MODULUS - MAX_REORDER
        {
            return Arrival::Ignored;
        }
        if repeat && sequence < next {
            // A late copy cannot establish on-time arrival of the native packet.
            return Arrival::Ignored;
        }
        if sequence >= next && !self.blocks.iter().any(|block| block.sequence == sequence) {
            self.quality.observe(
                sequence,
                slots,
                next_slots,
                crate::quality::Outcome::Pending,
                now,
            );
        }
        let contested = self.open_source.is_some_and(|open| open.sequence == sequence);
        self.finalize_missing(now);
        self.deadline_misses.confirm_through(sequence);
        self.highest_received = Some(sequence.max(self.highest_received.unwrap_or(sequence)));
        while self
            .unconfirmed_tail
            .front()
            .is_some_and(|(packet, _)| *packet < sequence)
        {
            let (packet, slots) = self.unconfirmed_tail.pop_front().unwrap();
            self.record_gap(packet, sequence.min(packet + u64::from(slots)), slots);
        }
        if self.deadline.is_none() {
            self.late_hold_until = None;
            // Any speculative tail at or after a resumed sender's next sequence
            // belongs to the pause, not to a transmitted audio packet.
            if let Some(boundary) = self.stalled_after.take() {
                self.record_gap(boundary.next, restart_at, self.expected_slots);
            }
            self.unconfirmed_tail.clear();
            self.retire_repeat_rate_scope();
            self.provisional.retain(|slot| slot.repeat_rate.is_some() || slot.sequence < sequence);
        }
        if sequence < next && self.receive_pair_original(
            sequence, format, slots, signal, repeat, tag, parts.primary(), now,
        ) {
            return Arrival::Standby;
        }
        if !repeat && sequence < next && self.deadline.is_some() {
            if let Some(route) = capacity.and_then(|capacity| capacity.playing_route) {
                self.observe_missed_original(sequence, slots, format, parts.primary(), now, route);
            }
        }
        // Match the same packet identity and primary bytes as an in-queue
        // repeat-to-original upgrade, without re-decoding or changing playout.
        let matched_rate = if !repeat && signal && sequence < next {
            self.provisional.iter().position(|slot| slot.packet == sequence
                && slot.repeat_rate.and_then(|k| self.repeat_rates[usize::from(k)].as_ref()).is_some_and(|r| r.live && r.format == format
                    && r.slots == slots && r.next_slots == next_slots
                    && !matches!((tag, r.tag), (Some(a), Some(b)) if a != b)
                    && &r.primary[..r.len] == parts.primary()))
        } else { None };
        if let Some(i) = matched_rate {
            let key = self.provisional.remove(i).unwrap().repeat_rate.unwrap();
            let rate = self.repeat_rates[usize::from(key)].take().unwrap();
            self.good += rate.valid_slots;
            self.missing += u32::from(rate.slots) - rate.valid_slots;
        }
        let before = self.provisional.len();
        self.provisional.retain(|slot| slot.repeat_rate.is_some()
            || !(sequence..sequence + u64::from(slots)).contains(&slot.sequence));
        let recovered = before - self.provisional.len();
        // After inactivity the sender can resume at a slot we concealed during
        // silence. There is no live sender timeline to classify that as late.
        if sequence < next && recovered > 0 {
            self.credit_late_native(sequence, slots, recovered, now);
        }
        if sequence < next {
            #[cfg(feature = "receive-burst-diagnostics")]
            burst_arrival!(if recovered > 0 {
                BurstKind::Late
            } else {
                BurstKind::Ignore
            });
            return if recovered > 0 {
                Arrival::Late
            } else {
                Arrival::Ignored
            };
        }
        if let Some(block) = self
            .blocks
            .iter_mut()
            .find(|block| block.sequence == sequence)
        {
            if repeat
                || !matches!(block.delivery, Delivery::Repeat)
                || !signal
                || block.format != format
                || block.next_slots != next_slots
                || block.parts().primary() != parts.primary()
                || matches!((tag, block.tag), (Some(a), Some(b)) if a != b)
            {
                #[cfg(feature = "receive-burst-diagnostics")]
                burst_arrival!(BurstKind::Ignore);
                return Arrival::Ignored;
            }
            // Keep the original's useful predecessor data, including when a
            // repeat of this source arrived first. Render the source only once.
            block.data[..bytes.len()].copy_from_slice(bytes);
            block.len = bytes.len();
            block.protected = protected;
            // A late upgrade can confirm receipt. Only metadata that arrived
            // with the winning bytes may be published to the physical reader.
            if !self.open_source.is_some_and(|open| open.sequence == sequence && now > open.cutoff) {
                block.tag = tag.or(block.tag);
            }
            if let Some(open) = &mut self.open_source {
                open.needs_validation |= block.sequence == open.sequence || block.previous_at(open.sequence, 1).is_some();
            }
            if self.deadline.is_some_and(|deadline| now <= deadline) {
                block.delivery = Delivery::Original;
                block.received = now;
                if contested {
                    return Arrival::Standby;
                }
                self.quality
                    .resolve(sequence, crate::quality::Outcome::Received);
                self.observe_tail(sequence + u64::from(slots), slots, now);
                return Arrival::Accepted { signal };
            }
            block.delivery = Delivery::RepeatThenOriginal(now);
            return if contested { Arrival::Standby } else { Arrival::Ignored };
        }
        let prefix = capacity.and_then(|_| self.ready_span(next));
        let adjacent = !repeat
            && format.is_lc3()
            && prefix.is_some_and(|(span, announced)| {
                sequence - next == span as u64 && (span == 0 || announced == slots)
            });
        if adjacent
            && self.blocks.len() >= 2
            && self
                .blocks
                .iter()
                .filter(|block| now.saturating_duration_since(block.received) < FRAME_TIME)
                .count()
                >= 2
        {
            self.schedule.buffered_source = true;
        }
        let ready_continues = self.schedule.buffered_source && adjacent;
        let mut age = if ready_continues {
            FRAME_TIME * MAX_READY_SLOTS as u32
        } else {
            FRAME_TIME * MAX_REORDER as u32
        };
        if self.deadline.is_none() {
            self.reanchor(next, restart_at, now);
            if first_lc3 {
                self.schedule.startup_prefix = Some(startup_prefix::StartupPrefix::new(sequence, self.deadline.unwrap()));
            }
        } else if sequence - next >= MAX_REORDER
            && !self.quiet.bridges(next, sequence, self.blocks.len()) {
            if let Some(room) = capacity.filter(|c| {
                adjacent
                    && c.writable_frames.saturating_add(4 * FRAMES_PER_MS)
                        >= FRAME_SAMPLES / CHANNELS
            }) {
                // The run has no holes. Keep every whole original whose source
                // position and lifetime still fit, including on repeated arrivals.
                let slot_frames = FRAME_SAMPLES / CHANNELS;
                let incoming_slots = usize::from(slots);
                let demand = ((sequence - next) as usize + incoming_slots) * slot_frames;
                let ordinary = READY_FRAMES
                    .min((READY_FRAMES + OUTPUT_CEILING).saturating_sub(room.route_frames));
                let max_ready = MAX_READY_SLOTS * slot_frames;
                let expanded = ready_continues || demand > ordinary + slot_frames;
                let span = if expanded { max_ready } else { READY_FRAMES };
                let available = span.min((span + OUTPUT_CEILING).saturating_sub(room.route_frames));
                let allowance = if expanded {
                    for block in &mut self.blocks {
                        if block.expires >= now {
                            block.expires = block.first_received + frame_duration(max_ready);
                        }
                    }
                    (available / slot_frames).saturating_sub(incoming_slots)
                } else {
                    available / slot_frames
                };
                let oldest = sequence.saturating_sub(allowance as u64);
                let first = self
                    .blocks
                    .iter()
                    .filter(|b| b.expires < now)
                    .map(|b| b.sequence + u64::from(b.slots))
                    .fold(oldest.max(next), u64::max);
                // The cap may intersect a two-slot carrier. Resume at the
                // next complete block, never inside the encoded aggregate.
                let first = self
                    .blocks
                    .iter()
                    .filter(|b| b.sequence >= first)
                    .map(|b| b.sequence)
                    .min()
                    .unwrap_or(sequence);
                if first > next {
                    if self.finish_standby_for_restart(now) {
                        return Arrival::SettleBeforeRestart;
                    }
                    self.blocks.retain(|b| b.sequence >= first);
                    self.decode_evidence.reorder_discarded_slots += first - next;
                    let due = self.deadline.unwrap().clamp(now, now + self.hold());
                    self.restart_decode(first, due);
                }
                self.schedule.buffered_source = expanded;
                age = frame_duration(span);
            } else if format.is_lc3()
                && capacity.is_some_and(|room| {
                    self.fits_sparse_span(next, sequence, slots, next_slots, now, room)
                })
            {
                // Leave the earned deadline and every accepted block's expiry intact.
                // Missing positions take their usual repair or concealment decision.
                // A repeat does not earn a larger disorder window.
                if !repeat {
                    age = frame_duration(READY_FRAMES);
                }
            } else {
                if self.finish_standby_for_restart(now) {
                    return Arrival::SettleBeforeRestart;
                }
                self.reanchor(next, sequence, now);
            }
        }
        if !repeat && !contested {
            self.observe_tail(sequence + u64::from(slots), slots, now);
        }
        let incoming = make_block(age, self.receipt_hold_frames());
        if restart_at < sequence {
            self.schedule.restart_history = Some(RestartHistory {
                primary: sequence,
                expires: incoming.expires,
            });
        }
        if let Some(open) = &mut self.open_source {
            open.needs_validation |= incoming.sequence == open.sequence || incoming.previous_at(open.sequence, 1).is_some();
        }
        self.blocks.push(incoming);
        #[cfg(feature = "receive-burst-diagnostics")]
        burst_arrival!(BurstKind::Accept);
        if repeat {
            Arrival::Repeat
        } else if contested {
            Arrival::Standby
        } else {
            self.quality
                .resolve(sequence, crate::quality::Outcome::Received);
            Arrival::Accepted { signal }
        }
    }

    fn finish_standby_for_restart(&mut self, now: Instant) -> bool {
        if self.expire_pair_for_restart(now) {
            return true;
        }
        if let Some(open) = self.open_source.as_mut() {
            open.cutoff = open.cutoff.min(now);
            open.funded = false;
            return true;
        }
        if self.parked_cue().is_some() {
            // Retire the physical tail before intake resets the predictor.
            // The receive worker then reprocesses the same packet.
            self.invalidate_cue();
            return true;
        }
        false
    }

    fn reanchor(&mut self, next: u64, sequence: u64, now: Instant) {
        let mut start = sequence;
        let mut deadline = now + self.hold();
        if let Some(previous_deadline) = self.deadline {
            // Work back from the incoming block. Each predecessor must fit
            // without delaying any retained source past one reorder window.
            self.blocks
                .sort_unstable_by_key(|block| std::cmp::Reverse(block.sequence));
            let window = FRAME_TIME * MAX_REORDER as u32;
            let mut latest_start = now + window;
            let mut kept = 0;
            for block in &self.blocks {
                if block.sequence + u64::from(block.slots) != start
                    || sequence - block.sequence >= MAX_REORDER
                {
                    break;
                }
                // Include the largest positive deadline correction and hold slew
                // that drain_tagged can apply after decoding this predecessor.
                let spacing = FRAME_TIME * u32::from(block.next_slots)
                    + DEADLINE_CORRECTION
                    + frame_duration(SLEW_FRAMES);
                let expires = block.received + window;
                if expires < now || latest_start - now < spacing {
                    break;
                }
                latest_start = (latest_start - spacing).min(expires);
                start = block.sequence;
                kept += 1;
            }
            if kept != 0 {
                // Further arrivals can slide the window again before the next
                // poll. Preserve the earned deadline and start mature audio now.
                deadline = previous_deadline.clamp(now, deadline.min(latest_start));
            }
            let mut first = next;
            let mut packet_slots = self.expected_slots;
            while self.blocks.len() > kept {
                let block = self.blocks.pop().unwrap();
                let end = block.sequence + u64::from(block.slots);
                self.decode_evidence.reorder_discarded_slots +=
                    end.min(start).saturating_sub(first.max(block.sequence));
                self.record_gap(first, block.sequence, packet_slots);
                first = end;
                packet_slots = block.next_slots;
            }
            self.record_gap(first, start, packet_slots);
        }
        self.restart_decode(start, deadline);
    }

    fn restart_decode(&mut self, start: u64, deadline: Instant) {
        self.retire_repeat_rate_scope();
        self.reset_measured_hold();
        self.decode_evidence.received_encoding = ReceivedEncodingUpdate::Reset;
        self.finish_startup_prefix();
        self.deadline_misses.end();
        self.schedule = OutputSchedule {
            last_silence_cut: self.schedule.last_silence_cut,
            ..OutputSchedule::default()
        };
        self.arrivals = ArrivalTail::default();
        self.invalidate_cue();
        self.decoder.reset();
        self.next = Some(start);
        self.deadline = Some(deadline);
        self.concealed = 0;
        self.fade_in = true;
    }

    #[cfg(test)]
    pub(crate) fn drain(&mut self, now: Instant, mut output: impl FnMut(&[i16], bool)) {
        self.drain_with_recovery(now, |pcm, concealed, _| output(pcm, concealed));
    }

    #[cfg(test)]
    pub(crate) fn drain_with_recovery(
        &mut self,
        now: Instant,
        mut output: impl FnMut(&[i16], bool, usize),
    ) {
        self.drain_tagged(
            now,
            || (),
            |(), pcm, concealed, recovery, _| output(pcm, concealed, recovery),
        );
    }

    // Bound disordered source time, including holes, by the ordinary ready budget.
    // Expansion beyond this interval belongs only to a verified consecutive run.
    fn fits_sparse_span(
        &self,
        next: u64,
        sequence: u64,
        slots: u8,
        next_slots: u8,
        now: Instant,
        capacity: OutputCapacity,
    ) -> bool {
        const ORDINARY_SLOTS: usize = READY_FRAMES / (FRAME_SAMPLES / CHANNELS);
        // Compressed intake does not write PCM. A transiently full ring still
        // has room on the source timeline; drain checks each real PCM write.
        let available =
            READY_FRAMES.min((READY_FRAMES + OUTPUT_CEILING).saturating_sub(capacity.route_frames));
        let limit = available / (FRAME_SAMPLES / CHANNELS);
        let Some(offset) = sequence.checked_sub(next).filter(|&n| n < limit as u64) else {
            return false;
        };
        let mut end = offset as usize + usize::from(slots);
        if end > limit {
            return false;
        }
        let Some(head) = self.blocks.iter().find(|b| b.sequence == next) else {
            return false;
        };
        if !matches!(head.delivery, Delivery::Original)
            || !self
                .blocks
                .iter()
                .any(|b| b.expires >= now && matches!(b.delivery, Delivery::Original))
        {
            return false;
        }
        let mut starts = [(0, 0); ORDINARY_SLOTS];
        starts[offset as usize] = (slots, next_slots);
        for block in &self.blocks {
            let Some(offset) = block
                .sequence
                .checked_sub(next)
                .filter(|&n| n < limit as u64)
            else {
                return false;
            };
            let block_end = offset as usize + usize::from(block.slots);
            if !block.format.is_lc3() || block_end > limit {
                return false;
            }
            starts[offset as usize] = (block.slots, block.next_slots);
            end = end.max(block_end);
        }
        // Walk the same whole units the decoder would consume. Across a hole
        // the decoder uses the preceding announcement until a carrier arrives.
        // A skipped start means two carriers overlap or a hole clips a unit.
        let mut position = 0;
        let mut carriers = 0;
        let mut announced = head.slots;
        let mut adjacent = true;
        while position < end {
            let (width, next_width) = starts[position];
            if width == 0 {
                position += usize::from(announced);
                adjacent = false;
            } else {
                if adjacent && width != announced {
                    return false;
                }
                carriers += 1;
                position += usize::from(width);
                announced = next_width;
                adjacent = true;
            }
        }
        carriers == self.blocks.len() + 1
    }

    // Validate whole, ordered source coverage, irrespective of vector storage
    // order. Never interpret a partial aggregate or a repeat as ready original.
    fn ready_span(&self, next: u64) -> Option<(usize, u8)> {
        let mut starts = [(0u8, 0u8); MAX_READY_SLOTS];
        for block in &self.blocks {
            if !matches!(block.delivery, Delivery::Original) || !block.format.is_lc3() {
                return None;
            }
            let offset = usize::try_from(block.sequence.checked_sub(next)?).ok()?;
            let start = starts.get_mut(offset)?;
            if start.0 != 0 || offset + usize::from(block.slots) > MAX_READY_SLOTS {
                return None;
            }
            *start = (block.slots, block.next_slots);
        }
        let mut span = 0;
        let mut announced = self.expected_slots;
        for index in 0..self.blocks.len() {
            let &(width, next_width) = starts.get(span)?;
            if width == 0 || (index != 0 && width != announced) {
                return None;
            }
            span += usize::from(width);
            announced = next_width;
        }
        Some((span, announced))
    }

    pub(crate) fn next_wake(&self) -> Option<Instant> {
        self.schedule.wake.or(self.deadline)
    }

    #[cfg(any(unix, test))]
    pub(crate) fn ready_intake_at(&self) -> Option<Instant> {
        // A retry time is a sleep hint. A freed output slot or new carrier can
        // allow a due source to commit before that retry time.
        self.deadline.into_iter().chain(self.schedule.wake).min()
    }

    #[cfg(test)]
    pub(crate) fn protection_wake(&self) -> Option<Instant> {
        self.schedule
            .protection
            .map(|wait| wait.cutoff)
            .filter(|&cutoff| self.schedule.wake == Some(cutoff))
    }

    // Wait only on PCM already owned by this live route. An arriving original
    // or usable repair can commit before the wake, on the ordinary source clock.
    fn wait_for_missing_source(
        &mut self,
        sequence: u64,
        now: Instant,
        deadline: Instant,
        capacity: OutputCapacity,
    ) -> bool {
        if self.expected_slots != 1 {
            return false;
        }
        let Some(route) = capacity.playing_route else {
            return false;
        };
        let previous = self.schedule.protection;
        if previous.is_some_and(|wait| wait.source != sequence || wait.route != route) {
            return false;
        }
        let funded = |window: Duration, reserve: usize| {
            let cutoff = deadline + window;
            let cutoff = previous.map_or(cutoff, |wait| cutoff.min(wait.cutoff));
            (now < cutoff
                && capacity.route_frames >= reserve + source_frames_during(cutoff - now))
                .then_some(cutoff)
        };
        let mut cutoff = None;
        let frontier = self.schedule.original_frontier
            .filter(|f| f.next == sequence && f.route == route);
        let mut successor = None;
        for block in &self.blocks {
            if block.previous_at(sequence, 1).is_some() {
                return false;
            }
            if block.sequence == sequence + 1 {
                successor = Some(block);
            }
        }
        if self.schedule.can_wait_for_history && successor.is_none() {
            let window = FIRST_HISTORY_HOLD
                .saturating_sub(self.hold())
                .min(crate::ACTIVE_RECEIVE_WAIT);
            cutoff = funded(window, crate::PLAYOUT_TARGET_FRAMES);
        }
        if capacity.callback_frames > 0 {
            let strength = u32::from(self.protection_preference);
            if self.schedule.can_wait_for_history && self.blocks.is_empty() {
                let callback = crate::playout::maximum_source_frames(capacity.callback_frames);
                cutoff = cutoff.max(funded(Duration::from_millis(1) * strength / 100, callback));
            }
            // A previously overtaken native successor does not establish fresh
            // forward progress. A new successor or a repeat resolves the slot now.
            let continuing = frontier.is_some_and(|f| successor.is_none_or(|b|
                matches!(b.delivery, Delivery::Original) && b.received < f.received
            ));
            if continuing
                && capacity.route_frames >= crate::playout::paired_callback_reserve(capacity.callback_frames)
            {
                // Preserve a whole source block even on a smaller device callback.
                // Keep a dispatch margin behind it for the decoder and interpolator.
                let block = (FRAME_SAMPLES / CHANNELS).max(capacity.callback_frames);
                let reserve = crate::playout::maximum_source_frames(block)
                    + source_frames_during(Duration::from_micros(500));
                cutoff = cutoff.max(funded(Duration::from_millis(3) * strength / 100, reserve));
            }
        }
        let Some(cutoff) = cutoff else {
            return false;
        };
        self.schedule.protection = Some(ProtectionWait {
            source: sequence,
            cutoff,
            route,
        });
        self.schedule.wake = Some(cutoff);
        true
    }

    fn expire_source(&mut self, sequence: u64, index: Option<usize>, slots: u8, now: Instant) {
        self.finish_startup_prefix();
        let end = if let Some(index) = index {
            self.blocks.swap_remove(index);
            let end = (sequence + u64::from(slots)).min(
                self.blocks
                    .iter()
                    .map(|b| b.sequence)
                    .min()
                    .unwrap_or(u64::MAX),
            );
            self.decode_evidence.reorder_discarded_slots += end - sequence;
            self.decode_evidence.direct_expiry_discarded_slots += end - sequence;
            end
        } else if let Some(start) = self.blocks.iter().map(|b| b.sequence).min() {
            self.record_gap(sequence, start, self.expected_slots);
            start
        } else {
            sequence
        };
        self.restart_after_discard(end, now, index.is_some());
    }

    fn restart_after_discard(&mut self, end: u64, now: Instant, accepted_floor: bool) {
        self.retire_repeat_rate_scope();
        self.reset_measured_hold();
        self.next = Some(end);
        self.schedule = OutputSchedule {
            last_silence_cut: self.schedule.last_silence_cut,
            ..OutputSchedule::default()
        };
        self.deadline_misses.end();
        self.schedule.deferred_pressure = None;
        self.schedule.paid_pressure = None;
        self.invalidate_cue();
        self.decoder.reset();
        self.fade_in = true;
        self.concealed = 0;
        if self.blocks.is_empty() {
            self.deadline = None;
            self.stalled_after = Some(IdleBoundary {
                next: end,
                drained_concealment: false,
            });
            // Speculative concealment after a pause does not retire a source that may
            // still arrive. A discarded accepted original does establish a resume floor.
            if !accepted_floor {
                self.next = None;
            }
        } else {
            self.deadline = Some(now);
        }
    }

    #[cfg(test)]
    pub(crate) fn drain_tagged<Owner>(
        &mut self,
        now: Instant,
        owner: impl FnMut() -> Owner,
        output: impl FnMut(Owner, &[i16], bool, usize, Option<AudioTag>),
    ) {
        self.drain_tagged_with_reserve(now, owner, |_, _, _| 0, output);
    }

    #[cfg(test)]
    pub(crate) fn drain_tagged_with_reserve<Owner>(
        &mut self,
        now: Instant,
        mut owner: impl FnMut() -> Owner,
        reuse: impl FnMut(&Owner, usize, usize) -> usize,
        mut output: impl FnMut(Owner, &[i16], bool, usize, Option<AudioTag>),
    ) {
        self.drain_admitted(
            now,
            None,
            4,
            || (owner(), None),
            reuse,
            false,
            |o, p, c, r, t, _, _| {
                output(o, p, c, r, t);
                Some(0)
            },
        );
    }

    #[cfg(test)]
    pub(crate) fn drain_to_output<Owner>(
        &mut self,
        now: Instant,
        owner: impl FnMut() -> (Owner, OutputCapacity),
        reuse: impl FnMut(&Owner, usize, usize) -> usize,
        mut output: impl FnMut(Owner, &[i16], bool, usize, Option<AudioTag>, bool),
    ) {
        self.drain_to_route(now, owner, reuse, |o, p, c, r, t, b| {
            output(o, p, c, r, t, b.buffered);
            Some(0)
        });
    }

    // A fully published block returns its route token, including when the
    // route is still priming. Partial writes and stale output return None.
    #[cfg(test)]
    pub(crate) fn drain_to_route<Owner>(
        &mut self,
        now: Instant,
        owner: impl FnMut() -> (Owner, OutputCapacity),
        reuse: impl FnMut(&Owner, usize, usize) -> usize,
        output: impl FnMut(Owner, &[i16], bool, usize, Option<AudioTag>, OutputState) -> Option<u64>,
    ) {
        self.drain_to_route_protected(now, None, owner, reuse, output);
    }

    pub(crate) fn drain_to_route_protected<Owner>(
        &mut self,
        now: Instant,
        standby: Option<&dyn StandbyOutput>,
        owner: impl FnMut() -> (Owner, OutputCapacity),
        reuse: impl FnMut(&Owner, usize, usize) -> usize,
        output: impl FnMut(Owner, &[i16], bool, usize, Option<AudioTag>, OutputState) -> Option<u64>,
    ) {
        self.drain_to_route_budget(now, standby, 4, owner, reuse, output);
    }

    pub(crate) fn drain_to_route_budget<Owner>(
        &mut self,
        now: Instant,
        standby: Option<&dyn StandbyOutput>,
        budget: usize,
        owner: impl FnMut() -> (Owner, OutputCapacity),
        reuse: impl FnMut(&Owner, usize, usize) -> usize,
        mut output: impl FnMut(Owner, &[i16], bool, usize, Option<AudioTag>, OutputState) -> Option<u64>,
    ) {
        self.drain_to_route_budget_observed(
            now, standby, budget, owner, reuse, false,
            |o, pcm, concealed, recovery, tag, state, _| {
                output(o, pcm, concealed, recovery, tag, state)
            },
        );
    }

    pub(crate) fn drain_to_route_budget_observed<Owner>(
        &mut self,
        now: Instant,
        standby: Option<&dyn StandbyOutput>,
        budget: usize,
        mut owner: impl FnMut() -> (Owner, OutputCapacity),
        reuse: impl FnMut(&Owner, usize, usize) -> usize,
        observe_source: bool,
        output: impl FnMut(Owner, &[i16], bool, usize, Option<AudioTag>, OutputState, Option<DecodedSource>) -> Option<u64>,
    ) {
        self.drain_admitted(
            now,
            standby,
            budget,
            || {
                let (owner, capacity) = owner();
                (owner, Some(capacity))
            },
            reuse,
            observe_source,
            output,
        );
    }

    fn drain_admitted<Owner>(
        &mut self,
        now: Instant,
        standby: Option<&dyn StandbyOutput>,
        budget: usize,
        mut snapshot: impl FnMut() -> (Owner, Option<OutputCapacity>),
        mut reuse: impl FnMut(&Owner, usize, usize) -> usize,
        observe_source: bool,
        mut output: impl FnMut(Owner, &[i16], bool, usize, Option<AudioTag>, OutputState, Option<DecodedSource>) -> Option<u64>,
    ) {
        #[cfg(not(feature = "receive-burst-diagnostics"))]
        let _ = observe_source;
        let demand = standby.and_then(|sink| sink.demand_output());
        if demand.is_none() && self.parked_cue().is_some() {
            // Only the owning sink can decide the fate of the physical tail.
            return;
        }
        let retired = budget > 0 && demand.is_some_and(|sink| self.reconcile_cue(sink, now));
        if self.schedule.awaiting_first_reader {
            if self.deadline.is_some() {
                self.schedule.awaiting_first_reader = false;
            } else if standby.is_some_and(|sink| !sink.first_device_callback_pending()) {
                self.schedule.awaiting_first_reader = false;
                self.deadline = Some(now + self.hold());
            }
        }
        if let Some(sink) = standby {
            self.settle_pair(sink, now, false);
        }
        self.finalize_missing(now);
        self.schedule.wake = None;
        let mut remaining = budget - usize::from(retired);
        while remaining > 0 {
            remaining -= 1;
            let Some(mut deadline) = self.deadline else {
                return;
            };
            let mut sequence = self.next.unwrap();
            if self.quiet.engaged() {
                deadline = self.resumed_source_due(sequence, deadline);
                self.deadline = Some(deadline);
                match self.render_quiet(
                    now, deadline, sequence, &mut snapshot,
                    &mut |o, pcm, concealed, recovery, tag, state| {
                        output(o, pcm, concealed, recovery, tag, state, None)
                    },
                ) {
                    QuietPoll::Ordinary => (),
                    QuietPoll::Wait => return,
                    QuietPoll::Rendered => continue,
                }
            }
            if self.blocks.is_empty() && now >= deadline
                && self.open_source.is_none() && self.parked_cue().is_none()
                && standby.is_some_and(|sink| sink.first_device_callback_pending())
            {
                // No later source establishes a loss, and the speaker has never
                // requested a sample on this route. Keep the next position and
                // its predictor for the next capture or actual speaker demand.
                self.schedule.awaiting_first_reader = true;
                self.schedule.wake = None;
                self.deadline = None;
                self.schedule.opus_retry = None;
                self.opus_repeats = std::array::from_fn(|_| None);
                return;
            }
            if let Some(restart) = self.schedule.restart_history {
                // A full output ring can consume the primary's remaining
                // lifetime. Recheck how many predecessor intervals still fit.
                let first_native = self.blocks.iter().map(|block| block.sequence).min();
                let expansion = self
                    .effective_target_extra()
                    .saturating_sub(self.applied_extra)
                    .min(SLEW_FRAMES);
                let mut spacing = FRAME_TIME + frame_duration(expansion);
                if first_native.is_some_and(|source| source < restart.primary) {
                    spacing += DEADLINE_CORRECTION;
                }
                let time_left = restart.expires.saturating_duration_since(deadline.max(now));
                let affordable = (time_left.as_nanos() / spacing.as_nanos())
                    .min(repair::MAX_HISTORY as u128) as u64;
                let floor = restart.primary.saturating_sub(affordable);
                if sequence < floor {
                    // A separately received original always takes priority.
                    let resume = floor.min(first_native.unwrap_or(floor));
                    self.record_gap(sequence, resume, self.expected_slots);
                    self.next = Some(resume);
                    sequence = resume;
                }
                if sequence >= restart.primary {
                    self.schedule.restart_history = None;
                }
            }
            let mut index = self.blocks.iter().position(|b| b.sequence == sequence);
            let mut forced_fallback = false;
            let mut unplayed_native = None;
            let mut missed_repeat = false;
            let mut staged_carrier = None;
            let mut staged_repeat = false;
            let mut staged = None;
            let preserve_cadence = self.open_source.is_some_and(|open| open.preserve_cadence);
            if let Some(sink) = standby {
                match self.resolve_standby(sink, sequence, index, now) {
                    StandbyPoll::Ordinary => {}
                    StandbyPoll::Wait => return,
                    StandbyPoll::Settled(slot, selection) => {
                        staged = Some((sink, slot));
                        staged_repeat = selection == Selection::Repeat;
                        forced_fallback = selection == Selection::Fallback;
                        if let Selection::History(carrier) = selection { staged_carrier = Some(carrier); }
                        if let Some(i) = index {
                            let block = &self.blocks[i];
                            let native_at = match block.delivery {
                                Delivery::Original => Some(block.received),
                                Delivery::RepeatThenOriginal(at) => Some(at),
                                Delivery::Repeat => None,
                            };
                            if let Some(at) = native_at {
                                if selection == Selection::Primary {
                                    self.decode_evidence.standby_received_packets += 1;
                                    self.decode_evidence.standby_received_signal_packets += u64::from(block.signal);
                                    self.observe_tail(sequence + u64::from(block.slots), block.slots, at);
                                } else {
                                    unplayed_native = Some((at, block.signal));
                                }
                            } else {
                                missed_repeat = selection == Selection::Fallback;
                            }
                        }
                        if !matches!(selection, Selection::Primary | Selection::Repeat) {
                            index = None;
                        }
                    }
                }
            }
            let next_block = self
                .blocks
                .iter()
                .enumerate()
                .filter(|(_, b)| b.sequence > sequence)
                .min_by_key(|(_, b)| b.sequence)
                .map(|(i, _)| i);
            let slots = if staged.is_some() {
                1
            } else if let Some(i) = index {
                self.blocks[i].slots
            } else {
                next_block.map_or(self.expected_slots, |i| {
                    u64::from(self.expected_slots).min(self.blocks[i].sequence - sequence) as u8
                })
            };
            let (owner, capacity) = snapshot();
            if self.schedule.buffered_source
                && self.blocks.len() <= 1
                && capacity.is_some_and(|c| {
                    c.route_frames
                        .saturating_add(usize::from(slots) * FRAME_SAMPLES / CHANNELS)
                        <= crate::PLAYOUT_TARGET_FRAMES
                })
            {
                self.schedule.buffered_source = false;
            }
            // Capture the source's own cadence before admission or output slew.
            let applied_at_due = self.applied_extra;
            let mut cadence = deadline;
            let mut ordinary_admission = true;
            let mut waited = self.schedule.waiting_for_output;
            if let Some(capacity) = capacity.filter(|_| staged.is_none()) {
                let age = FRAME_TIME * MAX_REORDER as u32;
                // Existing PCM safety headroom covers a long worker interval.
                // This is a write ceiling, never a target the renderer must fill.
                // The deliberately reduced PCM depth must not pull decode decisions
                // forward merely by freeing space below the old staging ceiling.
                let room = OUTPUT_CEILING.saturating_sub(capacity.staging_advance);
                let mut due = deadline;
                if let Some((span, _)) = self.ready_span(sequence).filter(|_| self.blocks.len() > 1)
                {
                    // Decode a verified consecutive run as soon as the window fills,
                    // or in time for its last member to stay inside its age budget.
                    let spacing = FRAME_TIME + DEADLINE_CORRECTION + frame_duration(SLEW_FRAMES);
                    due = self.blocks.iter().fold(due, |due, b| {
                        let distance = (b.sequence - sequence) as u32;
                        due.min(
                            b.expires
                                .checked_sub(spacing * distance + 2 * crate::ACTIVE_RECEIVE_WAIT)
                                .unwrap_or(now),
                        )
                    });
                    if span >= MAX_REORDER as usize {
                        due = due.min(now);
                    }
                }
                let expires = match index {
                    Some(i) => self.blocks[i].decision_expiry(deadline),
                    None => self
                        .schedule
                        .restart_history
                        .map(|history| history.expires)
                        .unwrap_or(deadline + age + crate::ACTIVE_RECEIVE_WAIT),
                };
                // Existing routed PCM can already cover this original's
                // remaining hold. Stage the complete block behind it while
                // its bytes are live, keeping the following source on time.
                let remaining = deadline.saturating_duration_since(now);
                let preserve_expiring = due > expires
                    && now <= expires
                    && capacity.playing_route.is_some()
                    && remaining <= frame_duration(OUTPUT_CEILING)
                    && capacity.route_frames >= source_frames_during(remaining)
                    && index.is_some_and(|i| {
                        let b = &self.blocks[i];
                        b.format.is_lc3()
                            && match b.delivery {
                                Delivery::Original => true,
                                Delivery::RepeatThenOriginal(at) => at <= deadline,
                                Delivery::Repeat => false,
                            }
                    });
                // Spend only the time already added to native PCM on this route.
                // A rising target alone gives the next physical read no extra audio.
                let callback = capacity.stable_callback.and_then(|(_, frames)| {
                    let prior = self.schedule.original_frontier?;
                    (prior.next == sequence
                        && Some(prior.route) == capacity.playing_route
                        && prior.supply_callback == capacity.stable_callback
                        && frames > 0)
                        .then_some((frames, prior.grew_output))
                });
                let native_head = callback.filter(|_| {
                    capacity.staging_advance == 0
                        && !self.fade_in && self.concealed == 0
                        && !self.schedule.buffered_source
                        && self.schedule.restart_history.is_none()
                        && !waited && now < deadline && due == deadline && deadline <= expires
                        && index.is_some_and(|i| {
                            let b = &self.blocks[i];
                            b.slots == 1 && b.format.is_lc3()
                                && matches!(b.delivery, Delivery::Original)
                                && b.received <= deadline
                        })
                });
                let restore_supply = native_head.filter(|&(frames, grew)| frames <= FRAME_SAMPLES / CHANNELS
                    && !grew && self.effective_target_extra() == self.applied_extra).is_some_and(|(frames, _)| {
                    let shortage = crate::playout::missing_callback_frames(
                        capacity.route_frames, frames,
                    );
                    if shortage == 0 {
                        return false;
                    }
                    let paid = self.paid_pressure_frames(standby, capacity, now).min(shortage);
                    paid > 0 && remaining <= frame_duration(paid) && index.is_some_and(|i| {
                        let b = &self.blocks[i];
                        b.format.channels().is_some_and(|channels|
                            crate::lc3::valid_original(channels, b.parts().primary()))
                    })
                });
                // A wider physical request can need the next already received
                // authentic source before its nominal decode deadline. Use only
                // two confirmed same-device/route full callback entries and the
                // ordinary 10 ms source block; don't grow the target or replay
                // a missing/repaired source. The original cadence remains fixed.
                let wide_ready = native_head.filter(|&(frames, _)| frames > FRAME_SAMPLES / CHANNELS
                    && frames <= crate::playout::BUFFER_SAMPLES / CHANNELS)
                    .is_some_and(|(frames, grew)| {
                        let target = self.effective_target_extra();
                        let settled = target == self.applied_extra && !grew;
                        // A real late native predecessor may have earned ordinary
                        // reserve whose same-route six-frame slew is underway.
                        // Never count a new target, floor or provisional recovery.
                        let ordinary_growth = grew
                            && self.target_extra != 0
                            && self.applied_extra != 0
                            && self.applied_extra < target
                            && target == self.protected_targets(self.target_extra, 0)
                            && self.measured_hold.target == 0
                            && self.floor_frames() == 0
                            && !self.floor_participated
                            && self.schedule.paid_pressure.is_none();
                        if !settled && !ordinary_growth { return false; }
                        let block_frames = FRAME_SAMPLES / CHANNELS;
                        let supplied = capacity.route_frames.saturating_add(block_frames);
                        // Capacity admits even the full existing ordinary slew;
                        // prove callback supply without counting any expansion.
                        let existing_slew = if ordinary_growth { SLEW_FRAMES } else { 0 };
                        let required = block_frames + existing_slew;
                        crate::playout::missing_callback_frames(capacity.route_frames, frames) != 0
                            && supplied >= crate::playout::maximum_source_frames(frames)
                            && capacity.writable_frames >= required
                            && capacity.route_frames.saturating_add(required) <= room
                            && remaining <= FRAME_TIME
                            && self.last_original_end == Some(sequence)
                            && self.open_source.is_none() && self.pair_standby.is_none()
                            && self.parked_cue().is_none() && self.schedule.protection.is_none()
                            && self.schedule.deferred_pressure.is_none()
                            && standby.and_then(|sink| sink.wide_callback_due(now, capacity))
                                .is_some_and(|callback_due| callback_due < deadline)
                            && index.is_some_and(|i| {
                                let b = &self.blocks[i];
                                b.signal && b.received <= now && b.format.channels().is_some_and(|channels|
                                    crate::lc3::valid_original(channels, b.parts().primary()))
                            })
                    });
                let stage_original = preserve_expiring || restore_supply || wide_ready;
                if stage_original {
                    due = now;
                    // A capacity retry before the source deadline does not
                    // cancel the block's ordinary cadence correction.
                    waited = false;
                }
                ordinary_admission = due == deadline && !stage_original;
                let expansion = self
                    .effective_target_extra()
                    .saturating_sub(self.applied_extra)
                    .min(SLEW_FRAMES);
                let required = usize::from(slots) * FRAME_SAMPLES / CHANNELS + expansion;
                let admission = if self.parked_cue().is_some() {
                    // The full source already occupies one physical slot. Its
                    // nominal deadline and the next source's cadence still apply.
                    if now < deadline { Admission::WaitSource(deadline) } else { Admission::Ready }
                } else {
                    admit_output(now, due, Some(expires), required, capacity, room, crate::ACTIVE_RECEIVE_WAIT)
                };
                match admission {
                    Admission::WaitSource(wake) => {
                        if let Some(sink) = demand {
                            self.prepare_cue(sink, index, now, deadline, due, expires, capacity, room);
                        }
                        self.schedule.wake = Some(wake);
                        return;
                    }
                    Admission::RetryCapacity(wake) => {
                        // Only the first physical stall for this head may admit a late copy.
                        // A subsequent capacity poll keeps its ordinary wake independently.
                        if self.schedule.waiting_for_output {
                            // A real poll with an unqualified or different output revokes
                            // the old grant. A delay between polls does not issue a new one.
                            self.schedule.opus_retry = self.current_opus_retry(
                                self.schedule.opus_retry, sequence, deadline, Some(capacity),
                            );
                        } else if ordinary_admission && index.is_none() && slots == 1 {
                            self.schedule.opus_retry = self.open_opus_retry(
                                sequence, deadline, now, wake, expires, capacity,
                            );
                        }
                        self.schedule.wake = Some(wake);
                        self.schedule.waiting_for_output = true;
                        return;
                    }
                    Admission::Expired => {
                        self.expire_source(sequence, index, slots, now);
                        continue;
                    }
                    Admission::Ready => {}
                }
                if index.is_none()
                    && slots == 1
                    && !waited
                    && (self.wait_for_missing_source(sequence, now, deadline, capacity)
                        || standby.is_some_and(|sink| self.arm_standby(sink, sequence, now, deadline, capacity)))
                {
                    return;
                }
                // A capacity stall changes the next source's cadence only when the
                // current source is actually admitted. Its own deadline, provenance
                // and eligibility for recovery remain those of the source timeline.
                if !stage_original && (waited || now < deadline) {
                    cadence = now;
                }
                self.schedule.waiting_for_output = false;
            } else if deadline > now {
                return;
            }
            self.finish_startup_prefix();
            if let Some(sink) = standby {
                // Never change an untouched pair after a different native
                // predictor has been used to publish its successor.
                if !self.pair_awaits_second_fallback(sequence, index.is_none(), slots) {
                    self.settle_pair(sink, now, true);
                }
            }
            let cue = self.parked_cue().filter(|_| demand.is_some());
            #[cfg(feature = "receive-burst-diagnostics")]
            let ordinary = observe_source && !self.fade_in && !self.quiet.engaged()
                && self.schedule.restart_history.is_none() && self.pair_standby.is_none()
                && staged.is_none() && cue.is_none() && slots == 1;
            #[cfg(feature = "receive-burst-diagnostics")]
            let mut source = None;
            #[cfg(not(feature = "receive-burst-diagnostics"))]
            let source = None;
            let mut pair_checkpoint = false;
            let mut pure_plc = false;
            let mut pcm = [0; MAX_SAMPLES];
            let plain_original = index.is_some_and(|i| {
                let b = &self.blocks[i];
                b.slots == 1 && b.tag.is_none() && matches!(b.delivery, Delivery::Original)
            });
            let direct_ingress = index
                .filter(|&i| matches!(self.blocks[i].delivery, Delivery::Original))
                .and_then(|i| self.blocks[i].ingress);
            let ordinary_missing = index.is_none()
                && slots == 1
                && staged.is_none()
                && cue.is_none()
                && capacity.is_none_or(|output| output.playing_route == self.measured_hold.route);
            let repeat = self.take_opus_repeat(
                sequence,
                deadline,
                ordinary_missing,
                now,
                capacity.filter(|_| waited && ordinary_admission),
                pcm.first_chunk_mut::<FRAME_SAMPLES>().unwrap(),
            );
            let opus_repeat = repeat.is_some();
            let block = index.map(|i| self.blocks.swap_remove(i)).or(repeat);
            let mut frontier_original = None;
            let mut native_receipt = None;
            let mut can_wait_for_history = false;
            let mut repair_received = None;
            let (slots, base, concealed, tag, timely_original) = if let Some(block) = block {
                if !opus_repeat {
                    self.deadline_misses.confirm_through(sequence);
                }
                let original_at = match block.delivery {
                    _ if staged_repeat => None,
                    Delivery::Original => Some(block.received),
                    Delivery::RepeatThenOriginal(at) if staged.is_some() => Some(at),
                    Delivery::RepeatThenOriginal(at) if at <= deadline => {
                        self.decode_evidence.upgraded_signal_packets += 1;
                        self.observe_tail(sequence + u64::from(block.slots), block.slots, at);
                        Some(at)
                    }
                    _ => None,
                };
                if original_at.is_some() {
                    self.quality
                        .resolve(sequence, crate::quality::Outcome::Received);
                    self.deadline_misses.end();
                } else {
                    if opus_repeat {
                        self.quality.observe(sequence, 1, 1, crate::quality::Outcome::Error, now);
                    } else if unplayed_native.is_none() {
                        self.quality.resolve(sequence, crate::quality::Outcome::Error);
                    }
                    // A same-frame copy proves that this native source existed,
                    // including at the end of a song. Count its missed primary once.
                    self.deadline_misses.miss(
                        sequence,
                        block.slots,
                        Some(sequence + u64::from(block.slots)),
                    );
                }
                let decoded = &mut pcm[..FRAME_SAMPLES * usize::from(block.slots)];
                let primary = block.parts().primary();
                let prepared = matches!(block.delivery, Delivery::Original)
                    && self.cue_buffer.as_ref().is_some_and(|buffer|
                        buffer.prepared == Some((sequence, block.received, deadline)));
                let (originals, measured) = if cue.is_some() || prepared {
                    // Consume the checkpoint exactly once for its authenticated head.
                    let buffer = self.cue_buffer.as_mut().expect("parked source has PCM");
                    let shadow = self.standby_decoder.as_mut().expect("parked source has a checkpoint");
                    std::mem::swap(&mut self.decoder, shadow);
                    decoded.copy_from_slice(&buffer.pcm);
                    buffer.parked = None;
                    buffer.prepared = None;
                    (1, buffer.timing)
                } else {
                    let observed = (original_at.is_some() && sample_stage(sequence))
                        .then(Instant::now);
                    let originals = if opus_repeat {
                        1
                    } else {
                        self.decoder.decode_original(block.format, primary, decoded)
                    };
                    #[cfg(feature = "receive-burst-diagnostics")]
                    if ordinary && originals == 1 {
                        source = match block.delivery {
                            Delivery::Original => Some(DecodedSource { sequence, arrival: 1, decision: 1 }),
                            Delivery::Repeat => Some(DecodedSource { sequence, arrival: 2, decision: 2 }),
                            Delivery::RepeatThenOriginal(_) => None,
                        };
                    }
                    (originals, observed.map(|at| (at, at.elapsed())))
                };
                let original_slots = originals.count_ones();
                // The loopback custody fixture records the exact original even
                // on the first fade-in after a binding reset.
                #[cfg(all(test, feature = "receive-burst-diagnostics"))]
                if slots == 1 && originals == 1 && original_at.is_some()
                    && matches!(block.delivery, Delivery::Original)
                    && crate::tests::primary_return_blackout::custody_observing()
                {
                    source = Some(DecodedSource { sequence, arrival: 1, decision: 1 });
                }
                let lost_slots = u32::from(block.slots) - original_slots;
                let valid = lost_slots == 0;
                if original_at.is_some() {
                    self.opus_repeat_ready = block.format == PrimaryFormat::Opus
                        && block.slots == 1
                        && block.next_slots == 1
                        && block.signal
                        && valid;
                }
                self.quiet.anticipate(sequence, &block, now, valid && original_at.is_some());
                native_receipt = original_at.filter(|_| valid);
                if let Some(received) = native_receipt {
                    self.decode_evidence.received_encoding = ReceivedEncodingUpdate::Decoded(
                        block.format.received_encoding(primary, block.slots),
                        received,
                    );
                }
                if valid && staged.is_none() && cue.is_none() {
                    let physical_original = match block.delivery {
                        Delivery::Original => Some(block.received),
                        Delivery::RepeatThenOriginal(at) => Some(at),
                        Delivery::Repeat => None,
                    };
                    if let Some(received) = physical_original {
                        self.observe_original_timing(received, deadline, now);
                    }
                }
                // The next carrier may fund a copy even when this original was plain.
                // A same-width LC3 pair needs one additional byte for the history mask.
                frontier_original = original_at.filter(|_| {
                    block.signal && block.format.is_lc3() && valid
                        && block.slots == 1 && block.next_slots == 1
                });
                can_wait_for_history = frontier_original.is_some() && 2 * primary.len() < MAX_PACKET;
                let frames_per_slot = (FRAME_SAMPLES / CHANNELS) as u64;
                let source_frames = u64::from(original_slots) * frames_per_slot;
                self.decode_evidence.plc_frames += u64::from(lost_slots) * frames_per_slot;
                if original_at.is_some() {
                    self.decode_evidence.original_frames += source_frames;
                    self.good += original_slots;
                    self.missing += lost_slots;
                    self.hold_observed_loss |= lost_slots != 0;
                } else {
                    self.decode_evidence.fec_frames += source_frames;
                    self.decode_evidence.repeat_frames += source_frames;
                    if !opus_repeat && valid && repair_near_deadline(block.received, deadline) {
                        repair_received = Some(block.received);
                    }
                    if block.received > deadline {
                        self.decode_evidence.repair_after_deadline_frames += source_frames;
                    }
                    if unplayed_native.is_none() {
                        if !opus_repeat {
                            self.hold_observed_loss = true;
                        }
                        if matches!(block.delivery, Delivery::RepeatThenOriginal(_)) {
                            // Intake already matched the late native to these decoded bytes.
                            self.good += original_slots;
                            self.missing += lost_slots;
                        } else if let Some(key) = self.repeat_rates.iter().position(Option::is_none) {
                            let mut payload = [0; MAX_PACKET];
                            payload[..primary.len()].copy_from_slice(primary);
                            self.repeat_rates[key] = Some(RepeatRateObservation {
                                format: block.format,
                                slots: block.slots,
                                next_slots: block.next_slots,
                                tag: block.tag,
                                valid_slots: original_slots,
                                primary: payload,
                                len: primary.len(),
                                live: true,
                            });
                            self.provisional.push_back(MissingSlot {
                                repeat_rate: Some(key as u8),
                                confirmed_by_repeat: true, near_deadline_repair: None,
                                sequence, packet: sequence, expires: now + LATE_GRACE,
                                missed_original: None,
                            });
                        } else {
                            // The group's late native cannot be identified. At maturity
                            // suppress its rate sample while preserving quality feedback.
                            self.untracked_rate.record(now);
                        }
                    }
                }
                if !valid || (original_at.is_none() && unplayed_native.is_none()) {
                    self.finalized_packets += 1;
                }
                if originals != 0 {
                    if let (Some((observed_at, elapsed)), Some(received_at)) = (measured, original_at) {
                        self.decode_evidence.primary_timing = Some(DecodeTiming {
                            elapsed,
                            // This clock can be later than the scheduler's poll for a batch.
                            observed_at,
                            received_at,
                            deadline,
                            hold: self.hold(),
                            buffered_packets: self.blocks.len() + 1,
                        });
                    }
                    let end_slot = u8::BITS - originals.leading_zeros();
                    self.last_original_end = Some(sequence + u64::from(end_slot));
                }
                #[cfg(feature = "audio-latency")]
                let tag = block.tag.filter(|tag| {
                    identifiable_decoded_frame(tag.frame, originals, block.format, self.fade_in)
                });
                #[cfg(not(feature = "audio-latency"))]
                let tag = block.tag.filter(|_| valid && !self.fade_in);
                if self.fade_in {
                    ramp(decoded, true);
                    self.fade_in = false;
                }
                self.expected_slots = block.next_slots;
                self.concealed = 0;
                #[cfg(feature = "receive-burst-diagnostics")]
                self.burst.decision(
                    now,
                    deadline,
                    sequence,
                    (block.slots, block.next_slots),
                    if original_at.is_none() {
                        if valid {
                            BurstKind::Fec
                        } else if original_slots == 0 {
                            BurstKind::Conceal
                        } else {
                            BurstKind::PartialFec
                        }
                    } else if valid {
                        BurstKind::Original
                    } else {
                        BurstKind::Invalid
                    },
                    block.signal,
                    || None,
                );
                let target = original_at.unwrap_or(block.received) + self.hold();
                let base = if opus_repeat || waited || (staged.is_some() && preserve_cadence) {
                    cadence
                } else if target > cadence {
                    cadence + DEADLINE_CORRECTION.min(target - cadence)
                } else {
                    cadence - DEADLINE_CORRECTION.min(cadence - target)
                };
                (
                    block.slots,
                    base,
                    !valid,
                    tag,
                    // A delayed worker may still decode a genuine late primary.
                    // Preserve its audio, but do not call its delivery clean.
                    valid && original_at.is_some_and(|received| received <= deadline),
                )
            } else {
                if standby.is_some() && staged.is_none() && slots == 1 {
                    pair_checkpoint = self.prepare_pair_checkpoint(sequence, capacity);
                }
                let future = next_block.filter(|_| !forced_fallback).map(|i| &self.blocks[i]);
                self.deadline_misses
                    .miss(sequence, slots, self.highest_received);
                let decoded = &mut pcm[..FRAME_SAMPLES * usize::from(slots)];
                let fec = future.filter(|block| {
                    block.sequence == sequence + u64::from(slots) && block.slots == slots
                });
                // Choose among carriers already queued when this source slot is rendered.
                let history = self
                    .blocks
                    .iter()
                    .filter(|carrier| {
                        !forced_fallback && staged_carrier.is_none_or(|expected| carrier.sequence == expected)
                            && (self.schedule.restart_history.is_none() || carrier.expires >= now)
                    })
                    .filter_map(|carrier| {
                        carrier.previous_at(sequence, slots).map(|(format, bytes)| {
                            // A repeat may precede the original that adds
                            // this history. Only that original carried it.
                            let received = match carrier.delivery {
                                Delivery::RepeatThenOriginal(at) => at,
                                _ => carrier.received,
                            };
                            (carrier.sequence, format, bytes, received)
                        })
                    })
                    .min_by_key(|(sequence, ..)| *sequence);
                let history_audio = history.map(|(_, format, bytes, _)| {
                    self.decoder.decode_source(format, bytes, decoded)
                });
                let partial_restart = self.schedule.restart_history.is_some()
                    && history_audio.is_some_and(|(_, partial)| partial);
                let repaired = history_audio.map(|(originals, _)| {
                    // Recovery metrics count frames with all original channels.
                    originals.count_ones() as usize * (FRAME_SAMPLES / CHANNELS)
                });
                if self.schedule.restart_history.is_some()
                    && repaired.unwrap_or(0) == 0
                    && !partial_restart
                {
                    // Preserve decoder time after the first published history.
                    // A corrupt unit has already advanced LC3 through its erasure.
                    if self.fade_in {
                        self.invalidate_cue();
                        self.decoder.reset();
                    } else if repaired.is_none() {
                        self.decoder.decode_plc(decoded);
                    }
                    // This cursor advances within a suffix of at most MAX_HISTORY
                    // units. Skipped units need no output work or extra cadence.
                    remaining += 1;
                    self.next = Some(sequence + u64::from(slots));
                    self.record_gap(sequence, sequence + u64::from(slots), slots);
                    continue;
                }
                let repaired = repaired.or_else(|| {
                    fec.and_then(|frame| {
                        self.decoder.decode_fec_frames(
                            frame.format,
                            frame.parts().primary(),
                            decoded,
                        )
                    })
                });
                let repaired = repaired.unwrap_or_else(|| {
                    pure_plc = true;
                    self.decoder.decode_plc(decoded);
                    0
                });
                let decoded_frames = decoded.len() / CHANNELS;
                #[cfg(feature = "receive-burst-diagnostics")]
                self.burst.decision(
                    now,
                    deadline,
                    sequence,
                    (slots, self.expected_slots),
                    if repaired == decoded_frames {
                        BurstKind::Fec
                    } else if repaired == 0 {
                        BurstKind::Conceal
                    } else {
                        BurstKind::PartialFec
                    },
                    false,
                    || match fec {
                        _ if history.is_some() && repaired == decoded_frames => None,
                        _ if history.is_some() => Some(ConcealCause::AttemptedWithoutRepair),
                        None => Some(ConcealCause::NoMatchingSuccessor),
                        Some(frame) if frame.format == PrimaryFormat::Opus => {
                            match Decoder::packet_lbrr(frame.parts().primary()) {
                                0 => Some(ConcealCause::NoLbrr),
                                1 => Some(ConcealCause::AttemptedWithoutRepair),
                                _ => None,
                            }
                        }
                        Some(_) => None,
                    },
                );
                self.decode_evidence.fec_frames += repaired as u64;
                if let Some((_, _, _, received)) = history {
                    self.decode_evidence.history_frames += repaired as u64;
                    if received > deadline {
                        self.decode_evidence.repair_after_deadline_frames += repaired as u64;
                    }
                }
                self.decode_evidence.plc_frames += (decoded_frames - repaired) as u64;
                // A late original can still settle this source and earn its own
                // reserve. Credit the history only if the source finalizes missing.
                repair_received = history
                    .map(|(_, _, _, received)| received)
                    .filter(|&received| {
                        self.schedule.restart_history.is_none()
                            && repaired == decoded_frames
                            && repair_near_deadline(received, deadline)
                    });
                if repaired == decoded_frames || partial_restart {
                    if self.schedule.restart_history.is_some() && self.fade_in {
                        ramp(decoded, true);
                        self.fade_in = false;
                    }
                    self.concealed = 0;
                } else {
                    self.concealed = self.concealed.saturating_add(slots);
                    if self.concealed >= MAX_CONCEAL {
                        ramp(decoded, false);
                    }
                }
                #[cfg(feature = "receive-burst-diagnostics")]
                if ordinary && !forced_fallback && pure_plc && history.is_none()
                    && fec.is_none_or(|carrier| carrier.format.is_lc3())
                    && self.concealed < MAX_CONCEAL
                    && self.highest_received.is_some_and(|highest| highest > sequence)
                {
                    source = Some(DecodedSource { sequence, arrival: 4, decision: 3 });
                }
                (slots, cadence, true, None, false)
            };
            let pcm = &pcm[..FRAME_SAMPLES * usize::from(slots)];
            let mut base = base;
            // A rescued late original is useful evidence for the receiver's
            // reserve. Keep that source and its consecutive neighbors eligible
            // until an ordinary, whole native publication can pay the slew.
            let pressure = if staged.is_none() && cue.is_none() && native_receipt.is_some() {
                self.payable_pressure(standby, capacity, sequence, now, pcm.len() / CHANNELS)
            } else {
                None
            };
            let previous_base = base;
            let prior_applied = self.applied_extra;
            let ordinary_target = self.effective_target_extra();
            let target_extra = pressure.map_or(ordinary_target, |(_, target)| self.protected_target(target));
            // The physical interval for a settled slot is already one native block.
            // Apply new hold and recovery decisions to subsequent publications.
            let step = if staged.is_some() || cue.is_some() { 0 } else { target_extra.abs_diff(self.applied_extra).min(SLEW_FRAMES) };
            let input_frames = pcm.len() / CHANNELS;
            let baseline = self.protected_targets(self.target_extra, 0);
            let explicit_growth = ordinary_target > baseline && target_extra > self.applied_extra;
            let earned_target = self.protected_targets(self.target_extra, self.measured_hold.target);
            let (expansion, release) = if target_extra > self.applied_extra {
                // Retiming the decoder consumes the reserve over the longer
                // interval. When an earlier release is still buffered, leave
                // this source block intact to the extent that reserve covers it.
                self.applied_extra += step;
                base += frame_duration(step);
                // Additional provisional growth must not consume recovery credit
                // from a route that can retire before this write completes.
                let reusable = if pressure.is_some() {
                    step.min(ordinary_target.saturating_sub(prior_applied))
                } else {
                    step
                };
                let reusable = if explicit_growth {
                    reusable.min(baseline.saturating_sub(prior_applied))
                } else {
                    reusable
                };
                (step - reuse(&owner, input_frames, reusable), 0)
            } else {
                self.applied_extra -= step;
                base -= frame_duration(step);
                (0, step)
            };
            let measured_release = self.measured_pcm.release(release);
            let recovery = measured_release.physical(release);
            // Only retire a complete unmarked native zero block after another
            // such block. Protect normal depth and the next original's attack.
            let silent = plain_original
                && self.schedule.buffered_source
                && !concealed
                && tag.is_none()
                && expansion == 0
                && release == 0
                && pcm.iter().all(|&v| v == 0);
            let retire = staged.is_none() && cue.is_none() && silent
                && self.schedule.prior_silent
                && self.blocks.len() >= 2
                && self.ready_span(sequence + u64::from(slots)).is_some()
                && capacity.is_some_and(|c| c.route_frames >= crate::PLAYOUT_TARGET_FRAMES)
                && self.schedule.last_silence_cut.is_none_or(|at| {
                    now.saturating_duration_since(at) >= Duration::from_millis(100)
                });
            self.schedule.prior_silent = silent;
            let state = OutputState {
                buffered: self.schedule.buffered_source,
                interrupts_clean_playback: !timely_original,
                measured_recovery: measured_release.tagged,
                timing_recovery: measured_release.timing,
            };
            let paired_slot = if pair_checkpoint && pure_plc && expansion == 0 && release == 0 {
                standby.zip(capacity.and_then(|c| c.playing_route))
                    .and_then(|(sink, route)| sink.standby_arm_pair(route, pcm))
            } else {
                None
            };
            let published_route = if let Some(slot) = paired_slot {
                self.begin_pair(sequence, slot, now);
                self.decode_evidence.plc_frames -= (FRAME_SAMPLES / CHANNELS) as u64;
                Some(slot.route)
            } else if let Some((sink, slot)) = staged {
                sink.standby_finish(slot, tag, state)
            } else if let (Some(sink), Some(cue)) = (demand, cue) {
                let release = self.applied_extra.saturating_sub(ordinary_target).min(SLEW_FRAMES);
                let measured = self.measured_pcm.release(release);
                let state = OutputState {
                    measured_recovery: measured.tagged, timing_recovery: measured.timing, ..state
                };
                if sink.promote(cue.route, cue.start, state, measured.physical(release)) {
                    self.measured_pcm.settle(measured);
                    self.applied_extra -= release;
                    base -= frame_duration(release);
                    if let Some(received) = native_receipt {
                        self.observe_original_timing(received, deadline, now);
                    }
                    Some(cue.route)
                } else {
                    sink.cancel(cue.route, cue.start);
                    None
                }
            } else if retire {
                self.schedule.last_silence_cut = Some(now);
                self.decode_evidence.retired_silent_frames += input_frames as u64;
                None
            } else if expansion == 0 {
                let source = if step == 0 { source } else { None };
                output(owner, pcm, concealed, recovery, tag, state, source)
            } else {
                let output_frames = input_frames + expansion;
                let mut adjusted = [0; MAX_SAMPLES + SLEW_FRAMES * CHANNELS];
                let adjusted = &mut adjusted[..output_frames * CHANNELS];
                resample(pcm, adjusted);
                #[cfg(feature = "audio-latency")]
                let tag = tag.and_then(|tag| expanded_timing_tag(tag, input_frames, output_frames));
                #[cfg(not(feature = "audio-latency"))]
                let tag = None;
                output(owner, adjusted, concealed, 0, tag, state, None)
            };
            if explicit_growth && pressure.is_none() && published_route.is_none() && expansion != 0 {
                let unfunded = step.saturating_sub(baseline.saturating_sub(prior_applied));
                self.applied_extra -= unfunded;
                base -= frame_duration(unfunded);
            }
            if published_route.is_some() {
                self.measured_pcm.settle(measured_release);
            } else if measured_release.measured() != 0 {
                self.applied_extra += measured_release.measured();
                base += frame_duration(measured_release.measured());
            }
            if paired_slot.is_none() && pure_plc && slots == 1 && expansion == 0 && release == 0
                && self.finish_pair_write(sequence, published_route)
            {
                self.decode_evidence.plc_frames -= (FRAME_SAMPLES / CHANNELS) as u64;
            }
            if let Some((held, target)) = pressure {
                let current = standby.is_some_and(|sink| sink.standby_route_current(held.slot));
                if current && published_route == Some(held.slot.route) {
                    self.schedule.deferred_pressure = None;
                    if self.protected_target(target) > ordinary_target {
                        self.schedule.paid_pressure = Some(PaidPressure {
                            origin: held, prior_target: ordinary_target, raw_target: target, frames: 0,
                        });
                    }
                    self.target_extra = target;
                    self.late_hold_until = self.late_hold_until.max(Some(held.received + LATE_HOLD_WINDOW));
                    self.retain_hold_after_adversity(now);
                } else {
                    if !current { self.schedule.deferred_pressure = None; }
                    if published_route.is_none() {
                        self.applied_extra = prior_applied;
                        base = previous_base;
                    } else if standby.is_some_and(|sink| sink.standby_route_replaced(held.slot)) {
                        // The write reached the old FIFO, which the replacement
                        // discarded. Only remove growth funded by this receipt.
                        let retired_growth = self.applied_extra
                            .saturating_sub(prior_applied.max(ordinary_target));
                        if retired_growth != 0 {
                            self.applied_extra -= retired_growth;
                            base = previous_base + frame_duration(self.applied_extra - prior_applied);
                        }
                    }
                }
            }
            if let (Some((sink, slot)), Some(received)) = (staged, native_receipt) {
                if published_route == Some(slot.route) && sink.standby_route_current(slot) {
                    self.observe_original_timing(received, deadline, now);
                    let free_replacement = preserve_cadence && self.protection_preference == 0;
                    if !free_replacement && received > deadline && self.schedule.deferred_pressure.is_none_or(|prior| {
                        !sink.standby_route_current(prior.slot)
                            || now.saturating_duration_since(prior.received) > LATE_HOLD_WINDOW
                    }) {
                        self.schedule.deferred_pressure = Some(DeferredPressure { sequence, received, slot });
                    }
                }
            }
            if let Some(paid) = &mut self.schedule.paid_pressure {
                if self.target_extra != paid.raw_target
                    || now.saturating_duration_since(paid.origin.received) > LATE_HOLD_WINDOW
                    || !standby.is_some_and(|sink| sink.standby_route_current(paid.origin.slot))
                {
                    self.schedule.paid_pressure = None;
                } else {
                    let available = self.applied_extra.saturating_sub(paid.prior_target);
                    let added = if staged.is_none() && native_receipt.is_some()
                        && published_route == Some(paid.origin.slot.route)
                    {
                        expansion.saturating_sub(paid.prior_target.saturating_sub(prior_applied))
                    } else {
                        0
                    };
                    let repaid = prior_applied.saturating_sub(self.applied_extra);
                    paid.frames = paid.frames.saturating_sub(repaid).saturating_add(added)
                        .min(available).min(LATE_HOLD_STEP);
                }
            }
            if let Some(route) = published_route {
                self.set_measured_hold_route(route);
                if explicit_growth {
                    let learned = self.applied_extra.saturating_sub(prior_applied.max(baseline));
                    self.measured_pcm.grow(expansion.min(learned));
                    if expansion != 0 && self.floor_frames() > earned_target
                        && self.applied_extra > earned_target
                    {
                        self.floor_participated = true;
                    }
                }
                if self.floor_frames() == 0 && self.applied_extra <= earned_target {
                    self.floor_participated = false;
                }
                if let Some(received) = native_receipt.filter(|_| timely_original) {
                    if let Some(ingress) = direct_ingress.filter(|_| staged.is_none() && cue.is_none()) {
                        self.decode_evidence.playback_original = Some((route, ingress));
                    }
                    // A retained run can resume ordinary admission while its
                    // buffered-source flag stays set. Use this source's decision,
                    // including any early admission, as well as its real receipt.
                    let release_slack = (ordinary_admission
                        && staged.is_none()
                        && cue.is_none()
                        && self.schedule.protection.is_none()
                        && !waited
                        && cadence == deadline
                        && now >= deadline
                        && self.applied_extra == applied_at_due)
                        .then(|| (applied_at_due, deadline - received));
                    self.hold_recovery.original(received, slots, release_slack);
                    #[cfg(test)]
                    if slots == 1 && !concealed {
                        let reserved_fifo_start = cue.map(|cue| cue.start)
                            .or_else(|| staged.map(|(_, slot)| slot.cursor));
                        self.decode_evidence.native_commits.push((sequence, received, deadline, now, route, reserved_fifo_start));
                    }
                    self.measured_hold.timely(sequence, received);
                }
            }
            let repair = published_route
                .zip(repair_received)
                .map(|(route, received)| PublishedRepair { route, received });
            if let Some((received, signal)) = unplayed_native {
                if published_route.is_some() {
                    // The live renderer committed different samples. The native
                    // packet is late to presentation but reached the receiver.
                    self.credit_late_native(sequence, slots, usize::from(slots), received);
                    self.decode_evidence.standby_late_packets += 1;
                } else {
                    // A retired speaker cannot establish a missed presentation.
                    self.quality.resolve(sequence, crate::quality::Outcome::Received);
                    self.good += u32::from(slots);
                    self.observe_tail(sequence + u64::from(slots), slots, received);
                    self.decode_evidence.standby_received_packets += 1;
                    self.decode_evidence.standby_received_signal_packets += u64::from(signal);
                }
            } else if index.is_none()
                && !opus_repeat
                && (staged.is_none() || published_route.is_some())
            {
                for slot in sequence..sequence + u64::from(slots) {
                    self.provisional.push_back(MissingSlot {
                        repeat_rate: None,
                        confirmed_by_repeat: missed_repeat,
                        near_deadline_repair: repair,
                        sequence: slot,
                        packet: sequence,
                        expires: now + LATE_GRACE,
                        missed_original: published_route.filter(|_| pure_plc && !forced_fallback && slots == 1)
                            .map(|route| MissedOriginal { route, deadline, applied: applied_at_due }),
                    });
                }
            } else {
                self.hold_recovery.near_deadline_repair =
                    self.hold_recovery.near_deadline_repair.max(repair);
            }
            self.schedule.original_frontier = published_route.zip(frontier_original)
                .map(|(route, received)| OriginalFrontier {
                    next: sequence + u64::from(slots), route, received,
                    grew_output: expansion != 0 && timely_original,
                    supply_callback: capacity.and_then(|c| c.stable_callback),
                });
            self.schedule.can_wait_for_history = can_wait_for_history;
            if self
                .schedule
                .restart_history
                .is_some_and(|history| sequence + u64::from(slots) >= history.primary)
            {
                self.schedule.restart_history = None;
            }
            self.schedule.protection = None;
            self.next = Some(sequence + u64::from(slots));
            // A duration change or late frame can leave an obsolete queued start.
            self.blocks
                .retain(|block| block.sequence >= sequence + u64::from(slots));
            if self.concealed >= MAX_CONCEAL {
                self.reset_measured_hold();
                let after = sequence + u64::from(slots);
                let due = now + self.hold();
                let due = self.adjacent_native_conceal_due(
                    now,
                    base + FRAME_TIME * u32::from(self.expected_slots),
                    due,
                    after,
                    slots,
                    retire,
                    published_route,
                    capacity,
                );
                let first = self.blocks.iter().min_by_key(|block| block.sequence);
                self.next = first.map(|primary| {
                    let start =
                        restart_source(after, primary.sequence, self.expected_slots, |source| {
                            self.blocks.iter().any(|block| {
                                block.expires >= due
                                    && block
                                        .previous_at(source, 1)
                                        .is_some_and(|(format, unit)| format.slots(unit) == Some(1))
                            })
                        });
                    self.schedule.restart_history =
                        (start < primary.sequence).then_some(RestartHistory {
                            primary: primary.sequence,
                            expires: primary.expires,
                        });
                    start
                });
                if let Some(start) = self.next {
                    self.deadline_misses.end();
                    self.record_gap(after, start, self.expected_slots);
                } else {
                    self.stalled_after = Some(IdleBoundary {
                        next: after,
                        drained_concealment: true,
                    });
                }
                self.deadline = self.next.map(|_| due);
                self.concealed = 0;
                self.fade_in = true;
                self.schedule.deferred_pressure = None;
                self.schedule.paid_pressure = None;
                self.invalidate_cue();
                self.retire_repeat_rate_scope();
                self.decoder.reset();
                return;
            }
            self.deadline = Some(if retire {
                now
            } else {
                base + FRAME_TIME * u32::from(self.expected_slots)
            });
        }
    }

    pub(crate) fn feedback_due(&self, now: Instant) -> bool {
        now >= self.feedback_at
    }

    pub(crate) fn quality_sample(&mut self, now: Instant) -> Option<u16> {
        self.quality.sample(now)
    }

    pub(crate) fn quality_pending(&self) -> bool {
        self.quality.pending()
    }

    pub(crate) fn quality_observed_at(&self) -> Option<Instant> {
        self.quality.published_observation()
    }

    #[cfg(test)]
    pub(crate) fn feedback(&mut self, now: Instant) -> Option<u16> {
        self.feedback_for_route(now, 0)
    }

    pub(crate) fn feedback_for_route(&mut self, now: Instant, route: u64) -> Option<u16> {
        self.feedback_for_route_inner::<true>(now, route)
    }

    fn feedback_for_route_inner<const REQUIRE_SLACK: bool>(
        &mut self,
        now: Instant,
        route: u64,
    ) -> Option<u16> {
        if !self.feedback_due(now) {
            return None;
        }
        self.feedback_at = now + FEEDBACK_INTERVAL;
        self.set_measured_hold_route(route);
        self.finalize_missing(now);
        let recent_repair = self
            .hold_recovery
            .near_deadline_repair
            .is_some_and(|repair| {
                repair.route == route
                    && now
                        .checked_duration_since(repair.received)
                        .is_some_and(|age| age <= FEEDBACK_INTERVAL + LATE_GRACE)
            });
        if recent_repair {
            // One small margin covers recurring repairs. Start slewing on a
            // subsequent decode, after the repaired source has been published.
            self.target_extra = self.target_extra.max(LATE_HOLD_STEP);
        }
        if self.hold_observed_loss || recent_repair {
            self.retain_hold_after_adversity(now);
        } else if now >= self.decay_at
            && self.provisional.iter().all(|slot| slot.repeat_rate.is_some())
            && self.unconfirmed_tail.is_empty()
            && self.hold_recovery.healthy(now)
        {
            let floor = if self.late_hold_until.is_some_and(|until| now < until) {
                self.target_extra.min(LATE_HOLD_STEP)
            } else {
                0
            };
            let ordinary = self.target_extra.saturating_sub(FRAMES_PER_MS).max(floor);
            let measured = self.measured_hold.target_after_decay(now);
            let target = self.protected_targets(ordinary, measured).max(self.floor_frames());
            // Compare the combined target to the reserve actually applied to
            // these sources. Internal decreases masked by the floor do not
            // spend source slack or accelerate the next deadline.
            let advance = if target < self.effective_target_extra() {
                self.applied_extra.saturating_sub(target)
            } else {
                0
            };
            if !REQUIRE_SLACK
                || self.hold_recovery.can_reduce(self.applied_extra, frame_duration(advance))
            {
                if target != self.effective_target_extra() {
                    self.schedule.opus_retry = None;
                }
                self.target_extra = ordinary;
                self.measured_hold.target = measured;
                self.decay_at = now + FEEDBACK_INTERVAL;
            }
        }
        self.hold_recovery.clear();
        let total = u64::from(self.good) + u64::from(self.missing);
        let complete = !std::mem::take(&mut self.rate_sample_incomplete);
        let loss = (complete && total >= 10).then(|| (u64::from(self.missing) * 1000 / total).min(1000) as u16);
        self.good = 0;
        self.missing = 0;
        self.hold_observed_loss = false;
        loss
    }
}

fn repair_near_deadline(received: Instant, deadline: Instant) -> bool {
    received + frame_duration(LATE_HOLD_STEP) >= deadline
        && received <= deadline + crate::ACTIVE_RECEIVE_WAIT
}

fn source_frames_during(duration: Duration) -> usize {
    let frames = (duration.as_nanos() * u128::from(SAMPLE_RATE)).div_ceil(1_000_000_000) as usize;
    crate::playout::maximum_source_frames(frames)
}

fn frame_duration(frames: usize) -> Duration {
    Duration::from_nanos(frames as u64 * 1_000_000_000 / u64::from(SAMPLE_RATE))
}

fn resample(input: &[i16], output: &mut [i16]) {
    let input = input.as_chunks::<CHANNELS>().0;
    let output = output.as_chunks_mut::<CHANNELS>().0;
    let denominator = output.len() - 1;
    for (index, frame) in output.iter_mut().enumerate() {
        let position = index * (input.len() - 1);
        let left = position / denominator;
        let right = (left + 1).min(input.len() - 1);
        let weight = (position % denominator) as i32;
        for (channel, sample) in frame.iter_mut().enumerate() {
            let first = i32::from(input[left][channel]);
            let delta = i32::from(input[right][channel]) - first;
            *sample = (first + delta * weight / denominator as i32) as i16;
        }
    }
}

#[cfg(feature = "audio-latency")]
fn identifiable_decoded_frame(
    frame: usize,
    originals: u8,
    format: PrimaryFormat,
    fade_in: bool,
) -> bool {
    let original =
        |position: usize| originals & (1 << (position / (FRAME_SAMPLES / CHANNELS))) != 0;
    // On restart an early LC3 tag may refer to source from the retired
    // timeline. Require both the capture and presentation slots to be original
    // and the presentation frame to lie beyond the decoder's gain ramp.
    original(frame)
        && (!fade_in
            || (format.is_lc3()
                && frame >= RAMP_FRAMES
                && frame
                    .checked_sub(crate::lc3::DELAY_FRAMES)
                    .is_some_and(original)))
}

#[cfg(feature = "audio-latency")]
fn expanded_timing_tag(
    mut tag: AudioTag,
    input_frames: usize,
    output_frames: usize,
) -> Option<AudioTag> {
    // Invert the resampler's endpoint-aligned source position and round to an
    // output frame. The sub-frame displacement adds to the source uncertainty.
    let input_span = input_frames - 1;
    let position = tag.frame * (output_frames - 1);
    tag.frame = (position + input_span / 2) / input_span;
    let displacement = (tag.frame * input_span).abs_diff(position) as u64;
    let interpolation_ns =
        (displacement * 1_000_000_000).div_ceil(input_span as u64 * u64::from(SAMPLE_RATE));
    tag.timing.uncertainty_ns = tag.timing.uncertainty_ns.checked_add(interpolation_ns)?;
    Some(tag)
}

fn unwrap_sequence(sequence: u64, reference: Option<u64>) -> u64 {
    let Some(reference) = reference else {
        return sequence;
    };
    let candidate = (reference & !(SEQUENCE_MODULUS - 1)) | sequence;
    if candidate + SEQUENCE_MODULUS / 2 < reference {
        candidate + SEQUENCE_MODULUS
    } else if candidate > reference + SEQUENCE_MODULUS / 2 && candidate >= SEQUENCE_MODULUS {
        candidate - SEQUENCE_MODULUS
    } else {
        candidate
    }
}

fn ramp(interleaved: &mut [i16], rising: bool) {
    let samples = (RAMP_FRAMES * CHANNELS).min(interleaved.len());
    let frames = samples / CHANNELS;
    let start = if rising {
        0
    } else {
        interleaved.len() - samples
    };
    for (index, frame) in interleaved[start..start + samples]
        .as_chunks_mut::<CHANNELS>()
        .0
        .iter_mut()
        .enumerate()
    {
        let gain = if rising { index } else { frames - index - 1 };
        for sample in frame {
            *sample = (i32::from(*sample) * gain as i32 / frames as i32) as i16;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wave(start: usize, slots: u8) -> Vec<i16> {
        (0..FRAME_SAMPLES * usize::from(slots))
            .map(|index| {
                let phase = std::f32::consts::TAU * (start + index / 2) as f32 / SAMPLE_RATE as f32;
                let frequency = if index % CHANNELS == 0 { 437.0 } else { 997.0 };
                (7000.0 * (phase * frequency).sin()) as i16
            })
            .collect()
    }

    fn packet(encoder: &mut Encoder, sequence: u64, slots: u8, next_slots: u8) -> Vec<u8> {
        let mut payload = [0; MAX_PACKET];
        let len = encoder
            .encode(
                &wave(sequence as usize * FRAME_SAMPLES / CHANNELS, slots),
                Rate::default(),
                &mut payload,
            )
            .unwrap();
        [
            header(sequence, true, next_slots).as_slice(),
            &payload[..len],
        ]
        .concat()
    }

    fn frequency_energy(pcm: &[i16], channel: usize, hz: f32) -> f32 {
        let mut sine = 0.0;
        let mut cosine = 0.0;
        for (index, frame) in pcm.as_chunks::<CHANNELS>().0.iter().enumerate() {
            let phase = std::f32::consts::TAU * index as f32 * hz / SAMPLE_RATE as f32;
            sine += f32::from(frame[channel]) * phase.sin();
            cosine += f32::from(frame[channel]) * phase.cos();
        }
        sine.hypot(cosine)
    }

    #[test]
    fn keeps_stereo_separation_at_the_low_rate() {
        let mut encoder = Encoder::new().unwrap();
        let mut decoder = Decoder::new().unwrap();
        let mut sample = Vec::new();
        let rate = Rate {
            bitrate: MIN_RATE,
            loss_percent: 4,
        };
        for index in 0..12 {
            let mut encoded = [0; MAX_PACKET];
            let len = encoder
                .encode(&wave(index * MAX_SAMPLES / CHANNELS, 2), rate, &mut encoded)
                .unwrap();
            assert!(len <= 73, "unexpected wire payload {len}");
            // SAFETY: Opus returned an encoded packet with a valid first byte.
            assert_eq!(
                unsafe { opus::opus_packet_get_nb_channels(encoded.as_ptr()) },
                2
            );
            let mut decoded = [0; MAX_SAMPLES];
            assert!(decoder.decode(Some(&encoded[..len]), &mut decoded, false));
            if index >= 2 {
                sample.extend_from_slice(&decoded);
            }
        }
        for (channel, expected, other) in [(0, 437.0, 997.0), (1, 997.0, 437.0)] {
            let wanted = frequency_energy(&sample, channel, expected);
            assert!(wanted > frequency_energy(&sample, channel, other) * 3.0);
        }
    }

    #[test]
    fn changes_duration_and_conceals_a_blackout_without_the_next_packet() {
        let mut encoder = Encoder::new().unwrap();
        let now = Instant::now();
        let mut playback = Playback::new(PrimaryDecoder::new().unwrap(), now);
        let mut events = Vec::new();
        let at = |ms| now + Duration::from_millis(ms);
        let mut check = |playback: &mut Playback, ms| {
            playback.drain(at(ms), |pcm, loss| events.push((pcm.len(), loss)));
        };
        assert_eq!(
            playback.ingest(&packet(&mut encoder, 0, 1, 2), now),
            Arrival::Accepted { signal: true }
        );
        check(&mut playback, 8);
        assert_eq!(
            playback.ingest(&packet(&mut encoder, 1, 2, 1), at(20)),
            Arrival::Accepted { signal: true }
        );
        check(&mut playback, 28);
        assert_eq!(
            playback.ingest(&packet(&mut encoder, 3, 1, 1), at(30)),
            Arrival::Accepted { signal: true }
        );
        check(&mut playback, 38);
        for delay in [48, 58, 68, 78, 88, 98] {
            check(&mut playback, delay);
        }
        assert_eq!(
            &events[..3],
            &[
                (FRAME_SAMPLES, false),
                (MAX_SAMPLES, false),
                (FRAME_SAMPLES, false)
            ]
        );
        assert_eq!(events.len(), 9);
        assert!(events[3..]
            .iter()
            .all(|entry| *entry == (FRAME_SAMPLES, true)));
        let evidence = playback.take_decode_evidence();
        assert_eq!(
            evidence.original_frames,
            4 * FRAME_SAMPLES as u64 / CHANNELS as u64
        );
        assert_eq!(evidence.fec_frames, 0);
        assert_eq!(
            evidence.plc_frames,
            6 * FRAME_SAMPLES as u64 / CHANNELS as u64
        );
        assert_eq!(evidence.deadline_misses.slots, 0);
        assert!(!playback.active());
    }

    #[test]
    fn samples_the_due_deadline_and_buffered_original_before_schedule_moves() {
        let arrived = Instant::now() - Duration::from_millis(100);
        let mut playback = Playback::new(PrimaryDecoder::new().unwrap(), arrived);
        let mut encoder = Encoder::new().unwrap();
        playback.ingest(&packet(&mut encoder, 0, 2, 2), arrived);
        playback.ingest(&packet(&mut encoder, 2, 2, 2), arrived);

        let deadline = arrived + JITTER_HOLD;
        playback.drain(deadline - Duration::from_micros(1), |_, _| unreachable!());
        assert!(playback.take_decode_evidence().primary_timing.is_none());
        playback.drain(deadline, |_, concealed| assert!(!concealed));
        let timing = playback.take_decode_evidence().primary_timing.unwrap();
        assert_eq!(timing.deadline, deadline);
        assert_eq!(timing.received_at, arrived);
        assert!(timing.observed_at >= deadline);
        assert_eq!(timing.hold, JITTER_HOLD);
        assert_eq!(timing.buffered_packets, 2);
        assert_eq!(playback.deadline, Some(deadline + 2 * FRAME_TIME));
    }

    #[test]
    fn an_already_funded_hold_keeps_the_original_source_and_deadline() {
        let now = Instant::now();
        let mut encoder = Encoder::new().unwrap();
        let original = packet(&mut encoder, 0, 1, 1);
        let frames = FRAME_SAMPLES / CHANNELS;
        let mut outputs = Vec::new();
        for (hold, funded) in [(0, 0), (SLEW_FRAMES, SLEW_FRAMES), (SLEW_FRAMES, 2)] {
            let mut playback = Playback::new(PrimaryDecoder::new().unwrap(), now);
            playback.ingest(&original, now);
            playback.target_extra = hold;
            let due = playback.deadline.unwrap();
            playback.drain_tagged_with_reserve(
                due,
                || (),
                |_, input, requested| {
                    assert_eq!(input, frames);
                    assert_eq!(requested, hold);
                    funded
                },
                |(), pcm, concealed, recovery, _| {
                    assert!(!concealed);
                    assert_eq!(recovery, 0);
                    outputs.push(pcm.to_vec());
                },
            );
            assert_eq!(
                playback.deadline,
                Some(due + FRAME_TIME + frame_duration(hold))
            );
        }
        assert_eq!(outputs[1], outputs[0]);
        let mut expected = vec![0; (frames + SLEW_FRAMES - 2) * CHANNELS];
        resample(&outputs[0], &mut expected);
        assert_eq!(outputs[2], expected);
    }

    #[cfg(feature = "audio-latency")]
    #[test]
    fn hold_growth_preserves_only_identifiable_timing_markers() {
        use crate::latency::CaptureTiming;

        let arrived = Instant::now();
        let timing = CaptureTiming {
            time_ns: 99_000_000,
            uncertainty_ns: 100_000,
        };
        for slots in [1, 2] {
            let mut encoder = Encoder::new().unwrap();
            let primer = packet(&mut encoder, 0, slots, slots);
            let body = packet(&mut encoder, u64::from(slots), slots, slots);
            let input_frames = FRAME_SAMPLES * usize::from(slots) / CHANNELS;
            for frame in [0, input_frames / 4, input_frames - 1, input_frames] {
                let tag = AudioTag { frame, timing };
                for fade_in in [false, true] {
                    let mut playback = Playback::new(PrimaryDecoder::new().unwrap(), arrived);
                    playback.ingest(&primer, arrived);
                    playback.drain(arrived + JITTER_HOLD, |_, concealed| assert!(!concealed));
                    playback.ingest_tagged(
                        &body,
                        arrived + FRAME_TIME * u32::from(slots),
                        Some(tag),
                    );
                    playback.fade_in = fade_in;
                    playback.target_extra = SLEW_FRAMES;

                    playback.drain_tagged(
                        playback.deadline.unwrap(),
                        || (),
                        |(), pcm, concealed, recovery, mark| {
                            assert!(!concealed);
                            assert_eq!(recovery, 0);
                            let output_frames = pcm.len() / CHANNELS;
                            assert_eq!(output_frames, input_frames + SLEW_FRAMES);
                            if fade_in || frame >= input_frames {
                                assert_eq!(mark, None);
                                return;
                            }
                            let mark = mark.expect("an original timing marker survives growth");
                            assert_eq!(mark.timing.time_ns, timing.time_ns);
                            let exact = frame * (output_frames - 1);
                            let rounded = mark.frame * (input_frames - 1);
                            let difference = rounded.abs_diff(exact);
                            assert!(2 * difference <= input_frames - 1);
                            assert_eq!(
                                mark.timing.uncertainty_ns,
                                timing.uncertainty_ns
                                    + (difference as u64 * 1_000_000_000).div_ceil(
                                        (input_frames - 1) as u64 * u64::from(SAMPLE_RATE)
                                    ),
                            );
                        },
                    );
                    assert_eq!(playback.applied_extra, SLEW_FRAMES);

                    playback.target_extra += SLEW_FRAMES;
                    playback.drain_tagged(
                        playback.deadline.unwrap(),
                        || (),
                        |(), pcm, concealed, _, mark| {
                            assert!(concealed);
                            assert_eq!(pcm.len() / CHANNELS, input_frames + SLEW_FRAMES);
                            assert_eq!(mark, None);
                        },
                    );
                    assert_eq!(playback.applied_extra, 2 * SLEW_FRAMES);
                }
            }
        }
    }

    #[test]
    fn deadline_misses_distinguish_single_slots_and_runs_across_polls() {
        let mut encoder = Encoder::new().unwrap();
        let start = Instant::now();
        let mut playback = Playback::new(PrimaryDecoder::new().unwrap(), start);
        let mut total = DeadlineMissEvidence::default();
        for sequence in 0..10 {
            let at = start + FRAME_TIME * sequence;
            if !matches!(sequence, 1 | 3..=5) {
                let packet = packet(&mut encoder, u64::from(sequence), 1, 1);
                assert!(matches!(
                    playback.ingest(&packet, at),
                    Arrival::Accepted { .. }
                ));
            }
            playback.drain(at + JITTER_HOLD, |_, _| {});
            let evidence = playback.take_decode_evidence().deadline_misses;
            total.slots += evidence.slots;
            total.runs += evidence.runs;
            total.multi_slot_runs += evidence.multi_slot_runs;
            total.longest_run_slots = total.longest_run_slots.max(evidence.longest_run_slots);
        }
        assert_eq!(total.slots, 4);
        assert_eq!(total.runs, 2);
        assert_eq!(total.multi_slot_runs, 1);
        assert_eq!(total.longest_run_slots, 3);
    }

    #[test]
    fn recognized_late_primary_confirms_its_pending_deadline_miss_once() {
        let mut encoder = Encoder::new().unwrap();
        let start = Instant::now();
        let mut playback = Playback::new(PrimaryDecoder::new().unwrap(), start);
        playback.ingest(&packet(&mut encoder, 0, 1, 1), start);
        playback.drain(start + JITTER_HOLD, |_, missing| assert!(!missing));
        let deadline = start + JITTER_HOLD + FRAME_TIME;
        playback.drain(deadline, |_, missing| assert!(missing));
        assert_eq!(playback.take_decode_evidence().deadline_misses.slots, 0);

        let delayed = packet(&mut encoder, 1, 1, 1);
        assert_eq!(
            playback.ingest(&delayed, deadline + Duration::from_millis(1)),
            Arrival::Late
        );
        let evidence = playback.take_decode_evidence().deadline_misses;
        assert_eq!(evidence.slots, 1);
        assert_eq!(evidence.runs, 1);
        assert_eq!(evidence.multi_slot_runs, 0);
        assert_eq!(evidence.longest_run_slots, 1);
        playback.ingest(&delayed, deadline + Duration::from_millis(2));
        assert_eq!(playback.take_decode_evidence().deadline_misses.slots, 0);
    }

    fn lbrr_packets() -> (Vec<Vec<u8>>, usize) {
        let mut encoder = Encoder::new().unwrap();
        encoder
            .setting(
                opus::OPUS_SET_SIGNAL_REQUEST,
                opus::OPUS_SIGNAL_VOICE as i32,
            )
            .unwrap();
        let rate = Rate {
            bitrate: 32_000,
            loss_percent: 20,
        };
        let slots = 2;
        let packets: Vec<_> = (0..16)
            .map(|i| {
                let mut bytes = [0; MAX_PACKET];
                let len = encoder
                    .encode(&wave(i * MAX_SAMPLES / CHANNELS, slots), rate, &mut bytes)
                    .unwrap();
                bytes[..len].to_vec()
            })
            .collect();
        let fec_index = (5..packets.len())
            .find(|&i| {
                let bytes = &packets[i];
                // SAFETY: bytes is a valid Opus packet from the encoder above.
                unsafe { opus::opus_packet_has_lbrr(bytes.as_ptr(), bytes.len() as i32) == 1 }
            })
            .expect("test fixture must encode in-band redundancy");
        (packets, fec_index)
    }

    #[test]
    fn counts_only_successful_lbrr_decode_as_fec() {
        let (packets, fec_index) = lbrr_packets();
        let slots = 2;
        let now = Instant::now();
        let at = |index: usize| now + FRAME_TIME * u32::from(slots) * index as u32;
        let mut playback = Playback::new(PrimaryDecoder::new().unwrap(), now);
        let mut plc_reference = Decoder::new().unwrap();
        let mut decoded = [0; MAX_SAMPLES];
        let feed = |playback: &mut Playback, index: usize, received_at| {
            let sequence = index as u64 * u64::from(slots);
            let body = [
                header(sequence, true, slots).as_slice(),
                &packets[index][..],
            ]
            .concat();
            assert_eq!(
                playback.ingest(&body, received_at),
                Arrival::Accepted { signal: true }
            );
        };
        for (index, packet) in packets.iter().take(fec_index - 1).enumerate() {
            feed(&mut playback, index, at(index));
            playback.drain(at(index) + JITTER_HOLD, |_, concealed| assert!(!concealed));
            assert!(plc_reference.decode(Some(packet), &mut decoded, false));
        }
        assert!(plc_reference.decode(None, &mut decoded, false));
        let deadline = at(fec_index - 1) + JITTER_HOLD;
        feed(
            &mut playback,
            fec_index,
            deadline - Duration::from_millis(1),
        );
        playback.drain(deadline, |pcm, concealed| {
            assert!(concealed, "legacy callback still marks a missing original");
            assert_ne!(
                pcm, decoded,
                "redundancy should decode differently from PLC"
            );
        });
        let evidence = playback.take_decode_evidence();
        assert_eq!(
            evidence.original_frames,
            (fec_index - 1) as u64 * MAX_SAMPLES as u64 / CHANNELS as u64
        );
        assert_eq!(evidence.fec_frames, MAX_SAMPLES as u64 / CHANNELS as u64);
        assert_eq!(evidence.plc_frames, 0);
        assert_eq!(evidence.deadline_misses.slots, u64::from(slots));
        assert_eq!(evidence.deadline_misses.runs, 1);
        assert_eq!(evidence.deadline_misses.longest_run_slots, u64::from(slots));
    }

    #[test]
    fn complete_fec_breaks_the_concealment_streak_without_a_fade_or_reset() {
        let (packets, fec_index) = lbrr_packets();
        let now = Instant::now();
        let at = |index: usize| now + 2 * FRAME_TIME * index as u32;
        let mut playback = Playback::new(PrimaryDecoder::new().unwrap(), now);
        let mut reference = Decoder::new().unwrap();
        let mut decoded = [0; MAX_SAMPLES];
        let feed = |playback: &mut Playback, index: usize, received_at| {
            let body = [
                header(2 * index as u64, true, 2).as_slice(),
                &packets[index],
            ]
            .concat();
            assert_eq!(
                playback.ingest(&body, received_at),
                Arrival::Accepted { signal: true }
            );
        };

        for (index, payload) in packets.iter().enumerate().take(fec_index - 3) {
            feed(&mut playback, index, at(index));
            playback.drain(at(index) + JITTER_HOLD, |_, missing| assert!(!missing));
            assert!(reference.decode(Some(payload), &mut decoded, false));
        }
        for index in fec_index - 3..fec_index - 1 {
            assert!(reference.decode(None, &mut decoded, false));
            playback.drain(at(index) + JITTER_HOLD, |pcm, missing| {
                assert!(missing);
                assert_eq!(pcm, decoded);
            });
        }
        assert_eq!(playback.concealed, 4);

        let repair_deadline = at(fec_index - 1) + JITTER_HOLD;
        feed(
            &mut playback,
            fec_index,
            repair_deadline - Duration::from_millis(1),
        );
        assert!(reference.decode(Some(&packets[fec_index]), &mut decoded, true));
        playback.drain(repair_deadline, |pcm, missing| {
            assert!(
                missing,
                "the original packet is still missing for link feedback"
            );
            assert_eq!(
                pcm, decoded,
                "do not fade the final 2 ms of verified repair"
            );
        });
        assert!(!playback.fade_in);
        assert_eq!(playback.concealed, 0);
        assert_eq!(playback.deadline, Some(at(fec_index) + JITTER_HOLD));
        assert!(reference.decode(Some(&packets[fec_index]), &mut decoded, false));
        playback.drain(at(fec_index) + JITTER_HOLD, |pcm, missing| {
            assert!(!missing);
            assert_eq!(
                pcm, decoded,
                "successor still uses the same decoder history"
            );
        });
        let evidence = playback.take_decode_evidence();
        assert_eq!(evidence.fec_frames, (MAX_SAMPLES / CHANNELS) as u64);
        assert_eq!(evidence.plc_frames, (2 * MAX_SAMPLES / CHANNELS) as u64);
    }

    #[test]
    fn lbrr_after_celt_can_return_plc_without_breaking_the_concealment_streak() {
        let (packets, fec_index) = lbrr_packets();
        let mut encoder = Encoder::new().unwrap();
        let mut celt = [0; MAX_PACKET];
        let size = encoder
            .encode(
                &wave(0, 2),
                Rate {
                    bitrate: 128_000,
                    loss_percent: 0,
                },
                &mut celt,
            )
            .unwrap();
        let celt = &celt[..size];
        assert_ne!(
            celt[0] & 0x80,
            0,
            "fixture must start the decoder in CELT mode"
        );
        let now = Instant::now();
        let at = |ms: u64| now + Duration::from_millis(ms);
        let mut playback = Playback::new(PrimaryDecoder::new().unwrap(), now);
        let mut reference = Decoder::new().unwrap();
        let mut decoded = [0; MAX_SAMPLES];
        playback.ingest(&[header(0, true, 2).as_slice(), celt].concat(), now);
        playback.drain(at(8), |_, missing| assert!(!missing));
        assert!(reference.decode(Some(celt), &mut decoded, false));
        for deadline in [28, 48] {
            playback.drain(at(deadline), |_, missing| assert!(missing));
            assert!(reference.decode(None, &mut decoded, false));
        }
        assert_eq!(playback.concealed, 4);
        // This packet has LBRR, but bundled Opus chooses PLC on a CELT-to-SILK/hybrid
        // transition even when decode_fec returns the requested duration.
        let lbrr = &packets[fec_index];
        assert!(reference.decode(Some(lbrr), &mut decoded, true));
        ramp(&mut decoded, false);
        playback.ingest(&[header(8, true, 2).as_slice(), lbrr].concat(), at(67));
        playback.drain(at(68), |pcm, missing| {
            assert!(missing);
            assert_eq!(pcm, decoded);
        });
        assert!(playback.fade_in, "a true PLC streak still fades and resets");
        assert_eq!(playback.deadline, Some(at(76)));
        let evidence = playback.take_decode_evidence();
        assert_eq!(evidence.fec_frames, 0);
        assert_eq!(evidence.plc_frames, (3 * MAX_SAMPLES / CHANNELS) as u64);
    }

    #[test]
    fn stalled_playout_ignores_stale_media_and_resumes_at_the_first_new_slot() {
        for (slots, first) in [
            (1, 8),
            (2, 8),
            (1, SEQUENCE_MODULUS - 8),
            (2, SEQUENCE_MODULUS - 8),
        ] {
            let now = Instant::now();
            let mut encoder = Encoder::new().unwrap();
            let mut playback = Playback::new(PrimaryDecoder::new().unwrap(), now);
            let width = u64::from(slots);
            let packets: Vec<_> = (0..16)
                .map(|index| packet(&mut encoder, first + index * width, slots, slots))
                .collect();
            let duration_ms = 10 * width;
            for tick in 0..(16 * duration_ms + 200) {
                let at = now + Duration::from_millis(tick);
                let index = tick / duration_ms;
                if tick % duration_ms == 0 && index < 15 && index != 1 {
                    assert_eq!(
                        playback.ingest(&packets[index as usize], at),
                        Arrival::Accepted { signal: true },
                    );
                }
                playback.drain(at, |_, _| {});
            }
            assert!(!playback.active());
            assert_eq!(playback.take_lost_packets(), 1);

            let resumed = now + Duration::from_secs(2);
            assert_eq!(playback.ingest(&packets[1], resumed), Arrival::Ignored);
            assert!(!playback.active());
            let mut rendered = 0;
            playback.drain(resumed + JITTER_HOLD, |_, _| rendered += 1);
            assert_eq!(rendered, 0);

            let resumed = resumed + FRAME_TIME;
            assert_eq!(
                playback.ingest(&packets[15], resumed),
                Arrival::Accepted { signal: true },
            );
            playback.drain(resumed + JITTER_HOLD, |pcm, missing| {
                assert!(!missing);
                assert_eq!(pcm.len(), FRAME_SAMPLES * usize::from(slots));
                rendered += 1;
            });
            assert_eq!(rendered, 1);
            assert_eq!(playback.take_lost_packets(), 0);

            // A new session may start at any sequence, including a formerly stale one.
            playback.reset(resumed + FRAME_TIME * 10);
            assert_eq!(
                playback.ingest(&packets[1], resumed + FRAME_TIME * 10),
                Arrival::Accepted { signal: true },
            );
        }
    }

    #[test]
    fn stalled_playout_counts_confirmed_gaps_and_keeps_clean_pauses_out_of_feedback() {
        let mut encoder = Encoder::new().unwrap();
        for (slots, gap, expected) in [(1, 0, 0), (1, 100, 100), (2, 100, 50)] {
            let now = Instant::now();
            let mut playback = Playback::new(PrimaryDecoder::new().unwrap(), now);
            for n in 0..3 {
                let sequence = n * u64::from(slots);
                let at = now + FRAME_TIME * sequence as u32;
                playback.ingest(&packet(&mut encoder, sequence, slots, slots), at);
                playback.drain(at + JITTER_HOLD, |_, _| {});
            }
            for tick in 6..=25 {
                playback.drain(now + FRAME_TIME * tick, |_, _| {});
            }
            assert!(!playback.active());
            assert_eq!(playback.take_lost_packets(), 0);
            assert_eq!(playback.missing, 0);
            assert_eq!(playback.take_decode_evidence().deadline_misses.slots, 0);
            assert_eq!(playback.feedback(now + FEEDBACK_INTERVAL), None);
            let resumed = 3 * u64::from(slots) + gap;
            let at = now + Duration::from_secs(2);
            playback.ingest(&packet(&mut encoder, resumed, slots, slots), at);
            playback.drain(at + JITTER_HOLD, |_, _| {});
            assert_eq!(playback.take_lost_packets(), expected);
            assert_eq!(u64::from(playback.missing), gap);
            let misses = playback.take_decode_evidence().deadline_misses;
            let processed = if gap == 0 { 0 } else { u64::from(MAX_CONCEAL) };
            assert_eq!(misses.slots, processed);
            assert_eq!(misses.longest_run_slots, processed);
            playback.ingest(
                &packet(&mut encoder, resumed + u64::from(slots), slots, slots),
                at + FRAME_TIME * u32::from(slots),
            );
            assert_eq!(playback.take_lost_packets(), 0);
        }
    }

    #[test]
    fn unreachable_delay_does_not_grow_but_retains_an_earned_moderate_reserve() {
        let now = Instant::now();
        let mut receiver = Playback::new(PrimaryDecoder::new().unwrap(), now);
        let mut sender = Encoder::new().unwrap();
        let mut events = Vec::new();
        for seq in 0..1800 {
            let t = seq * 10;
            let delay = if seq % 20 < 2 && (2000..10000).contains(&t) {
                22
            } else if seq % 20 < 2 && t >= 10000 {
                38
            } else {
                0
            };
            events.push((t + delay, packet(&mut sender, seq, 1, 1)));
        }
        events.sort_by_key(|e| e.0);
        let mut it = events.into_iter().peekable();
        for ms in 0..17950 {
            let at = now + Duration::from_millis(ms);
            while it.peek().is_some_and(|e| e.0 == ms) {
                receiver.ingest(&it.next().unwrap().1, at);
            }
            receiver.drain(at, |_, _| {});
            receiver.feedback(at);
            if ms == 9500 {
                assert_eq!(receiver.applied_extra, 14 * FRAMES_PER_MS);
            }
            if ms >= 15000 {
                assert_eq!(receiver.applied_extra, 14 * FRAMES_PER_MS);
            }
        }
        // Continued late originals cannot grow this moderate reserve, but they
        // are not healthy evidence for releasing the allowance already earned.
        assert_eq!(receiver.target_extra, 14 * FRAMES_PER_MS);
    }

    #[test]
    fn late_packets_change_hold_while_missing_packets_change_rate() {
        let now = Instant::now();
        let mut encoder = Encoder::new().unwrap();
        let packets: Vec<_> = (0..500)
            .map(|seq| packet(&mut encoder, seq, 1, 1))
            .collect();
        for reordered in [true, false] {
            let mut playback = Playback::new(PrimaryDecoder::new().unwrap(), now);
            let mut control = RateControl::default();
            let mut supplied = 0;
            for ms in 0..5000 {
                let at = now + Duration::from_millis(ms);
                let impaired = |t: u64| t < 500 && t % 80 == 40;
                if ms % 10 == 0 && !impaired(ms) {
                    playback.ingest(&packets[ms as usize / 10], at);
                }
                if reordered && ms >= 19 && impaired(ms - 19) {
                    assert_eq!(
                        playback.ingest(&packets[(ms - 19) as usize / 10], at),
                        Arrival::Late
                    );
                }
                let previous = playback.applied_extra;
                playback.drain_with_recovery(at, |pcm, _, recovery| {
                    supplied += pcm.len() / CHANNELS - recovery;
                });
                assert!(previous.abs_diff(playback.applied_extra) <= SLEW_FRAMES);
                assert_eq!(
                    supplied,
                    playback.next.unwrap() as usize * FRAME_SAMPLES / CHANNELS
                        + playback.applied_extra
                );
                if let Some(loss) = playback.feedback(at) {
                    if reordered {
                        assert_eq!(loss, 0);
                    }
                    control.observe(loss, None);
                }
                // The small reserve deliberately outlasts the former 4.5s
                // endpoint only on the arm with confirmed late originals.
                if ms == 4499 {
                    if reordered {
                        assert!(playback.applied_extra <= LATE_HOLD_STEP);
                    } else {
                        assert_eq!(playback.applied_extra, 0);
                    }
                }
                if ms == 800 {
                    if reordered {
                        assert_eq!(playback.applied_extra, MAX_EXTRA_FRAMES);
                        assert_eq!(control.rate.bitrate, START_RATE);
                    } else {
                        assert_eq!(playback.target_extra, 0);
                        assert!(control.rate.bitrate < START_RATE);
                    }
                }
            }
            assert_eq!(playback.applied_extra, 0);
            assert_eq!(playback.take_lost_packets(), if reordered { 0 } else { 6 });
        }
    }

    #[test]
    fn congestion_reduces_bitrate_and_clean_feedback_restores_it_within_bounds() {
        let mut control = RateControl::default();
        control.observe(0, Some((0, 3_000)));
        for tick in 1..=10 {
            control.observe(100, Some((tick * 250, 30_000)));
        }
        assert_eq!(control.rate.bitrate, MIN_RATE);
        for tick in 11..=210 {
            control.observe(0, Some((tick * 250, 3_000)));
        }
        assert_eq!(control.rate.bitrate, MAX_RATE);
    }

    #[test]
    fn reorder_reset_counts_only_unique_queued_slots_before_the_new_anchor() {
        let now = Instant::now();
        let start = SEQUENCE_MODULUS - 6;
        let mut encoder = Encoder::new().unwrap();
        let mut playback = Playback::new(PrimaryDecoder::new().unwrap(), now);
        let first = packet(&mut encoder, start, 1, 1);
        assert!(matches!(
            playback.ingest(&first, now),
            Arrival::Accepted { .. }
        ));
        let due = now + JITTER_HOLD;
        playback.drain(due, |_, concealed| assert!(!concealed));
        let evidence = playback.take_decode_evidence();
        assert_eq!(evidence.original_frames, 480);
        assert_eq!(evidence.reorder_discarded_slots, 0);

        // The old starts overlap at slot 3 and straddle the new anchor at slot 13.
        for (offset, slots) in [(3, 1), (2, 2), (12, 2)] {
            let queued = packet(&mut encoder, start + offset, slots, 1);
            assert!(matches!(
                playback.ingest(&queued, due),
                Arrival::Accepted { .. }
            ));
            assert_eq!(playback.ingest(&queued, due), Arrival::Ignored);
        }
        assert_eq!(playback.take_decode_evidence().reorder_discarded_slots, 0);
        let anchor = packet(&mut encoder, start + 13, 1, 1);
        assert!(matches!(
            playback.ingest(&anchor, due),
            Arrival::Accepted { .. }
        ));
        let evidence = playback.take_decode_evidence();
        assert_eq!(evidence.reorder_discarded_slots, 3); // Slots 2, 3 and 12.
        assert_eq!(
            evidence.original_frames + evidence.fec_frames + evidence.plc_frames,
            0
        );
        assert_eq!(evidence.deadline_misses.slots, 0);
        assert_eq!(playback.take_decode_evidence().reorder_discarded_slots, 0);
        playback.reset(due);
        assert_eq!(playback.take_decode_evidence().reorder_discarded_slots, 0);
    }

    #[test]
    fn mixed_width_and_reordered_arrivals_cross_wire_rollover_without_inventing_coverage() {
        let at = Instant::now();
        let base = SEQUENCE_MODULUS - 16;
        let mut arrival_tail = ArrivalTail::default();
        let mut ends = Vec::new();
        let mut seq = base;
        for n in 0..64 {
            let slots = 1 + (n % 2) as u8;
            ends.push((seq, slots));
            seq += u64::from(slots);
        }
        let excluded = ends[36];
        let mut arrival_time = at;
        for pair in ends.chunks(2) {
            for &(seq, slots) in pair.iter().rev() {
                if (seq, slots) == excluded {
                    continue;
                }
                let wire = seq & u64::from(SEQUENCE_MASK);
                let unwrapped = unwrap_sequence(wire, Some(arrival_tail.newest.max(base)));
                assert_eq!(unwrapped, seq);
                arrival_time += Duration::from_millis(15);
                arrival_tail.extra_frames(unwrapped + u64::from(slots), slots, arrival_time);
            }
        }
        assert_ne!((arrival_tail.received >> 8) as u64, u64::MAX);
        let before = arrival_tail.received;
        let other = ends[35];
        arrival_tail.extra_frames(
            other.0 + u64::from(other.1),
            1,
            arrival_time + Duration::from_millis(1),
        );
        assert_eq!(arrival_tail.received, before);
        arrival_tail.extra_frames(
            excluded.0 + u64::from(excluded.1),
            excluded.1,
            arrival_time + Duration::from_millis(2),
        );
        assert_eq!((arrival_tail.received >> 8) as u64, u64::MAX);
    }
    #[test]
    fn missing_or_out_of_budget_packet_blocks_the_incremental_reserve() {
        let start = Instant::now();
        for (has_loss, exceeds_budget, expected) in
            [(false, false, 14), (true, false, 0), (false, true, 0)]
        {
            let mut arrivals = Vec::new();
            for seq in 0..500u64 {
                if has_loss && seq % 40 == 15 {
                    continue;
                }
                let delay = if exceeds_budget && seq % 40 == 12 {
                    38
                } else if seq % 20 < 2 {
                    22
                } else {
                    0
                };
                arrivals.push((seq * 10 + delay, seq + 1));
            }
            arrivals.sort_unstable();
            let mut arrival_tail = ArrivalTail::default();
            let max = arrivals
                .into_iter()
                .map(|(ms, end)| {
                    arrival_tail.extra_frames(end, 1, start + Duration::from_millis(ms))
                })
                .max()
                .unwrap();
            assert_eq!(max, expected * FRAMES_PER_MS);
        }
    }
}

#[cfg(test)]
mod silent_span_pcm_tests;

#[cfg(test)]
mod adjacent_native_cadence_tests;

#[cfg(all(test, feature = "audio-latency"))]
mod startup_output_tests;

#[cfg(test)]
mod loss_maturation_tests;
