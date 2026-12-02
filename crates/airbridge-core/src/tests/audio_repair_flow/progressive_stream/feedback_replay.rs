//! A virtual relay returns the decoder's reports to the transmitting session.
//! The frozen control preserves timing, availability, and ping measurements.
//! A valid loss or quality value becomes the measured clean-prefix value.
use super::*;

const FORWARD: Duration = Duration::from_millis(1);
const RETURN: Duration = Duration::from_millis(4);
const HOLD: Duration = Duration::from_millis(35);
const AUDIO_OVERHEAD: usize = 28 + wire::OVERHEAD + codec::HEADER;
const PREFERENCE_KBPS: u16 = 160;
const REPEATED: &[usize] = &[600, 700, 800, 900];

fn capture_at(ordinal: usize) -> Duration {
    SOURCE_INTERVAL * (ordinal as u32 - 1)
}

#[derive(Clone, Copy, Debug)]
enum FeedbackMode {
    Receiver,
    FrozenClean,
}

impl FeedbackMode {
    fn payload(self, bytes: [u8; 4], sent: Duration) -> [u8; 4] {
        if matches!(self, Self::Receiver) || sent < capture_at(REPEATED[0]) {
            return bytes;
        }
        let [lo, hi, error_lo, error_hi] = bytes;
        let freeze = |value: u16| if value <= 1000 { 0 } else { value };
        let loss = freeze(u16::from_le_bytes([lo, hi])).to_le_bytes();
        let quality = freeze(u16::from_le_bytes([error_lo, error_hi])).to_le_bytes();
        [loss[0], loss[1], quality[0], quality[1]]
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Report {
    sent: Duration,
    arrived: Duration,
    measured: [u8; 4],
    delivered: [u8; 4],
    ingress: u64,
    rtt_sample: Option<(u64, u64)>,
}

fn report_values(bytes: [u8; 4]) -> (u16, u16) {
    let [lo, hi, error_lo, error_hi] = bytes;
    (
        u16::from_le_bytes([lo, hi]),
        u16::from_le_bytes([error_lo, error_hi]),
    )
}

enum ReturnPacket {
    Pong(Vec<u8>),
    Feedback(Report),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct WireAudio {
    at: Duration,
    ordinal: usize,
    repeat: bool,
    bytes: usize,
    history: u8,
}

struct Relay {
    player: ReplayWorker,
    impairment: &'static [usize],
    held_successors: usize,
    hold: Duration,
    trace_stream: bool,
    last_test_format: Option<codec::PrimaryFormat>,
    remote: wire::Wire,
    peer: Peer,
    ingress: Receiver,
    returns: BTreeMap<Duration, Vec<ReturnPacket>>,
    reports: Vec<Report>,
    wire_audio: Vec<WireAudio>,
    next_ordinal: usize,
    mode: FeedbackMode,
    pings: usize,
    pongs: Vec<Duration>,
}

impl Relay {
    fn audio(&mut self, at: Duration, kind: Kind, body: &[u8]) {
        let repeat = kind == Kind::Lc3Repeat;
        let header = &body[..codec::HEADER];
        let matches_format = |ordinal, history, format| {
            header == codec::typed_header((ordinal - 1) as u64, true, 1, format, history)
        };
        let matches = |ordinal, history| {
            matches_format(ordinal, history, codec::PrimaryFormat::Lc3Stereo10)
                || (self.trace_stream
                    && matches_format(ordinal, history, codec::PrimaryFormat::Lc3Mono10))
        };
        let ordinal = if repeat {
            (self.next_ordinal.saturating_sub(2).max(1)..self.next_ordinal)
                .find(|&ordinal| matches(ordinal, false))
                .expect("repeat identity must match a recently emitted stereo primary")
        } else {
            let ordinal = self.next_ordinal;
            self.next_ordinal += 1;
            ordinal
        };
        let has_history = !repeat && matches(ordinal, true);
        assert!(has_history || matches(ordinal, false));
        if self.trace_stream && !repeat {
            let format = if matches_format(ordinal, has_history, codec::PrimaryFormat::Lc3Stereo10)
            {
                codec::PrimaryFormat::Lc3Stereo10
            } else {
                codec::PrimaryFormat::Lc3Mono10
            };
            if self.last_test_format != Some(format) {
                self.last_test_format = Some(format);
            }
        }
        let since_capture = at - capture_at(ordinal);
        assert!(since_capture < Duration::from_millis(8));
        if !repeat {
            assert_eq!(since_capture, Duration::ZERO);
        }
        self.wire_audio.push(WireAudio {
            at,
            ordinal,
            repeat,
            bytes: 28 + wire::OVERHEAD + body.len(),
            history: if has_history { body[codec::HEADER] } else { 0 },
        });
        if !repeat && self.impairment.contains(&ordinal) {
            return;
        }
        let held = !repeat
            && self
                .impairment
                .iter()
                .any(|&drop| (drop + 1..=drop + self.held_successors).contains(&ordinal));
        let delivery = at + FORWARD + if held { self.hold } else { Duration::ZERO };
        self.player.enqueue(
            delivery,
            ordinal,
            Packet {
                kind,
                body: body.to_vec(),
                has_history,
                since_capture,
            },
        );
    }

    fn outgoing(&mut self, sender: &Shared, at: Duration, kind: Kind, body: &[u8]) {
        // Use the native ping stamp and reflect it after forward transit. All
        // datagrams stay in memory. Only audio and ordinary ping use this relay.
        if !matches!(kind, Kind::Lc3Audio | Kind::Lc3Repeat | Kind::Ping) {
            return;
        }
        let mut packet = [0; wire::MAX_FRAME];
        let len = sender.wire.seal(kind, body, &mut packet).unwrap().len();
        let frame = self.remote.open(&mut packet[..len]).unwrap();
        if kind == Kind::Ping {
            assert_eq!(frame.payload.len(), 8);
            let received = at + FORWARD + RETURN;
            self.returns
                .entry(received)
                .or_default()
                .push(ReturnPacket::Pong(frame.payload.to_vec()));
            self.pings += 1;
        } else {
            self.audio(at, frame.kind, frame.payload);
        }
    }

    fn advance(&mut self, sender: &Shared, start: Instant, until: Duration) -> Duration {
        let returns = &mut self.returns;
        let until = returns
            .first_key_value()
            .map_or(until, |(&at, _)| until.min(at));
        let mode = self.mode;
        let until = self.player.advance(until, |sent, measured| {
            let arrived = sent + RETURN;
            let delivered = mode.payload(measured, sent);
            let report = Report {
                sent,
                arrived,
                measured,
                delivered,
                ingress: 0,
                rtt_sample: None,
            };
            returns
                .entry(arrived)
                .or_default()
                .push(ReturnPacket::Feedback(report));
            // Service the return packet before the next sender turn. A
            // control-only turn cannot move a capture or repair timer earlier.
            Some(arrived)
        });
        while let Some((&at, _)) = returns.first_key_value() {
            if at > until {
                break;
            }
            let (_, datagrams) = returns.pop_first().unwrap();
            for datagram in datagrams {
                let mut feedback = [0; feedback_wire::SAMPLE_BYTES];
                let (kind, payload) = match &datagram {
                    ReturnPacket::Pong(stamp) => (Kind::Pong, stamp.as_slice()),
                    ReturnPacket::Feedback(report) => {
                        (Kind::AudioFeedback, feedback_wire::Timing::Unavailable.encode(report.delivered, &mut feedback))
                    }
                };
                let prior = sender.audio_feedback.load(Ordering::Relaxed);
                let prior_quality = sender.peer_quality_report.load(Ordering::Relaxed);
                let mut packet = [0; wire::MAX_FRAME];
                let len = self.remote.seal(kind, payload, &mut packet).unwrap().len();
                let frame = sender.wire.open(&mut packet[..len]).unwrap();
                self.ingress
                    .handle_at(sender, self.peer.addr, frame, start + at);
                match datagram {
                    ReturnPacket::Pong(_) => {
                        assert_eq!(
                            sender.rtt_micros.load(Ordering::Relaxed).checked_sub(1),
                            Some((FORWARD + RETURN).as_micros() as u64)
                        );
                        self.pongs.push(at);
                    }
                    ReturnPacket::Feedback(mut report) => {
                        let (loss, error) = report_values(report.delivered);
                        let updated = sender.audio_feedback.load(Ordering::Relaxed);
                        if loss <= 1000 {
                            assert_ne!(updated, prior);
                            assert_eq!(updated as u16, loss);
                        } else {
                            assert_eq!(updated, prior);
                        }
                        let now_ms = EvidenceTime::model(start + at).age.unwrap().ns() / 1_000_000;
                        assert_eq!(
                            sender.peer_quality_report.load(Ordering::Relaxed),
                            quality::apply_report(now_ms, prior_quality, error)
                        );
                        report.ingress = updated;
                        let observed_ms = sender
                            .rtt_observed_ms
                            .load(Ordering::Acquire)
                            .checked_sub(1);
                        let rtt_us = sender.rtt_micros.load(Ordering::Relaxed).checked_sub(1);
                        let start_ms = start.duration_since(sender.start).as_millis() as u64;
                        report.rtt_sample =
                            observed_ms.zip(rtt_us).map(|(ms, us)| (ms - start_ms, us));
                        self.reports.push(report);
                    }
                }
            }
        }
        until
    }
}

struct Outcome {
    result: Replay,
    reports: Vec<Report>,
    wire_audio: Vec<WireAudio>,
    pongs: Vec<Duration>,
}

struct FixtureOptions {
    cues: &'static [usize],
    phase_ms: u64,
    fixed_floor: bool,
    preference: u8,
    preference_edits: &'static [(u64, u8)],
    tracked_native: &'static [usize],
    slot_count: usize,
    trace_stream: bool,
    cadence_only: bool,
    progressive_repayment: bool,
    held_successors: usize,
    hold: Duration,
}

impl FixtureOptions {
    fn standard(cues: &'static [usize], phase_ms: u64, fixed_floor: bool, preference: u8) -> Self {
        Self {
            cues,
            phase_ms,
            fixed_floor,
            preference,
            preference_edits: &[],
            tracked_native: &[],
            slot_count: SLOTS,
            trace_stream: false,
            cadence_only: false,
            progressive_repayment: false,
            held_successors: 3,
            hold: HOLD,
        }
    }
}

fn run_with(
    label: &str,
    impairment: &'static [usize],
    mode: FeedbackMode,
    options: FixtureOptions,
) -> Outcome {
    let key = PairingKey::generate().unwrap();
    let remote = wire::Wire::new(&key, false).unwrap();
    let sender = Session::start(Config {
        bind: bind(),
        mode: Mode::Host,
        key,
    })
    .unwrap();
    sender.shutdown();
    let s = &sender.inner;
    // Represent the completed binding. Its authenticated first packet owns
    // the initial nonce, before any returned heartbeat or audio report.
    let mut packet = [0; wire::MAX_FRAME];
    let len = remote.seal(Kind::Hello, &[], &mut packet).unwrap().len();
    let hello = s.wire.open(&mut packet[..len]).unwrap();
    let peer = Peer {
        addr: bind(),
        epoch: hello.epoch,
    };
    let first_counter = hello.nonce_sequence;
    let mut replay = wire::ReplayWindow::default();
    assert!(replay.accept(first_counter));
    s.set_peer(Some(peer));
    s.stopped.store(false, Ordering::Release);
    sender
        .set_send_codec_preference(SendCodecPreference {
            lc3_bitrate_kbps: PREFERENCE_KBPS,
            lc3_channels: SendChannels::Stereo,
            ..SendCodecPreference::default()
        })
        .unwrap();
    let start = Instant::now();
    let now = Cell::new(Duration::ZERO);
    let windows = impairment
        .iter()
        .map(|&ordinal| {
            let capture_ms = capture_at(ordinal).as_millis();
            capture_ms - 20..=capture_ms + 70
        })
        .collect();
    let mut player = ReplayWorker::new(start, label.to_owned(), windows, true);
    player.callback_phase_ms = options.phase_ms;
    player.preference_edits = options.preference_edits;
    player.tracked_native = options.tracked_native;
    player.callback_limit = options.slot_count * CALLBACKS / SLOTS;
    player.trace_stream = options.trace_stream;
    if !options.progressive_repayment {
        player
            .receiver
            .inner
            .playout
            .disable_learned_repayment_for_test();
    }
    if options.preference != 100 || !options.preference_edits.is_empty() {
        let local = "00".repeat(32);
        let peer = "11".repeat(32);
        let preferences = AudioPreferences::default()
            .edited(AudioPreferenceField::Protection, options.preference, 0)
            .unwrap();
        player
            .receiver
            .configure_audio_preferences(&local, &peer, preferences, true)
            .unwrap();
    }
    if options.fixed_floor {
        player.decoder = playback(start).with_protection_floor(options.preference);
    } else {
        player.decoder.set_protection_preference(options.preference);
    }
    if !options.cadence_only {
        player.decoder.disable_adjacent_native_cadence_for_test();
    }
    let relay = RefCell::new(Relay {
        player,
        impairment,
        held_successors: options.held_successors,
        hold: options.hold,
        trace_stream: options.trace_stream,
        last_test_format: None,
        remote,
        peer,
        ingress: Receiver {
            activity: ReceiveActivity::default(),
            peer: Some(peer),
            pending: None,
            established_retry: None,
            last_seen: start,
            replay,
            first_counter,
            latest_bound_counter: first_counter,
            returns: Default::default(),
            expired_peer: None,
            feedback_counter: first_counter,
            opus: playback(start),
            quality: quality::QualitySample::default(),
        },
        returns: BTreeMap::new(),
        reports: Vec::new(),
        wire_audio: Vec::new(),
        next_ordinal: 1,
        mode,
        pings: 0,
        pongs: Vec::new(),
    });
    let push = |ordinal| {
        let pcm = program_with_cues(ordinal - 1, options.cues);
        let written = sender.push_capture_with::<CHANNELS>(&pcm, || start + now.get(), |_, _| {});
        assert_eq!(written, pcm.len());
    };
    push(1);
    let mut next = 2;
    let outgoing = |kind, body: &[u8]| {
        relay.borrow_mut().outgoing(s, now.get(), kind, body);
        true
    };
    transmit_with_clock(
        s,
        codec::PrimaryEncoder::new().unwrap(),
        |_, kind, body, _| outgoing(kind, body),
        |_, kind, body| outgoing(kind, body),
        || start + now.get(),
        |delay| {
            let capture = capture_at(next);
            let horizon = (now.get() + delay).min(capture);
            let at = relay.borrow_mut().advance(s, start, horizon);
            assert!(at > now.get());
            now.set(at);
            if at == capture {
                if next == options.slot_count + 1 {
                    s.stopped.store(true, Ordering::Release);
                } else {
                    push(next);
                    next += 1;
                }
            }
        },
        true,
    );
    s.set_peer(None);
    let relay = relay.into_inner();
    assert_eq!(relay.next_ordinal, options.slot_count + 1);
    assert_eq!(relay.pings, relay.pongs.len());
    assert!(relay.pongs.len() > 20);
    for field in 0..if matches!(mode, FeedbackMode::FrozenClean) {
        2
    } else {
        0
    } {
        let last_available = relay
            .reports
            .iter()
            .rev()
            .filter(|report| report.sent < capture_at(REPEATED[0]))
            .map(|report| {
                let (loss, error) = report_values(report.measured);
                [loss, error][field]
            })
            .find(|&value| value <= 1000);
        assert_eq!(
            last_available,
            Some(0),
            "the frozen value must match the clean prefix"
        );
    }
    let result = relay.player.finish();
    assert_eq!(
        result.carried_primaries,
        options.slot_count - impairment.len()
    );
    assert_eq!(
        result.carried_repeats,
        relay
            .wire_audio
            .iter()
            .filter(|packet| packet.repeat)
            .count()
    );
    Outcome {
        result,
        reports: relay.reports,
        wire_audio: relay.wire_audio,
        pongs: relay.pongs,
    }
}

impl Outcome {
    fn same_before(&self, other: &Self, before: Duration) {
        let sent = |outcome: &Self| {
            outcome
                .wire_audio
                .partition_point(|packet| packet.at < before)
        };
        assert_eq!(
            self.wire_audio[..sent(self)],
            other.wire_audio[..sent(other)]
        );
        let rendered_samples = self
            .result
            .callback_support
            .iter()
            .enumerate()
            .take_while(|&(index, _)| Duration::from_millis(1 + 4 * index as u64) < before)
            .count()
            * CALLBACK_FRAMES
            * CHANNELS;
        assert!(self.result.output[..rendered_samples] == other.result.output[..rendered_samples]);
    }
}

fn cue_metrics(outcome: &Outcome, slot: usize, cues: &[usize]) -> (bool, usize) {
    let cue = cues.iter().position(|&cue_slot| cue_slot == slot).unwrap();
    let (peaks, halves) = scores_with_cues(&outcome.result, cue, cues);
    let faithful = peaks[0].abs_diff(peaks[1]) <= 3
        && peaks
            .iter()
            .all(|&peak| outcome.result.backs(peak - 8, 2 * FRAMES + 16))
        && halves.into_iter().flatten().all(HalfScore::passes);
    (faithful, peaks[0])
}

// Separate production-default endpoint; the frozen research strict-red oracle is unchanged.
#[test]
#[ignore = "explicit six-arm 60-second qualification; run once with --ignored"]
fn progressive_stream_retires_learned_reserve_after_settlement() {
    const CUES: &[usize] = &[200, 400, 600, 700, 900, 1100, 2900, 2950, 5900, 5950];
    const HEALTHY: &[usize] = &[200, 400, 2900, 2950, 5900, 5950];
    const DROPS: &[usize] = &[600, 700, 900, 1100];
    const TRACKED: &[usize] = &[200, 400, 706, 906, 1106, 2900, 2950, 5900, 5950];
    const UNIT: i128 = crate::ring::RESAMPLE_UNIT as i128;
    let mut failures = Vec::new();
    for phase in [1, 3] {
        let run = |arm, impairment, cadence_only, progressive_repayment| {
            run_with(
                &format!("progressive-stream/{phase}/{arm}"),
                impairment,
                FeedbackMode::Receiver,
                FixtureOptions {
                    tracked_native: TRACKED,
                    slot_count: 6000,
                    trace_stream: true,
                    cadence_only,
                    progressive_repayment,
                    held_successors: 5,
                    hold: Duration::from_millis(52),
                    ..FixtureOptions::standard(CUES, phase, true, 100)
                },
            )
        };
        let clean = run("clean-floor", &[], false, false);
        let cadence = run("cadence-only", DROPS, true, false);
        // No enable hook: exercise both production defaults.
        let candidate = run("production-default", DROPS, true, true);
        cadence.same_before(&candidate, capture_at(DROPS[0]));
        for (arm, outcome) in [
            ("clean-floor", &clean),
            ("cadence-only", &cadence),
            ("production-default", &candidate),
        ] {
            let r = &outcome.result;
            let ([issued, spliced, native], pending) = r.repayment;
            let (fraction, unsettled, progressive) = r.progressive.state;
            let (written, read, queued) = r.fifo_inventory;
            let full_output: usize = r.callback_support.iter().sum();
            eprintln!(
                "progressive-stream/{phase}/{arm} FIFO={:?} output_frames={full_output} issued/splice/native/progressive/pending={:?} fraction={fraction} unsettled={unsettled} state={:?} margin={:?} source={:?} PLC={} misses={} expiry={} discarded={:?}",
                r.fifo_inventory,
                (issued, spliced, native, progressive, pending),
                r.progressive,
                r.final_margin,
                r.next_source,
                r.concealed,
                r.missing,
                r.direct_expiry_discarded,
                r.discarded
            );
            if written != read + queued
                || issued != spliced + native + progressive + pending
                || r.progressive.equation_failures != 0
                || r.progressive.exhaustion != (0, 0)
                || !r
                    .next_source
                    .is_some_and(|(source, _)| written == source as usize * FRAMES + issued)
                || r.discarded != (0, 0)
                || r.direct_expiry_discarded != 0
                || r.debt_saturated
                || r.route_replaced_after_priming
                || r.peak_pcm > 2160
                || r.hold_peaks.0 > 30 * 48
                || r.hold_peaks.2 > 30 * 48
            {
                failures.push((
                    phase,
                    arm,
                    "source/debt conservation, exhaustion or admission",
                ));
            }
            for &cue in HEALTHY {
                let (faithful, marker) = cue_metrics(outcome, cue, CUES);
                eprintln!(
                    "progressive-stream/{phase}/{arm} cue={cue} capture={:?} faithful={faithful} output_marker_frame={marker} callback_at={:?} native={:?}",
                    capture_at(cue),
                    Duration::from_millis(phase + 4 * (marker / CALLBACK_FRAMES) as u64),
                    r.native.get(&cue)
                );
                if !faithful
                    || !r
                        .native
                        .get(&cue)
                        .is_some_and(|n| n.first_fifo_crossing.is_some())
                {
                    failures.push((phase, arm, "healthy native fidelity/source read"));
                }
            }
        }
        let r = &candidate.result;
        let reference = &clean.result;
        let control = &cadence.result;
        let signed_read = |value: &Replay| {
            value.fifo_inventory.1 as i128 * UNIT + value.progressive.clock.0 as i128
        };
        let measured_extra = signed_read(r) - signed_read(control);
        let inherited_nominal = signed_read(control) - signed_read(reference);
        let remaining_nominal = signed_read(r) - 114 * UNIT - signed_read(reference);
        let settled = r.progressive.last_advance;
        eprintln!(
            "progressive-stream/{phase} settlement={settled:?} measured_extra_fixed={measured_extra} expected_extra_fixed={} inherited_nominal_fixed={inherited_nominal} remaining_nominal_fixed={remaining_nominal} clean/cadence/production_clock={:?}/{:?}/{:?} queue_surplus_before={} after={}",
            114 * UNIT,
            reference.progressive.clock,
            control.progressive.clock,
            r.progressive.clock,
            control.fifo_inventory.2 as i128 - reference.fifo_inventory.2 as i128,
            r.fifo_inventory.2 as i128 - reference.fifo_inventory.2 as i128
        );
        if control.repayment != ([114, 0, 0], 114)
            || control.total_pending != 114
            || control.progressive.state != (0, 0, 0)
        {
            failures.push((phase, "cadence-only", "missing observed114-frame control"));
        }
        if r.repayment != ([114, 0, 0], 0)
            || r.total_pending != 0
            || r.progressive.state != (0, 0, 114)
            || settled.is_none()
            || r.progressive.final_playing_route != r.first_backed_route
            || r.progressive.final_playing_route.is_none()
            || r.progressive
                .last_route_blocked
                .zip(settled)
                .is_some_and(|(blocked, end)| blocked > end)
            || r.final_margin != reference.final_margin
            || r.next_source != reference.next_source
            || r.fifo_inventory.0 != control.fifo_inventory.0
            || control.fifo_inventory.2 != r.fifo_inventory.2 + 114
            || measured_extra != 114 * UNIT
            || inherited_nominal != remaining_nominal
            || r.progressive.clock.1 != control.progressive.clock.1
        {
            failures.push((
                phase,
                "production-default",
                "inexact learned retirement or added nominal state",
            ));
        }
        if r.callback_support != control.callback_support
            || r.concealed != control.concealed
            || r.missing != control.missing
        {
            failures.push((
                phase,
                "production-default",
                "changed callback shortage/PLC/deadline miss",
            ));
        }
        let mut post_settlement_cues = 0;
        for &cue in CUES {
            let old = cue_metrics(&cadence, cue, CUES);
            let new = cue_metrics(&candidate, cue, CUES);
            if old.0 && !new.0 {
                failures.push((
                    phase,
                    "production-default",
                    "existing cue fidelity regression",
                ));
            }
            if matches!(cue, 2900 | 2950 | 5900 | 5950) {
                let expected = cue_metrics(&clean, cue, CUES);
                let after_settlement = settled.is_some_and(|at| capture_at(cue) > at);
                eprintln!(
                    "progressive-stream/{phase} cue={cue} post_settlement={after_settlement} cadence_delta={} repayment_delta={}",
                    old.1 as i64 - expected.1 as i64,
                    new.1 as i64 - expected.1 as i64
                );
                if old.1 as i64 - expected.1 as i64 != 114 {
                    failures.push((
                        phase,
                        "cadence-only",
                        "physical control cue no longer114 frames",
                    ));
                }
                if after_settlement {
                    post_settlement_cues += 1;
                    let actual = candidate.result.native.get(&cue).unwrap();
                    let expected_native = clean.result.native.get(&cue).unwrap();
                    if new.1 != expected.1
                        || actual.arrival != expected_native.arrival
                        || actual.due != expected_native.due
                        || actual.commit != expected_native.commit
                        || actual.first_fifo_crossing != expected_native.first_fifo_crossing
                    {
                        failures.push((
                            phase,
                            "production-default",
                            "post-settlement healthy source position",
                        ));
                    }
                }
            }
        }
        if post_settlement_cues < 2 {
            failures.push((
                phase,
                "production-default",
                "insufficient post-settlement endpoint",
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "production post-settlement qualification failed: {failures:?}"
    );
}
