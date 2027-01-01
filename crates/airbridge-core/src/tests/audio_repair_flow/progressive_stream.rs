//! Stream fixture for the production cadence and learned-repayment paths.
//! Source PCM, feedback relay and callback timing match the frozen research shape.
//! Device presentation is outside this synthetic callback test.
use super::*;
use std::{collections::BTreeMap, ops::RangeInclusive};

mod feedback_replay;

const SLOTS: usize = 1100;
const FRAMES: usize = codec::FRAME_SAMPLES / CHANNELS;
const CALLBACK_FRAMES: usize = 192;
const CALLBACKS: usize = 2750;

fn cue_sample(frame: usize, cue: usize, channel: usize) -> f64 {
    let time = frame as f64 / SAMPLE_RATE as f64;
    let phase =
        std::f64::consts::TAU * ((1800.0 + 180.0 * cue as f64) * time + 71000.0 * time * time);
    let envelope = (std::f64::consts::PI * frame as f64 / (2 * FRAMES - 1) as f64)
        .sin()
        .powi(2);
    let [amplitude, offset] = [[12_000.0, 0.0], [10_500.0, 0.65]][channel];
    amplitude * envelope * (phase + offset).sin()
}

fn program_with_cues(slot: usize, cue_slots: &[usize]) -> [i16; codec::FRAME_SAMPLES] {
    let cue = cue_slots
        .iter()
        .position(|&first| (first..first + 2).contains(&slot));
    std::array::from_fn(|sample| {
        let channel = sample % CHANNELS;
        let frame = sample / CHANNELS;
        let phase =
            std::f64::consts::TAU * 731.0 * (slot * FRAMES + frame) as f64 / SAMPLE_RATE as f64;
        let bed = [3000.0 * phase.sin(), 2300.0 * (phase + 1.2).sin()][channel];
        let marker = cue.map_or(0.0, |i| {
            cue_sample((slot - cue_slots[i]) * FRAMES + frame, i, channel)
        });
        (bed + marker).round() as i16
    })
}

#[derive(Debug)]
struct NativePublication {
    arrival: Duration,
    due: Duration,
    commit: Duration,
    first_fifo_crossing: Option<Duration>,
    route: u64,
    fifo_start: usize,
}

#[derive(Default, Debug)]
struct ProgressiveLedger {
    clock: (u32, u32),
    // A fourth, distinct retirement column. Unsettled frames remain in pending.
    state: (u32, usize, usize),
    exhaustion: (usize, usize),
    peak_fraction: u32,
    peak_unsettled: usize,
    last_advance: Option<Duration>,
    last_route_blocked: Option<Duration>,
    tail_route_blocked: usize,
    tail_route_ready: usize,
    equation_failures: usize,
    final_playing_route: Option<u64>,
}

struct Replay {
    progressive: ProgressiveLedger,
    native: BTreeMap<usize, NativePublication>,
    first_backed_route: Option<u64>,
    route_replaced_after_priming: bool,
    repayment: ([usize; 3], usize),
    final_margin: (usize, usize, usize),
    fifo_inventory: (usize, usize, usize),
    total_pending: usize,
    hold_peaks: (usize, usize, usize, usize),
    debt_saturated: bool,
    direct_expiry_discarded: u64,
    next_source: Option<(u64, Duration)>,
    output: Vec<i16>,
    missing: u64,
    original: u64,
    repeated: u64,
    history: u64,
    concealed: u64,
    late: u64,
    late_repair_frames: u64,
    callback_support: Vec<usize>,
    peak_pcm: usize,
    discarded: (u64, u64),
    carried_primaries: usize,
    carried_repeats: usize,
}

impl Replay {
    fn backs(&self, start: usize, frames: usize) -> bool {
        (start..start + frames).all(|frame| {
            let callback = frame / CALLBACK_FRAMES;
            frame % CALLBACK_FRAMES < self.callback_support[callback]
        })
    }
}

fn settle(player: &mut codec::Playback, receiver: &Shared, at: Instant, budget: usize) {
    receiver.playback.set_demand_worker_test_time(Some(at));
    player.set_measured_hold_route(receiver.playout.recovery_epoch());
    player.drain_to_route_budget(
        at,
        Some(receiver),
        budget,
        || receiver.playback_capacity(),
        |&epoch, frames, step| receiver.reuse_playback_reserve(epoch, frames, step),
        |epoch, pcm, _, recovery, _, state| {
            (receiver.enqueue_decoded_playback(epoch, pcm, recovery, state, |_, _| {}) == pcm.len())
                .then_some(epoch)
        },
    );
}

struct ReplayWorker {
    receiver: Session,
    decoder: codec::Playback,
    start: Instant,
    elapsed: Duration,
    deliveries: BTreeMap<Duration, Vec<(usize, Packet)>>,
    result: Replay,
    quality: Option<quality::QualitySample>,
    label: String,
    trace_windows_ms: Vec<RangeInclusive<u128>>,
    callback_phase_ms: u64,
    preference_edits: &'static [(u64, u8)],
    next_edit: usize,
    tracked_native: &'static [usize],
    callback_limit: usize,
    trace_stream: bool,
}

#[derive(Debug, PartialEq, Eq)]
struct RouteTrace {
    // FIFO cursors count stereo scalars. Margin and queue sizes count frames.
    hold_raw_effective_applied: (usize, usize, usize),
    fifo_read_write: (usize, usize),
    queued_frames: usize,
    recovery_frames: usize,
}

fn route_trace(player: &codec::Playback, shared: &Shared, _start: Instant) -> RouteTrace {
    RouteTrace {
        hold_raw_effective_applied: player.recovery_margin_for_test(),
        fifo_read_write: (
            shared.playback.read_cursor(),
            shared.playback.write_cursor(),
        ),
        queued_frames: shared.playback_capacity().1.route_frames,
        recovery_frames: shared.playout.recovery_frames(),
    }
}

impl ReplayWorker {
    fn new(
        start: Instant,
        label: String,
        trace_windows_ms: Vec<RangeInclusive<u128>>,
        feedback: bool,
    ) -> Self {
        let receiver = paused_capture_sender();
        let shared = &receiver.inner;
        shared.set_peer(Some(Peer {
            addr: bind(),
            epoch: [1; 16],
        }));
        shared.stopped.store(false, Ordering::Release);
        let mut decoder = playback(start);
        decoder.set_protection_preference(shared.preferences.policy().protection.strength());
        Self {
            receiver,
            decoder,
            start,
            elapsed: Duration::ZERO,
            deliveries: BTreeMap::new(),
            result: Replay {
                progressive: ProgressiveLedger::default(),
                native: BTreeMap::new(),
                first_backed_route: None,
                route_replaced_after_priming: false,
                repayment: ([0; 3], 0),
                final_margin: (0, 0, 0),
                fifo_inventory: (0, 0, 0),
                total_pending: 0,
                hold_peaks: (0, 0, 0, 0),
                debt_saturated: false,
                direct_expiry_discarded: 0,
                next_source: None,
                output: Vec::with_capacity(CALLBACKS * CALLBACK_FRAMES * CHANNELS),
                missing: 0,
                original: 0,
                repeated: 0,
                history: 0,
                concealed: 0,
                late: 0,
                late_repair_frames: 0,
                callback_support: Vec::with_capacity(CALLBACKS),
                peak_pcm: 0,
                discarded: (0, 0),
                carried_primaries: 0,
                carried_repeats: 0,
            },
            quality: feedback.then(quality::QualitySample::default),
            label,
            trace_windows_ms,
            callback_phase_ms: 1,
            preference_edits: &[],
            next_edit: 0,
            tracked_native: &[],
            callback_limit: CALLBACKS,
            trace_stream: false,
        }
    }

    fn enqueue(&mut self, at: Duration, ordinal: usize, packet: Packet) {
        assert!(at >= self.elapsed);
        self.deliveries
            .entry(at)
            .or_default()
            .push((ordinal, packet));
    }

    fn advance(
        &mut self,
        mut until: Duration,
        mut send_report: impl FnMut(Duration, [u8; 4]) -> Option<Duration>,
    ) -> Duration {
        assert!(until >= self.elapsed);
        let shared = &self.receiver.inner;
        while self.result.callback_support.len() < self.callback_limit {
            let due = Duration::from_millis(
                self.callback_phase_ms + 4 * self.result.callback_support.len() as u64,
            );
            let packet = self.deliveries.first_key_value().map(|(&at, _)| at);
            let wake = self
                .decoder
                .next_wake()
                .map(|at| at.duration_since(self.start))
                .filter(|at| *at > self.elapsed);
            let feedback = self.quality.as_ref().map(|_| {
                self.decoder
                    .feedback_at_for_test()
                    .duration_since(self.start)
            });
            let edit = self
                .preference_edits
                .get(self.next_edit)
                .map(|&(time, _)| Duration::from_millis(time));
            let elapsed = [packet, wake, feedback, edit]
                .into_iter()
                .flatten()
                .min()
                .unwrap_or(due)
                .min(due);
            if elapsed > until {
                break;
            }
            self.elapsed = elapsed;
            let at = self.start + elapsed;
            if Some(elapsed) == edit {
                let (_, preference) = self.preference_edits[self.next_edit];
                self.next_edit += 1;
                let due = self.decoder.source_deadline_for_test();
                let prior = self.decoder.recovery_margin_for_test().2;
                let requested = self
                    .receiver
                    .prepare_audio_preference_edit(AudioPreferenceField::Protection, preference)
                    .unwrap();
                let ticket = self
                    .receiver
                    .mark_audio_preference_storage_unconfirmed(requested.context)
                    .unwrap();
                self.receiver
                    .commit_audio_preferences(requested, ticket)
                    .unwrap();
                let committed = self.receiver.audio_policy_request().protection.strength();
                assert_eq!(committed, preference);
                self.decoder.set_protection_preference(committed);
                assert_eq!(self.decoder.source_deadline_for_test(), due);
                assert_eq!(self.decoder.recovery_margin_for_test().2, prior);
                eprintln!(
                    "{} t={elapsed:?} preference={preference} due={due:?} prior_applied={prior}",
                    self.label
                );
            }
            let trace = self
                .trace_windows_ms
                .iter()
                .any(|window| window.contains(&elapsed.as_millis()));
            let source_before = self.decoder.source_deadline_for_test();
            let fifo_start = shared.playback.write_cursor();
            let trace_route = trace && self.quality.is_some();
            let route_before = trace_route.then(|| route_trace(&self.decoder, shared, self.start));
            for (ordinal, packet) in self.deliveries.remove(&elapsed).into_iter().flatten() {
                let repeat = packet.kind == Kind::Lc3Repeat;
                let ingest = |decoder: &mut codec::Playback| {
                    decoder.ingest_record(
                        &packet.body,
                        at,
                        None,
                        repeat,
                        Some(shared.playback_capacity().1),
                    )
                };
                let mut arrival = ingest(&mut self.decoder);
                if arrival == codec::Arrival::SettleBeforeRestart {
                    settle(&mut self.decoder, shared, at, 1);
                    arrival = ingest(&mut self.decoder);
                    assert_ne!(arrival, codec::Arrival::SettleBeforeRestart);
                }
                if arrival == codec::Arrival::Standby {
                    settle(&mut self.decoder, shared, at, 1);
                }
                if trace {
                    eprintln!(
                        "{} t={elapsed:?} ordinal={ordinal} {:?} arrival={arrival:?}",
                        self.label, packet.kind,
                    );
                }
                self.result.carried_repeats += usize::from(repeat);
                self.result.carried_primaries += usize::from(!repeat);
                self.result.late += u64::from(arrival == codec::Arrival::Late);
            }
            settle(&mut self.decoder, shared, at, 4);
            if self.label.starts_with("roundtrip/")
                && matches!(elapsed.as_millis(), 1501 | 5201 | 6201 | 9851 | 10201)
            {
                let supplied: usize = self.result.callback_support.iter().sum();
                let source = self
                    .decoder
                    .source_deadline_for_test()
                    .map(|(source, due)| (source, due.duration_since(self.start)));
                eprintln!(
                    "{} t={elapsed:?} transition route {:?} source={source:?} supplied={supplied} spliced={}",
                    self.label,
                    route_trace(&self.decoder, shared, self.start),
                    shared.playout.recovery_spliced_frames()
                );
                eprintln!(
                    "{} t={elapsed:?} measured issued/splice/native/pending={:?}",
                    self.label,
                    shared.playout.measured_frame_ledger()
                );
            }
            let evidence = self.decoder.take_decode_evidence();
            if self.trace_stream {
                let (raw, receipt) = self.decoder.stream_hold_snapshot_for_test();
                let applied = self.decoder.recovery_margin_for_test().2;
                let debt = shared.playout.recovery_frames();
                let peaks = &mut self.result.hold_peaks;
                *peaks = (
                    peaks.0.max(raw),
                    peaks.1.max(applied),
                    peaks.2.max(receipt),
                    peaks.3.max(debt),
                );
            }
            for &(source, arrival, due, commit, route, reserved_fifo_start) in
                &evidence.native_commits
            {
                let ordinal = source as usize + 1;
                if !self.tracked_native.contains(&ordinal) {
                    continue;
                }
                assert_eq!(evidence.native_commits.len(), 1);
                assert_eq!(evidence.plc_frames, 0);
                assert_eq!(evidence.original_frames, FRAMES as u64);
                assert_eq!(shared.playout.recovery_epoch(), route);
                let commit_start = reserved_fifo_start.unwrap_or(fifo_start);
                let written = shared.playback.write_cursor() - commit_start;
                if self.trace_stream {
                    assert!(
                        (FRAMES * CHANNELS..=(FRAMES + codec::SLEW_FRAMES) * CHANNELS)
                            .contains(&written),
                        "complete source {ordinal} must use its native span within the existing slew"
                    );
                } else {
                    assert_eq!(
                        written,
                        FRAMES * CHANNELS,
                        "exact complete written interval for source {ordinal}"
                    );
                }
                assert!(
                    shared.playback.read_cursor() <= commit_start,
                    "source {ordinal} was already crossed before commit"
                );
                let fifo_start = commit_start;
                assert!(
                    self.result
                        .native
                        .insert(
                            ordinal,
                            NativePublication {
                                arrival: arrival.duration_since(self.start),
                                due: due.duration_since(self.start),
                                commit: commit.duration_since(self.start),
                                first_fifo_crossing: None,
                                route,
                                fifo_start,
                            }
                        )
                        .is_none()
                );
            }
            self.result.peak_pcm = self
                .result
                .peak_pcm
                .max(shared.playback_capacity().1.route_frames);
            self.result.discarded.0 += evidence.reorder_discarded_slots;
            self.result.direct_expiry_discarded += evidence.direct_expiry_discarded_slots;
            self.result.discarded.1 = shared.dropped_playback.load(Ordering::Relaxed);
            self.result.missing += evidence.deadline_misses.slots;
            self.result.original += evidence.original_frames;
            self.result.repeated += evidence.repeat_frames;
            self.result.history += evidence.history_frames;
            self.result.concealed += evidence.plc_frames;
            self.result.late_repair_frames += evidence.repair_after_deadline_frames;
            if let Some(route_before) = route_before {
                let after = route_trace(&self.decoder, shared, self.start);
                if route_before != after {
                    eprintln!(
                        "{} t={elapsed:?} decoder route {route_before:?} -> {after:?}",
                        self.label
                    );
                }
            }
            if trace && evidence.original_frames + evidence.fec_frames + evidence.plc_frames != 0 {
                let cursor = |entry: Option<(u64, Instant)>| {
                    entry.map(|(seq, deadline)| (seq + 1, deadline.duration_since(self.start)))
                };
                eprintln!(
                    "{} t={elapsed:?} cursor={:?}->{:?} original={} repeat={} history={} plc={} deadline misses={}",
                    self.label,
                    cursor(source_before),
                    cursor(self.decoder.source_deadline_for_test()),
                    evidence.original_frames,
                    evidence.repeat_frames,
                    evidence.history_frames,
                    evidence.plc_frames,
                    evidence.deadline_misses.slots,
                );
            }
            if let Some(publisher) = &mut self.quality {
                if self.decoder.feedback_due(at) {
                    let loss = self
                        .decoder
                        .feedback_for_route(at, shared.playout.recovery_epoch());
                    let sample = self.decoder.quality_sample(at);
                    let report_quality = publisher.sample(sample, self.decoder.quality_pending());
                    if loss.is_some() || report_quality {
                        let [lo, hi] = loss.unwrap_or(quality::UNAVAILABLE).to_le_bytes();
                        let [error_lo, error_hi] = publisher.encoded(report_quality).to_le_bytes();
                        if let Some(resume) = send_report(elapsed, [lo, hi, error_lo, error_hi]) {
                            assert!(resume >= elapsed);
                            until = until.min(resume);
                        }
                    }
                }
            }
            if elapsed == due {
                let mut pcm = [0; CALLBACK_FRAMES * CHANNELS];
                shared.playback.set_demand_test_time(Some(at));
                let read_before = shared.playback.read_cursor();
                let spliced = shared.playout.recovery_spliced_frames();
                let samples = self.receiver.pull_playback(&mut pcm);
                let read_after = shared.playback.read_cursor();
                if self.label.starts_with("progressive-stream/") {
                    let state = shared.playout.learned_repayment_research_state();
                    let exhaustion = shared.playout.learned_repayment_exhaustion_state();
                    let ([issued, spliced, native], pending) =
                        shared.playout.measured_frame_ledger();
                    let ledger = &mut self.result.progressive;
                    ledger.equation_failures +=
                        usize::from(issued != spliced + native + state.2 + exhaustion.1 + pending);
                    ledger.peak_fraction = ledger.peak_fraction.max(state.0);
                    ledger.peak_unsettled = ledger.peak_unsettled.max(state.1);
                    if state.2 != ledger.state.2 {
                        ledger.last_advance = Some(elapsed);
                    }
                    if samples == pcm.len() && shared.playout.playing_route().is_none() {
                        ledger.last_route_blocked = Some(elapsed);
                        if elapsed >= Duration::from_secs(29) {
                            ledger.tail_route_blocked += 1;
                        }
                    } else if samples == pcm.len() && elapsed >= Duration::from_secs(29) {
                        ledger.tail_route_ready += 1;
                    }
                    if (state.2 != ledger.state.2 && (state.2 == 1 || state.0 == 0))
                        || elapsed.as_millis() % 1000 == self.callback_phase_ms as u128
                    {
                        eprintln!(
                            "{} repayment at={elapsed:?} issued/splice/native/progressive/pending={:?} state={state:?} exhaustion={exhaustion:?} read={read_before}..{read_after} write={} playing={:?}",
                            self.label,
                            (issued, spliced, native, state.2, pending),
                            shared.playback.write_cursor(),
                            shared.playout.playing_route()
                        );
                    }
                    ledger.clock = shared.playout.playback_clock_for_test();
                    ledger.state = state;
                    ledger.exhaustion = exhaustion;
                }
                if samples != 0 {
                    let epoch = shared.playout.recovery_epoch();
                    self.result.route_replaced_after_priming |=
                        *self.result.first_backed_route.get_or_insert(epoch) != epoch;
                }
                for native in self
                    .result
                    .native
                    .values_mut()
                    .filter(|native| native.first_fifo_crossing.is_none())
                {
                    if read_before <= native.fifo_start && native.fifo_start < read_after {
                        assert_eq!(samples / CHANNELS, CALLBACK_FRAMES);
                        assert_eq!(shared.playout.recovery_spliced_frames(), spliced);
                        native.first_fifo_crossing = Some(elapsed);
                    }
                }
                if trace_route {
                    let write = shared.playback.write_cursor();
                    eprintln!(
                        "{} t={elapsed:?} simulated callback FIFO read={read_before}..{read_after} write={write} supplied={} frames",
                        self.label,
                        samples / CHANNELS,
                    );
                }
                assert!(samples.is_multiple_of(CHANNELS) && samples <= pcm.len());
                self.result.callback_support.push(samples / CHANNELS);
                self.result.output.extend_from_slice(&pcm);
            }
        }
        until
    }

    fn finish(mut self) -> Replay {
        self.result.repayment = self.receiver.inner.playout.measured_frame_ledger();
        self.result.progressive.clock = self.receiver.inner.playout.playback_clock_for_test();
        self.result.progressive.state = self
            .receiver
            .inner
            .playout
            .learned_repayment_research_state();
        self.result.progressive.exhaustion = self
            .receiver
            .inner
            .playout
            .learned_repayment_exhaustion_state();
        self.result.progressive.final_playing_route = self.receiver.inner.playout.playing_route();
        self.result.final_margin = self.decoder.recovery_margin_for_test();
        self.result.next_source = self
            .decoder
            .source_deadline_for_test()
            .map(|(source, due)| (source, due.duration_since(self.start)));
        let shared = &self.receiver.inner;
        self.result.total_pending = shared.playout.recovery_frames();
        self.result.debt_saturated = shared.playout.research_debt_saturated();
        self.result.fifo_inventory = (
            shared.playback.write_cursor() / CHANNELS,
            shared.playback.read_cursor() / CHANNELS,
            shared.playback_capacity().1.route_frames,
        );
        assert!(self.deliveries.is_empty());
        assert_eq!(self.result.callback_support.len(), self.callback_limit);
        self.receiver.inner.set_peer(None);
        self.result
    }
}

fn dot(left: &[f64], right: &[f64]) -> f64 {
    left.iter().zip(right).map(|(x, y)| x * y).sum()
}

fn remove_bed(signal: &mut [f64]) {
    let mut basis: [[f64; FRAMES]; 3] = [
        [1.0; FRAMES],
        std::array::from_fn(|f| {
            (std::f64::consts::TAU * 731.0 * f as f64 / SAMPLE_RATE as f64).sin()
        }),
        std::array::from_fn(|f| {
            (std::f64::consts::TAU * 731.0 * f as f64 / SAMPLE_RATE as f64).cos()
        }),
    ];
    for i in 0..basis.len() {
        let (previous, current) = basis.split_at_mut(i);
        let vector = &mut current[0];
        for direction in previous {
            let projection = dot(vector, direction);
            vector
                .iter_mut()
                .zip(direction)
                .for_each(|(x, y)| *x -= projection * *y);
        }
        let norm = dot(vector, vector).sqrt();
        vector.iter_mut().for_each(|x| *x /= norm);
        let projection = dot(signal, vector);
        signal
            .iter_mut()
            .zip(vector)
            .for_each(|(x, y)| *x -= projection * *y);
    }
}

#[derive(Clone, Copy, Debug)]
struct HalfScore {
    correlation: f64,
    ratio: f64,
}

impl HalfScore {
    fn passes(self) -> bool {
        self.correlation >= 0.70 && self.ratio >= 0.50
    }
}

fn half_score(template: &[f64], output: &[f64], peak: usize) -> HalfScore {
    let mut expected = template.to_vec();
    remove_bed(&mut expected);
    let expected_energy = dot(&expected, &expected);
    (peak - 8..=peak + 8)
        .map(|start| {
            let mut observed = output[start..start + FRAMES].to_vec();
            remove_bed(&mut observed);
            let observed_energy = dot(&observed, &observed);
            let gain = dot(&expected, &observed);
            HalfScore {
                correlation: if observed_energy > 0.0 {
                    gain / (observed_energy * expected_energy).sqrt()
                } else {
                    0.0
                },
                ratio: gain / expected_energy,
            }
        })
        .max_by(|a, b| a.correlation.total_cmp(&b.correlation))
        .unwrap()
}

// The local peak locates each chirp. This half-fidelity diagnostic uses a
// shorter fixed search window than the archived end-to-end scorer.
fn scores_with_cues(
    replay: &Replay,
    cue: usize,
    cue_slots: &[usize],
) -> ([usize; CHANNELS], [[HalfScore; 2]; CHANNELS]) {
    let expected = cue_slots[cue] * FRAMES;
    let window_start = expected - 2 * FRAMES - 8;
    let window_end = expected + 12 * FRAMES + 8;
    let output = &replay.output[window_start * CHANNELS..window_end * CHANNELS];
    let peaks_and_halves: [_; CHANNELS] = std::array::from_fn(|channel| {
        let observed: Vec<_> = output
            .chunks_exact(CHANNELS)
            .map(|pair| f64::from(pair[channel]))
            .collect();
        let template: Vec<_> = (0..2 * FRAMES)
            .map(|frame| cue_sample(frame, cue, channel))
            .collect();
        let peak = (8..12 * FRAMES + 8)
            .map(|start| (start, dot(&template, &observed[start..start + 2 * FRAMES])))
            .max_by(|a, b| a.1.total_cmp(&b.1))
            .unwrap()
            .0;
        let halves = std::array::from_fn(|half| {
            let first = half * FRAMES;
            half_score(&template[first..first + FRAMES], &observed, peak + first)
        });
        (peak + window_start, halves)
    });
    (
        peaks_and_halves.map(|(peak, _)| peak),
        peaks_and_halves.map(|(_, halves)| halves),
    )
}

// Baseline-only synthetic clock and native decode/playout profile.
// Explicit ignored fixture; production paths unchanged.
#[cfg(target_os = "linux")]
mod underrun_matrix;
