use super::*;
use crate::{OpusSignal, SendChannels};

fn packets() -> Vec<Vec<u8>> {
    encode_packets(0)
}

fn encode_packets(loss_percent: i32) -> Vec<Vec<u8>> {
    let mut encoder = Encoder::new().unwrap();
    encoder
        .configure_input(SendChannels::Stereo, OpusSignal::Music)
        .unwrap();
    let rate = Rate {
        bitrate: 96_000,
        loss_percent,
    };
    let frames = FRAME_SAMPLES / CHANNELS;
    (0..6)
        .map(|sequence| {
            let pcm: [i16; FRAME_SAMPLES] = std::array::from_fn(|i| {
                let frame = sequence * frames + i / CHANNELS;
                let channel = i % CHANNELS;
                let hz = [397.0, 971.0][channel];
                let phase = frame as f64 * hz * std::f64::consts::TAU / f64::from(SAMPLE_RATE);
                let attack = if channel == sequence % CHANNELS && i / CHANNELS < 7 {
                    12_000
                } else {
                    0
                };
                (phase.sin() * 9000.0) as i16 + attack
            });
            let mut bytes = [0; MAX_PACKET];
            let len = encoder.encode(&pcm, rate, &mut bytes).unwrap();
            assert!(Decoder::valid_repeat_packet(&bytes[..len]));
            assert_eq!(PrimaryFormat::Opus.slots(&bytes[..len]), Some(1));
            assert_ne!(bytes[0] & 4, 0, "fixture must retain both encoded channels");
            let mut body =
                typed_header(sequence as u64, true, 1, PrimaryFormat::Opus, false).to_vec();
            body.extend_from_slice(&bytes[..len]);
            body
        })
        .collect()
}

fn make_playback(start: Instant) -> Playback {
    let mut playback = Playback::new(PrimaryDecoder::new().unwrap(), start);
    // The virtual output below uses route 0, matching drain_tagged.
    playback.set_measured_hold_route(0);
    playback
}

fn render(playback: &mut Playback, due: Instant) -> (Vec<i16>, bool, Option<AudioTag>) {
    let mut output = None;
    playback.drain_tagged(
        due,
        || (),
        |(), pcm, concealed, _, tag| {
            assert!(output.replace((pcm.to_vec(), concealed, tag)).is_none());
        },
    );
    output.expect("one source rendered at its decision")
}

fn native(playback: &mut Playback, body: &[u8], at: Instant, tag: Option<AudioTag>) {
    assert_eq!(
        playback.ingest_tagged(body, at, tag),
        Arrival::Accepted { signal: true }
    );
}

fn warm(playback: &mut Playback, packets: &[Vec<u8>], start: Instant) {
    for (sequence, body) in packets[..2].iter().enumerate() {
        native(playback, body, start + FRAME_TIME * sequence as u32, None);
        let (source, due) = playback.source_deadline_for_test().unwrap();
        assert_eq!(source, sequence as u64);
        assert!(!render(playback, due).1);
    }
}

#[cfg(feature = "audio-latency")]
fn source_tag() -> Option<AudioTag> {
    Some(AudioTag {
        frame: 29,
        timing: crate::latency::CaptureTiming {
            time_ns: 15_000_000,
            uncertainty_ns: 3,
        },
    })
}

#[cfg(not(feature = "audio-latency"))]
fn source_tag() -> Option<AudioTag> {
    None
}

#[test]
fn opus_repeat_after_plc_matches_stereo_pcm_and_next_native_predictor() {
    let packets = packets();
    let start = Instant::now();
    let mut direct = make_playback(start);
    let mut repaired = make_playback(start);
    for playback in [&mut direct, &mut repaired] {
        warm(playback, &packets, start);
        let (source, due) = playback.source_deadline_for_test().unwrap();
        assert_eq!(source, 2);
        assert!(render(playback, due).1);
    }
    let (source, due) = repaired.source_deadline_for_test().unwrap();
    assert_eq!(source, 3);
    assert_eq!(direct.source_deadline_for_test(), Some((source, due)));
    let original_at = due - JITTER_HOLD;
    let copy_at = original_at + Duration::from_millis(3);
    native(&mut direct, &packets[3], original_at, source_tag());
    assert_eq!(
        repaired.ingest_repeat(&packets[3], copy_at, source_tag()),
        Arrival::Repeat
    );
    assert_eq!(
        repaired.ingest_repeat(&packets[3], copy_at, source_tag()),
        Arrival::Ignored
    );
    assert!(repaired.blocks.is_empty());
    assert_eq!(repaired.highest_received, Some(1));
    assert_eq!(repaired.source_deadline_for_test(), Some((source, due)));
    let played = render(&mut repaired, due);
    assert_eq!(played, render(&mut direct, due));
    assert!(
        played
            .0
            .chunks_exact(CHANNELS)
            .any(|frame| frame[0] != frame[1])
    );
    assert_eq!(played.2, source_tag());
    assert_eq!(
        repaired.source_deadline_for_test(),
        direct.source_deadline_for_test()
    );
    assert!(repaired.hold_recovery.near_deadline_repair.is_none());
    assert_eq!(
        repaired.decode_evidence.repeat_frames,
        (FRAME_SAMPLES / CHANNELS) as u64
    );
    assert_eq!(
        repaired.decode_evidence.original_frames,
        (FRAME_SAMPLES / CHANNELS * 2) as u64
    );

    // The late original credits raw transport without redecoding the source.
    let good = repaired.good;
    assert_eq!(
        repaired.ingest_tagged(&packets[3], due + Duration::from_millis(1), source_tag()),
        Arrival::Ignored,
    );
    assert_eq!(repaired.good, good + 1);
    assert_eq!(
        repaired.ingest_repeat(&packets[3], due + Duration::from_millis(2), source_tag()),
        Arrival::Ignored
    );
    let (source, due) = repaired.source_deadline_for_test().unwrap();
    assert_eq!(source, 4);
    let mut oracle = PrimaryDecoder::new().unwrap();
    let mut expected = [0; FRAME_SAMPLES];
    for packet in &packets[..2] {
        assert_eq!(
            oracle.decode_original(PrimaryFormat::Opus, &packet[HEADER..], &mut expected),
            1
        );
    }
    oracle.decode_plc(&mut expected);
    for packet in &packets[3..=4] {
        assert_eq!(
            oracle.decode_original(PrimaryFormat::Opus, &packet[HEADER..], &mut expected),
            1
        );
    }
    for playback in [&mut direct, &mut repaired] {
        native(playback, &packets[4], due - JITTER_HOLD, None);
        assert_eq!(render(playback, due).0, expected);
    }
}

#[test]
fn native_priority_survives_both_arrival_orders_and_conflicting_repeats() {
    let packets = packets();
    let start = Instant::now();
    for copy_first in [false, true] {
        let mut baseline = make_playback(start);
        let mut playback = make_playback(start);
        warm(&mut baseline, &packets, start);
        warm(&mut playback, &packets, start);
        let (_, due) = playback.source_deadline_for_test().unwrap();
        let at = due - JITTER_HOLD;
        let mut different = packets[3].clone();
        different[..HEADER].copy_from_slice(&packets[2][..HEADER]);
        if copy_first {
            assert_eq!(
                playback.ingest_repeat(&different, at, None),
                Arrival::Repeat
            );
            assert_eq!(
                playback.ingest_repeat(&packets[2], at, None),
                Arrival::Ignored
            );
        }
        native(&mut playback, &packets[2], at, None);
        native(&mut baseline, &packets[2], at, None);
        if !copy_first {
            assert_eq!(
                playback.ingest_repeat(&different, at, None),
                Arrival::Ignored
            );
        }
        assert_eq!(render(&mut playback, due), render(&mut baseline, due));
        assert_eq!(
            playback.source_deadline_for_test(),
            baseline.source_deadline_for_test()
        );
        assert_eq!(playback.decode_evidence.repeat_frames, 0);
        assert!(playback.opus_repeat_decoder.is_none());
    }
}

#[test]
fn opus_repeat_cannot_open_cold_or_retired_source_or_bypass_the_cutoff() {
    let packets = packets();
    let start = Instant::now();
    let mut playback = make_playback(start);
    assert_eq!(
        playback.ingest_repeat(&packets[0], start, None),
        Arrival::Ignored
    );
    assert!(playback.next.is_none());
    warm(&mut playback, &packets, start);
    let (source, due) = playback.source_deadline_for_test().unwrap();
    assert_eq!(source, 2);
    let before = due - Duration::from_millis(1);
    let after = due + Duration::from_millis(1);
    let mut outside = packets[3].clone();
    outside[..HEADER].copy_from_slice(&typed_header(
        source + MAX_REORDER,
        true,
        1,
        PrimaryFormat::Opus,
        false,
    ));
    assert_eq!(
        playback.ingest_repeat(&outside, before, None),
        Arrival::Ignored
    );
    assert_eq!(
        playback.ingest_repeat(&packets[2], after, None),
        Arrival::Ignored
    );
    // TOC duration alone would accept this missing padding length.
    let invalid = [&packets[2][..HEADER], &[0xf3, 0x41]].concat();
    assert_eq!(
        playback.ingest_repeat(&invalid, before, None),
        Arrival::Ignored
    );
    assert_eq!(
        playback.ingest_repeat(&packets[2], before, None),
        Arrival::Repeat
    );
    playback.set_measured_hold_route(1);
    assert_eq!(
        playback.ingest_repeat(&packets[2], before, None),
        Arrival::Ignored
    );
    assert_eq!(playback.source_deadline_for_test(), Some((source, due)));
    assert!(render(&mut playback, due).1);
    assert!(playback.opus_repeat_decoder.is_none());
}

#[test]
fn failed_opus_repeat_decode_leaves_live_plc_and_return_identical() {
    let packets = packets();
    let mut reference = PrimaryDecoder::new().unwrap();
    let mut decoder = PrimaryDecoder::new().unwrap();
    let mut pcm = [0; FRAME_SAMPLES];
    let mut expected = [0; FRAME_SAMPLES];
    for packet in &packets[..2] {
        let bytes = &packet[HEADER..];
        assert_eq!(
            reference.decode_original(PrimaryFormat::Opus, bytes, &mut expected),
            1
        );
        assert_eq!(
            decoder.decode_original(PrimaryFormat::Opus, bytes, &mut pcm),
            1
        );
    }
    let mut scratch = None;
    assert!(!decoder.decode_opus_repeat(&mut scratch, &[0xf3, 0x41], &mut pcm));
    assert!(scratch.is_some());
    decoder.decode_plc(&mut pcm);
    reference.decode_plc(&mut expected);
    assert_eq!(pcm, expected);
    let next = &packets[3][HEADER..];
    assert_eq!(
        reference.decode_original(PrimaryFormat::Opus, next, &mut expected),
        1
    );
    assert_eq!(
        decoder.decode_original(PrimaryFormat::Opus, next, &mut pcm),
        1
    );
    assert_eq!(pcm, expected);
}

#[test]
fn buffered_opus_repeat_waits_through_two_ordinary_source_decisions() {
    let packets = packets();
    let start = Instant::now();
    let mut baseline = make_playback(start).with_protection_floor(100);
    let mut repaired = make_playback(start).with_protection_floor(100);
    for playback in [&mut baseline, &mut repaired] {
        assert_eq!(playback.hold(), Duration::from_millis(36));
        for (sequence, packet) in packets[..4].iter().enumerate() {
            native(playback, packet, start + FRAME_TIME * sequence as u32, None);
        }
        assert!(!render(playback, start + Duration::from_millis(36)).1);
    }
    native(
        &mut baseline,
        &packets[4],
        start + FRAME_TIME * 4,
        source_tag(),
    );
    for playback in [&mut baseline, &mut repaired] {
        assert!(!render(playback, start + Duration::from_millis(46)).1);
    }
    let copy_at = start + FRAME_TIME * 4 + Duration::from_millis(7);
    let (source, due) = repaired.source_deadline_for_test().unwrap();
    assert_eq!(source, 2);
    assert_eq!(repaired.highest_received, Some(3));
    assert_eq!(
        repaired.ingest_repeat(&packets[4], copy_at, source_tag()),
        Arrival::Repeat
    );
    assert_eq!(repaired.source_deadline_for_test(), Some((source, due)));
    assert_eq!(repaired.highest_received, Some(3));
    assert_eq!(repaired.blocks.len(), 2);
    for sequence in 2..=4 {
        let (actual, due) = repaired.source_deadline_for_test().unwrap();
        assert_eq!(actual, sequence);
        assert_eq!(baseline.source_deadline_for_test(), Some((actual, due)));
        assert_eq!(render(&mut repaired, due), render(&mut baseline, due));
    }
    assert_eq!(
        repaired.decode_evidence.repeat_frames,
        (FRAME_SAMPLES / CHANNELS) as u64
    );
    assert_eq!(repaired.hold(), Duration::from_millis(36));
    assert_eq!(
        repaired.source_deadline_for_test(),
        baseline.source_deadline_for_test()
    );
}

#[test]
fn opus_repeat_window_matches_the_native_disorder_boundary() {
    let packets = packets();
    let start = Instant::now();
    let mut playback = make_playback(start);
    warm(&mut playback, &packets, start);
    let (next, due) = playback.source_deadline_for_test().unwrap();
    let make_packet = |sequence| {
        let mut packet = packets[2].clone();
        packet[..HEADER].copy_from_slice(&typed_header(
            sequence,
            true,
            1,
            PrimaryFormat::Opus,
            false,
        ));
        packet
    };
    let at = due - Duration::from_millis(1);
    let edge = next + MAX_REORDER - 1;
    let reanchor = next + MAX_REORDER;
    assert_eq!(
        playback.ingest_repeat(&make_packet(edge), at, None),
        Arrival::Repeat
    );
    assert_eq!(
        playback.ingest_repeat(&make_packet(reanchor), at, None),
        Arrival::Ignored
    );
    assert_eq!(playback.source_deadline_for_test(), Some((next, due)));
    assert_eq!(playback.highest_received, Some(next - 1));
    assert!(playback.blocks.is_empty());
    assert!(std::mem::size_of_val(&playback.opus_repeats) < 4096);
    native(&mut playback, &make_packet(reanchor), at, None);
    assert!(playback.opus_repeats.iter().all(Option::is_none));
    assert_eq!(playback.next, Some(reanchor));
}

#[test]
fn future_candidate_is_rechecked_against_its_own_cutoff() {
    let packets = packets();
    let start = Instant::now();
    let mut playback = make_playback(start);
    warm(&mut playback, &packets, start);
    let (source, due) = playback.source_deadline_for_test().unwrap();
    assert_eq!(source, 2);
    let now = due + FRAME_TIME + Duration::from_millis(1);
    assert_eq!(
        playback.ingest_repeat(&packets[3], now, None),
        Arrival::Repeat
    );
    let mut outputs = 0;
    playback.drain(now, |_, concealed| {
        assert!(concealed);
        outputs += 1;
    });
    assert_eq!(outputs, 2);
    assert_eq!(playback.decode_evidence.repeat_frames, 0);
    assert!(playback.opus_repeat_decoder.is_none());
}

#[test]
fn exact_copy_precedes_real_bundled_fec_without_becoming_a_fec_carrier() {
    let packets = encode_packets(25);
    let start = Instant::now();
    let mut reference = make_playback(start);
    let mut copied = make_playback(start);
    let mut fec = make_playback(start);
    let mut later_copy_only = make_playback(start);
    for playback in [&mut reference, &mut copied, &mut fec, &mut later_copy_only] {
        warm(playback, &packets, start);
    }
    let (source, due) = fec.source_deadline_for_test().unwrap();
    assert_eq!(source, 2);
    let original_at = due - JITTER_HOLD;
    let successor_at = due - Duration::from_millis(1);
    assert_eq!(Decoder::packet_lbrr(&packets[3][HEADER..]), 1);
    assert_eq!(
        later_copy_only.ingest_repeat(&packets[3], successor_at, None),
        Arrival::Repeat
    );
    assert!(later_copy_only.blocks.is_empty());
    native(&mut reference, &packets[2], original_at, None);
    assert_eq!(
        copied.ingest_repeat(&packets[2], original_at + Duration::from_millis(3), None),
        Arrival::Repeat,
    );
    for playback in [&mut reference, &mut copied, &mut fec] {
        native(playback, &packets[3], successor_at, None);
    }
    assert_eq!(render(&mut reference, due), render(&mut copied, due));
    render(&mut fec, due);
    assert!(
        fec.decode_evidence.fec_frames > 0,
        "fixture must exercise real LBRR"
    );
    assert_eq!(fec.decode_evidence.repeat_frames, 0);
    assert_eq!(
        copied.decode_evidence.repeat_frames,
        (FRAME_SAMPLES / CHANNELS) as u64
    );
    assert!(render(&mut later_copy_only, due).1);
    assert_eq!(later_copy_only.decode_evidence.fec_frames, 0);
    let (first, due) = later_copy_only.source_deadline_for_test().unwrap();
    assert_eq!(first, 3);
    assert!(!render(&mut later_copy_only, due).1);
}

const SLOT_FRAMES: usize = FRAME_SAMPLES / CHANNELS;
const CALLBACK_FRAMES: usize = 192;

#[derive(PartialEq, Eq)]
struct RetryCallback {
    at: Instant,
    read: usize,
    write: usize,
    pcm: [i16; CALLBACK_FRAMES * CHANNELS],
}

struct RetryCommit {
    start: usize,
    pcm: Vec<i16>,
    concealed: bool,
    tag: Option<AudioTag>,
}

struct RetryPlayback {
    playback: Playback,
    playout: crate::playout::Playout,
    fifo: crate::SampleRing,
    last_event: Instant,
    callbacks: Vec<RetryCallback>,
}

impl RetryPlayback {
    fn new(start: Instant, packets: &[Vec<u8>], phase: Duration, native_head: bool) -> Self {
        let speaker = Self::with_protection(start, packets, phase, native_head, 100);
        assert_eq!(speaker.playback.hold(), Duration::from_millis(36));
        speaker
    }

    fn with_protection(
        start: Instant,
        packets: &[Vec<u8>],
        phase: Duration,
        native_head: bool,
        protection: u8,
    ) -> Self {
        let mut speaker = Self {
            playback: Playback::new(PrimaryDecoder::new().unwrap(), start)
                .with_protection_floor(protection),
            playout: crate::playout::Playout::new(),
            fifo: crate::SampleRing::new(crate::playout::BUFFER_SAMPLES),
            last_event: start,
            callbacks: Vec::new(),
        };
        // Model prior PCM already owned by this route. The same prefix in
        // each arm lets two real pulls qualify the route before a callback
        // pause leaves the write ceiling too full for another whole source.
        let prefix = [0; 1_200 * CHANNELS];
        assert_eq!(speaker.fifo.push(&prefix), prefix.len());
        let mut receive = |sequence: usize| {
            let at = start + FRAME_TIME * sequence as u32;
            assert_eq!(
                speaker.ingest(&packets[sequence], at, false, None),
                Arrival::Accepted { signal: true },
            );
        };
        receive(0);
        receive(1);
        if native_head {
            receive(2);
        }
        receive(3);

        let first_due = start + speaker.playback.hold();
        assert_eq!(speaker.playback.source_deadline_for_test(), Some((0, first_due)));
        assert!(!speaker.poll(first_due).unwrap().concealed);
        speaker.callback(first_due + phase);
        speaker.callback(first_due + phase + Duration::from_millis(4));
        assert!(!speaker.poll(first_due + FRAME_TIME).unwrap().concealed);
        let capacity = speaker.capacity();
        assert_eq!(capacity.playing_route, Some(speaker.playout.recovery_epoch()));
        assert_eq!(capacity.stable_callback, Some((speaker.playout.device_generation(), CALLBACK_FRAMES)));
        assert_eq!(speaker.playback.effective_target_extra(), speaker.playback.applied_extra);
        assert!(speaker.playback.can_repeat_opus());
        let evidence = speaker.playback.take_decode_evidence();
        assert_eq!(evidence.original_frames, 2 * SLOT_FRAMES as u64);
        assert_eq!(evidence.plc_frames, 0);
        speaker
    }

    fn advance(&mut self, at: Instant) {
        assert!(at >= self.last_event);
        self.last_event = at;
    }

    fn capacity(&self) -> OutputCapacity {
        let epoch = self.playout.recovery_epoch();
        OutputCapacity {
            playing_route: self.playout.playing_route(),
            callback_frames: self.playout.device_callback_frames(),
            stable_callback: self.playout.stable_callback(),
            staging_advance: self.playout.buffered_staging_advance(epoch),
            ..crate::output_capacity(&self.fifo, 0)
        }
    }

    fn ingest(&mut self, body: &[u8], at: Instant, repeat: bool, tag: Option<AudioTag>) -> Arrival {
        self.advance(at);
        let capacity = self.capacity();
        self.playback.ingest_record(body, at, tag, repeat, Some(capacity))
    }

    fn poll(&mut self, at: Instant) -> Option<RetryCommit> {
        self.advance(at);
        let capacity = self.capacity();
        let playout = &self.playout;
        let fifo = &self.fifo;
        let route = playout.recovery_epoch();
        let mut published = None;
        self.playback.drain_to_route_budget(
            at,
            None,
            1,
            || (route, capacity),
            |_, _, _| 0,
            |route, pcm, concealed, recovery, tag, state| {
                assert_eq!(recovery, 0);
                assert_eq!(pcm.len(), FRAME_SAMPLES);
                let start = fifo.write_cursor();
                assert_eq!(fifo.push(pcm), pcm.len());
                playout.set_buffered_source(route, state.buffered);
                if state.interrupts_clean_playback {
                    playout.interrupt_buffered_qualification();
                }
                published = Some(RetryCommit { start, pcm: pcm.to_vec(), concealed, tag });
                Some(route)
            },
        );
        published
    }

    fn callback(&mut self, at: Instant) {
        self.advance(at);
        let mut pcm = [0; CALLBACK_FRAMES * CHANNELS];
        let generation = self.playout.device_generation();
        let rendered = self.playout.render(&self.fifo, &mut pcm, crate::PLAYOUT_TARGET_FRAMES);
        self.playout.finish_device_buffer(&mut pcm, &rendered, generation);
        assert_eq!(rendered.samples, pcm.len());
        assert_eq!(rendered.dropped_frames, 0);
        assert!(!rendered.underrun);
        self.callbacks.push(RetryCallback {
            at,
            read: self.fifo.read_cursor(),
            write: self.fifo.write_cursor(),
            pcm,
        });
    }

    fn retry(&mut self, at: Instant, due: Instant) {
        assert_eq!(self.playback.source_deadline_for_test(), Some((2, due)));
        assert!(self.playback.schedule.protection.is_none());
        let capacity = self.capacity();
        assert!(capacity.writable_frames >= SLOT_FRAMES);
        assert!(capacity.route_frames + SLOT_FRAMES > OUTPUT_CEILING);
        let cursors = (self.fifo.read_cursor(), self.fifo.write_cursor());
        assert!(self.poll(at).is_none());
        assert_eq!((self.fifo.read_cursor(), self.fifo.write_cursor()), cursors);
        assert_eq!(self.playback.source_deadline_for_test(), Some((2, due)));
        assert!(self.playback.schedule.waiting_for_output);
        assert_eq!(self.playback.next_wake(), Some(at + crate::ACTIVE_RECEIVE_WAIT));
    }

    fn release(&mut self, at: Instant, due: Instant) -> RetryCommit {
        self.callback(at);
        assert!(self.capacity().route_frames + SLOT_FRAMES <= OUTPUT_CEILING);
        assert_eq!(self.playback.source_deadline_for_test(), Some((2, due)));
        let head = self.poll(at).unwrap();
        assert_eq!(self.fifo.write_cursor(), head.start + FRAME_SAMPLES);
        assert_eq!(self.playback.next, Some(3));
        head
    }

    fn finish_successor(&mut self, settled: Instant) -> RetryCommit {
        for ms in [4, 8] {
            self.callback(settled + Duration::from_millis(ms));
        }
        assert_eq!(self.playback.source_deadline_for_test(), Some((3, settled + FRAME_TIME)));
        let successor = self.poll(settled + FRAME_TIME).unwrap();
        assert!(!successor.concealed);
        // After the final source decision, keep reading until the callbacks
        // have crossed the head and entered its committed successor.
        for ms in (12..=48).step_by(4) {
            self.callback(settled + Duration::from_millis(ms));
        }
        assert!(self.fifo.read_cursor() > successor.start);
        successor
    }

    fn successor_expiry(&self) -> Instant {
        self.playback.blocks.iter().find(|block| block.sequence == 3).unwrap().expires
    }
}

fn copy_during_capacity_retry(callback_phase_ms: u64) {
    let phase = Duration::from_millis(callback_phase_ms);
    copy_on_retry_schedule(phase, Duration::from_micros(500), phase);
}

fn copy_on_retry_schedule(warm_phase: Duration, arrival_delay: Duration, ready_delay: Duration) {
    let packets = packets();
    assert_eq!(Decoder::packet_lbrr(&packets[3][HEADER..]), 0);
    let start = Instant::now();
    let due = start + Duration::from_millis(56);
    let mut plc = RetryPlayback::new(start, &packets, warm_phase, false);
    let mut copy = RetryPlayback::new(start, &packets, warm_phase, false);
    let mut native = RetryPlayback::new(start, &packets, warm_phase, true);
    let mut late_native = RetryPlayback::new(start, &packets, warm_phase, false);
    let mut poll_delay = Duration::ZERO;
    while poll_delay <= arrival_delay {
        for speaker in [&mut plc, &mut copy, &mut native, &mut late_native] {
            speaker.retry(due + poll_delay, due);
        }
        poll_delay += crate::ACTIVE_RECEIVE_WAIT;
    }

    let successor_expiry = copy.successor_expiry();
    let wake = copy.playback.next_wake();
    let received = due + arrival_delay;
    let arrival = copy.ingest(&packets[2], received, true, None);
    assert_eq!(copy.playback.next_wake(), wake);
    assert_eq!(copy.successor_expiry(), successor_expiry);
    late_native.ingest(&packets[2], received, true, None);
    assert_eq!(
        late_native.ingest(&packets[2], received + Duration::from_micros(250), false, None),
        Arrival::Accepted { signal: true },
    );

    while poll_delay < ready_delay {
        for speaker in [&mut plc, &mut copy, &mut native, &mut late_native] {
            speaker.retry(due + poll_delay, due);
        }
        poll_delay += crate::ACTIVE_RECEIVE_WAIT;
    }
    let settle = due + ready_delay;
    let plc_head = plc.release(settle, due);
    let copy_head = copy.release(settle, due);
    assert_eq!(copy.ingest(&packets[2], settle, true, None), Arrival::Ignored);
    let native_head = native.release(settle, due);
    let late_native_head = late_native.release(settle, due);
    assert!(plc_head.concealed && !native_head.concealed);
    assert!(!late_native_head.concealed);
    assert!(late_native_head.pcm == native_head.pcm);
    assert_eq!(late_native.playback.take_decode_evidence().repeat_frames, 0);
    assert_eq!(copy_head.start, native_head.start);
    assert_eq!(plc_head.start, native_head.start);
    assert_eq!(copy.successor_expiry(), successor_expiry);
    assert_eq!(copy.playback.highest_received, plc.playback.highest_received);
    let plc_successor = plc.finish_successor(settle);
    let copy_successor = copy.finish_successor(settle);
    let native_successor = native.finish_successor(settle);
    assert_eq!(copy_successor.start, native_successor.start);
    assert_eq!(plc_successor.start, native_successor.start);
    assert_eq!(copy.playback.source_deadline_for_test(), native.playback.source_deadline_for_test());
    assert_eq!(plc.playback.source_deadline_for_test(), native.playback.source_deadline_for_test());
    for (actual, expected) in copy.callbacks.iter().zip(&native.callbacks) {
        assert_eq!((actual.at, actual.read, actual.write), (expected.at, expected.read, expected.write));
    }

    let plc_evidence = plc.playback.take_decode_evidence();
    assert_eq!((plc_evidence.repeat_frames, plc_evidence.plc_frames), (0, SLOT_FRAMES as u64));
    assert_eq!(plc_evidence.deadline_misses.slots, 1);
    let evidence = copy.playback.take_decode_evidence();
    // On ec81 the late arrival is ignored and this arm also plays one PLC
    // block. Keep the nominal decision and the actual ingress time.
    assert_eq!(
        (evidence.repeat_frames, evidence.repair_after_deadline_frames, evidence.plc_frames),
        (SLOT_FRAMES as u64, SLOT_FRAMES as u64, 0),
        "late exact-copy arrival: {arrival:?}",
    );
    assert_eq!(arrival, Arrival::Repeat);
    assert_eq!(evidence.deadline_misses.slots, 1);
    assert_eq!(evidence.fec_frames, SLOT_FRAMES as u64);
    assert_eq!(evidence.original_frames, SLOT_FRAMES as u64);
    assert_eq!((evidence.direct_expiry_discarded_slots, evidence.reorder_discarded_slots), (0, 0));
    assert!(!copy_head.concealed);
    assert!(copy_head.pcm == native_head.pcm);
    assert!(copy_successor.pcm == native_successor.pcm);
    assert!(copy.callbacks == native.callbacks);
}

#[test]
fn opus_copy_during_existing_capacity_retry_phase_1_ms() {
    copy_during_capacity_retry(1);
}

#[test]
fn opus_copy_during_existing_capacity_retry_phase_3_ms() {
    copy_during_capacity_retry(3);
}

#[test]
fn opus_copy_received_before_first_retry_wake_survives_until_ready_at_5_ms() {
    copy_during_capacity_retry(5);
}

#[test]
fn opus_copy_at_8_ms_during_existing_capacity_stall_matches_native_at_12_ms() {
    copy_on_retry_schedule(Duration::from_millis(1), Duration::from_millis(8), Duration::from_millis(12));
}

#[test]
fn opus_capacity_retry_protects_earlier_receipts_across_subsequent_polls() {
    let packets = packets();
    let start = Instant::now();
    let due = start + Duration::from_millis(56);
    let phase = Duration::from_millis(1);
    let mut on_time = RetryPlayback::new(start, &packets, phase, false);
    let mut early_late = RetryPlayback::new(start, &packets, phase, false);
    let mut extended = RetryPlayback::new(start, &packets, phase, false);
    let mut withdrawn = RetryPlayback::new(start, &packets, phase, false);
    assert_eq!(on_time.ingest(&packets[2], due - phase, true, None), Arrival::Repeat);
    for speaker in [&mut on_time, &mut early_late, &mut extended, &mut withdrawn] {
        speaker.retry(due, due);
    }
    let received = due + crate::ACTIVE_RECEIVE_WAIT;
    assert_eq!(early_late.ingest(&packets[2], received, true, None), Arrival::Repeat);
    assert_eq!(withdrawn.ingest(&packets[2], received, true, None), Arrival::Repeat);
    withdrawn.playback.set_protection_preference(0);
    withdrawn.playback.set_protection_preference(100);
    let cutoff = due + crate::ACTIVE_RECEIVE_WAIT;
    for speaker in [&mut on_time, &mut early_late, &mut extended, &mut withdrawn] {
        speaker.retry(cutoff, due);
    }
    assert_eq!(extended.ingest(&packets[2], cutoff + Duration::from_nanos(1), true, None), Arrival::Repeat);
    let mut different = packets[3].clone();
    different[..HEADER].copy_from_slice(&packets[2][..HEADER]);
    assert_eq!(early_late.ingest(&different, cutoff + Duration::from_nanos(1), true, None), Arrival::Ignored);
    assert_eq!(on_time.ingest(&different, cutoff + Duration::from_nanos(1), true, None), Arrival::Ignored);
    #[cfg(feature = "audio-latency")]
    assert_eq!(early_late.ingest(&packets[2], cutoff + Duration::from_nanos(2), true, source_tag()), Arrival::Ignored);
    assert_eq!(early_late.playback.schedule.opus_retry.unwrap().received, Some(received));
    let settle = cutoff + phase;
    assert!(!on_time.release(settle, due).concealed);
    assert!(!early_late.release(settle, due).concealed);
    assert!(!extended.release(settle, due).concealed);
    assert!(withdrawn.release(settle, due).concealed);
    for speaker in [&on_time, &early_late, &extended, &withdrawn] {
        assert_eq!(speaker.playback.source_deadline_for_test(), Some((3, settle + FRAME_TIME)));
    }
    let evidence = on_time.playback.take_decode_evidence();
    assert_eq!((evidence.repeat_frames, evidence.repair_after_deadline_frames), (SLOT_FRAMES as u64, 0));
}

#[test]
fn opus_capacity_retry_keeps_nominal_and_late_copy_conflicts_separate() {
    let packets = packets();
    let mut different = packets[3].clone();
    different[..HEADER].copy_from_slice(&packets[2][..HEADER]);
    assert_ne!(&different[HEADER..], &packets[2][HEADER..]);
    let start = Instant::now();
    let due = start + Duration::from_millis(56);
    let phase = Duration::from_millis(1);
    let mut native = RetryPlayback::new(start, &packets, phase, true);
    let mut on_time = RetryPlayback::new(start, &packets, phase, false);
    let mut poisoned = RetryPlayback::new(start, &packets, phase, false);
    let mut late = RetryPlayback::new(start, &packets, phase, false);
    for speaker in [&mut on_time, &mut poisoned] {
        assert_eq!(speaker.ingest(&packets[2], due - phase, true, source_tag()), Arrival::Repeat);
    }
    assert_eq!(poisoned.ingest(&different, due - phase, true, source_tag()), Arrival::Ignored);
    for speaker in [&mut native, &mut on_time, &mut poisoned, &mut late] {
        speaker.retry(due, due);
    }
    let first_late = due + Duration::from_micros(500);
    assert_eq!(poisoned.ingest(&packets[2], first_late, true, source_tag()), Arrival::Ignored);
    assert_eq!(on_time.ingest(&different, first_late, true, source_tag()), Arrival::Ignored);
    #[cfg(feature = "audio-latency")]
    {
        let changed_tag = source_tag().map(|mut tag| {
            tag.frame += 1;
            tag
        });
        assert_eq!(on_time.ingest(&packets[2], first_late, true, changed_tag), Arrival::Ignored);
    }
    late.ingest(&packets[2], first_late, true, source_tag());
    assert_eq!(
        late.ingest(&different, due + Duration::from_micros(750), true, source_tag()),
        Arrival::Ignored,
    );

    let settle = due + phase;
    let native_pcm = native.release(settle, due).pcm;
    let selected = on_time.release(settle, due);
    assert!(!selected.concealed);
    assert!(selected.pcm == native_pcm);
    assert_eq!(selected.tag, source_tag());
    assert!(poisoned.release(settle, due).concealed);
    assert!(late.release(settle, due).concealed);
}

#[test]
fn opus_capacity_retry_is_invalidated_by_continuity_route_or_policy_change() {
    let packets = packets();
    let start = Instant::now();
    let due = start + Duration::from_millis(56);
    let phase = Duration::from_millis(1);
    let mut reset = RetryPlayback::new(start, &packets, phase, false);
    let mut policy = RetryPlayback::new(start, &packets, phase, false);
    let mut retired = RetryPlayback::new(start, &packets, phase, false);
    for speaker in [&mut reset, &mut policy, &mut retired] {
        speaker.retry(due, due);
    }

    // Recreate the same numeric source/deadline/route after a local reset.
    // Restore only a warm predictor and normal eligibility, so cold-start
    // gating cannot hide a stale capacity decision in this control.
    let route = reset.playout.recovery_epoch();
    reset.playback.restart_decode(2, due);
    assert!(policy.playback.decoder.copy_quiet_state_to(&mut reset.playback.decoder));
    reset.playback.set_measured_hold_route(route);
    reset.playback.fade_in = false;
    reset.playback.opus_repeat_ready = true;

    policy.playback.set_protection_preference(0);
    policy.playback.set_protection_preference(100);

    let arrival = due + Duration::from_micros(500);
    for speaker in [&mut reset, &mut policy] {
        assert!(speaker.playback.can_repeat_opus());
        assert_eq!(speaker.playback.source_deadline_for_test(), Some((2, due)));
        assert_eq!(speaker.capacity().playing_route, Some(route));
        assert_eq!(speaker.ingest(&packets[2], arrival, true, None), Arrival::Ignored);
        assert!(speaker.release(due + phase, due).concealed);
    }
    retired.playout.request_reset();
    let replacement = retired.playout.recovery_epoch();
    assert_ne!(replacement, route);
    retired.playback.set_measured_hold_route(replacement);
    assert_eq!(retired.capacity().playing_route, None);
    assert_eq!(retired.ingest(&packets[2], arrival, true, None), Arrival::Ignored);
}

#[test]
fn opus_capacity_retry_requires_settled_maximum_protection() {
    let packets = packets();
    let start = Instant::now();
    let phase = Duration::from_millis(1);
    let mut below = RetryPlayback::with_protection(start, &packets, phase, false, 99);
    let (source, due) = below.playback.source_deadline_for_test().unwrap();
    assert_eq!(source, 2);
    assert_eq!(below.playback.protection_preference, 99);
    assert_eq!(below.playback.applied_extra, below.playback.effective_target_extra());
    below.retry(due, due);
    assert_eq!(below.ingest(&packets[2], due + phase, true, None), Arrival::Ignored);
    assert!(below.release(due + phase, due).concealed);

    // The first stall also consumes the opportunity when policy makes it ineligible.
    let mut restored = RetryPlayback::new(start, &packets, phase, false);
    let due = start + Duration::from_millis(56);
    restored.playback.set_protection_preference(99);
    restored.retry(due, due);
    restored.playback.set_protection_preference(100);
    assert_eq!(restored.playback.applied_extra, restored.playback.effective_target_extra());
    restored.retry(due + Duration::from_micros(250), due);
    assert_eq!(
        restored.ingest(&packets[2], due + Duration::from_micros(500), true, None),
        Arrival::Ignored,
    );
    assert!(restored.release(due + phase, due).concealed);
}

#[test]
fn opus_capacity_retry_policy_withdrawal_retires_an_admitted_late_copy() {
    let packets = packets();
    let start = Instant::now();
    let phase = Duration::from_millis(1);
    let due = start + Duration::from_millis(56);
    let mut speaker = RetryPlayback::new(start, &packets, phase, false);
    speaker.retry(due, due);
    assert_eq!(speaker.ingest(&packets[2], due + phase, true, None), Arrival::Repeat);
    speaker.playback.set_protection_preference(0);
    speaker.playback.set_protection_preference(100);
    assert_eq!(speaker.playback.applied_extra, speaker.playback.effective_target_extra());
    speaker.retry(due + phase, due);
    assert!(speaker.release(due + 2 * phase, due).concealed);
    let evidence = speaker.playback.take_decode_evidence();
    assert_eq!((evidence.repeat_frames, evidence.plc_frames), (0, SLOT_FRAMES as u64));
}

#[test]
fn opus_future_copy_needs_a_matching_new_receipt_during_its_own_retry() {
    check_future_receipt(Duration::from_micros(750), Duration::from_millis(1));
}

#[test]
fn opus_extended_duplicate_uses_its_own_receipt_after_a_buffered_future_copy() {
    check_future_receipt(Duration::from_millis(8), Duration::from_millis(12));
}

fn check_future_receipt(fresh_delay: Duration, decision_delay: Duration) {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Receipt {
        FutureOnly,
        Matching,
        ConflictAfterMatch,
        DifferentPayload,
        #[cfg(feature = "audio-latency")]
        DifferentTag,
    }
    let packets = packets();
    let start = Instant::now();
    let phase = Duration::from_millis(1);
    let due = start + Duration::from_millis(76);
    let future = due + Duration::from_micros(250);
    let opened = due + Duration::from_micros(500);
    let fresh = due + fresh_delay;
    let decision = due + decision_delay;
    let mut different = packets[5].clone();
    different[..HEADER].copy_from_slice(&packets[4][..HEADER]);
    assert_ne!(&different[HEADER..], &packets[4][HEADER..]);

    for case in [Receipt::FutureOnly, Receipt::Matching, Receipt::ConflictAfterMatch, Receipt::DifferentPayload,
        #[cfg(feature = "audio-latency")] Receipt::DifferentTag,
    ] {
        let mut speaker = RetryPlayback::new(start, &packets, phase, true);
        speaker.callback(start + Duration::from_millis(55));
        assert!(!speaker.poll(start + Duration::from_millis(56)).unwrap().concealed);
        for ms in [59, 63, 67, 71] {
            speaker.callback(start + Duration::from_millis(ms));
        }
        // Source 3 is still current. Its on-time native receipt keeps ordinary
        // cadence when the delayed poll finally makes source 4 the head.
        assert_eq!(speaker.playback.source_deadline_for_test(), Some((3, due - FRAME_TIME)));
        assert_eq!(speaker.ingest(&packets[4], future, true, source_tag()), Arrival::Repeat);
        assert!(!speaker.poll(opened).unwrap().concealed);
        assert_eq!(speaker.playback.source_deadline_for_test(), Some((4, due)));
        assert!(speaker.capacity().route_frames + SLOT_FRAMES > OUTPUT_CEILING);
        assert!(speaker.poll(opened).is_none());
        assert!(speaker.playback.schedule.waiting_for_output);
        assert_eq!(speaker.playback.next_wake(), Some(opened + crate::ACTIVE_RECEIVE_WAIT));
        if fresh > opened + crate::ACTIVE_RECEIVE_WAIT {
            assert!(speaker.poll(opened + crate::ACTIVE_RECEIVE_WAIT).is_none());
        }
        let matched = matches!(case, Receipt::Matching | Receipt::ConflictAfterMatch);
        if case != Receipt::FutureOnly {
            let body = if case == Receipt::DifferentPayload { &different } else { &packets[4] };
            let tag = source_tag();
            #[cfg(feature = "audio-latency")]
            let tag = tag.map(|mut tag| {
                tag.frame += usize::from(case == Receipt::DifferentTag);
                tag
            });
            let arrival = speaker.ingest(body, fresh, true, tag);
            assert_eq!(arrival, if matched { Arrival::Repeat } else { Arrival::Ignored });
            if case == Receipt::ConflictAfterMatch {
                assert_eq!(speaker.ingest(&different, fresh + Duration::from_nanos(1), true, source_tag()), Arrival::Ignored);
            }
            // A matching follow-up can neither clear a conflict nor renew the credit.
            assert_eq!(speaker.ingest(&packets[4], decision, true, source_tag()), Arrival::Ignored);
        }
        let stored = speaker.playback.opus_repeats[repeat_index(4)].as_ref().unwrap();
        assert_eq!(stored.first_received, future);
        assert_eq!(
            speaker.playback.schedule.opus_retry.unwrap().received,
            matched.then_some(fresh),
        );
        speaker.callback(decision);
        let head = speaker.poll(decision).unwrap();
        assert_eq!(head.concealed, case != Receipt::Matching);
        let evidence = speaker.playback.take_decode_evidence();
        let repaired = if case == Receipt::Matching { SLOT_FRAMES as u64 } else { 0 };
        assert_eq!((evidence.repeat_frames, evidence.repair_after_deadline_frames), (repaired, repaired));
        assert_eq!(evidence.plc_frames, SLOT_FRAMES as u64 - repaired);
        if case == Receipt::Matching {
            assert_eq!(head.tag, source_tag());
            assert_eq!(evidence.deadline_misses.slots, 1);
        }
    }
}

#[test]
fn opus_capacity_retry_requires_the_first_refusal_by_the_original_ingress_cutoff() {
    let packets = packets();
    let start = Instant::now();
    let due = start + Duration::from_millis(56);
    let phase = Duration::from_millis(1);
    let cutoff = due + crate::ACTIVE_RECEIVE_WAIT;
    let after = cutoff + Duration::from_nanos(1);
    for (first_poll, arrival, decision, admitted, used) in [
        (due, cutoff, cutoff, true, true),
        (due, cutoff, after, true, true),
        (due, after, after, true, true),
        (due + phase, after, after, true, true),
        (cutoff, after, after, true, true),
        // An initially late refusal cannot mint an opportunity for this head.
        (after, after, after, false, false),
    ] {
        let mut speaker = RetryPlayback::new(start, &packets, phase, false);
        speaker.retry(first_poll, due);
        assert_eq!(
            speaker.ingest(&packets[2], arrival, true, None),
            if admitted { Arrival::Repeat } else { Arrival::Ignored },
        );
        assert_eq!(!speaker.release(decision, due).concealed, used);
    }
}

#[test]
fn opus_capacity_retry_requires_room_by_the_original_source_expiry() {
    let packets = packets();
    let start = Instant::now();
    let phase = Duration::from_millis(1);
    let due = start + Duration::from_millis(56);
    let ingress_end = due + crate::ACTIVE_RECEIVE_WAIT;
    let expires = due + FRAME_TIME * MAX_REORDER as u32 + crate::ACTIVE_RECEIVE_WAIT;
    let tick = Duration::from_nanos(1);
    let early_receipt = due + Duration::from_micros(500);
    for decision in [expires - tick, expires] {
        let mut copy = RetryPlayback::new(start, &packets, phase, false);
        let mut early = RetryPlayback::new(start, &packets, phase, false);
        let mut on_time = RetryPlayback::new(start, &packets, phase, false);
        let mut missed = RetryPlayback::new(start, &packets, phase, false);
        assert_eq!(on_time.ingest(&packets[2], due - phase, true, None), Arrival::Repeat);
        for speaker in [&mut copy, &mut early, &mut on_time, &mut missed] {
            speaker.retry(due, due);
            assert_eq!(speaker.playback.schedule.opus_retry.unwrap().expires, expires);
        }
        assert_eq!(early.ingest(&packets[2], early_receipt, true, None), Arrival::Repeat);
        for speaker in [&mut copy, &mut early, &mut on_time, &mut missed] {
            speaker.retry(ingress_end, due);
        }
        assert_eq!(copy.ingest(&packets[2], decision, true, None), Arrival::Repeat);
        let exact = copy.release(decision, due);
        let reference = on_time.release(decision, due);
        let retained = early.release(decision, due);
        assert!(!retained.concealed && retained.pcm == reference.pcm);
        assert!(missed.release(decision, due).concealed);
        assert!(!exact.concealed && !reference.concealed);
        assert!(exact.pcm == reference.pcm);
        assert_eq!(exact.start, reference.start);
        let evidence = copy.playback.take_decode_evidence();
        assert_eq!((evidence.repeat_frames, evidence.repair_after_deadline_frames, evidence.plc_frames),
            (SLOT_FRAMES as u64, SLOT_FRAMES as u64, 0));
        assert_eq!(evidence.deadline_misses.slots, 1);
        for speaker in [&copy, &early, &on_time, &missed] {
            assert_eq!(speaker.playback.source_deadline_for_test(), Some((3, decision + FRAME_TIME)));
        }
    }

    // At E, admission expires a still-full head. Even with room, E+1ns is too late.
    for (decision, has_room, previously_admitted) in [
        (expires, false, false), (expires, false, true),
        (expires + tick, true, false), (expires + tick, true, true),
    ] {
        let mut speaker = RetryPlayback::new(start, &packets, phase, false);
        speaker.retry(due, due);
        if previously_admitted {
            assert_eq!(speaker.ingest(&packets[2], early_receipt, true, None), Arrival::Repeat);
        }
        speaker.retry(ingress_end, due);
        assert_eq!(
            speaker.ingest(&packets[2], decision, true, None),
            if decision == expires && !previously_admitted { Arrival::Repeat } else { Arrival::Ignored },
        );
        if has_room {
            speaker.callback(decision);
        }
        assert_eq!(speaker.capacity().route_frames + SLOT_FRAMES <= OUTPUT_CEILING, has_room);
        assert!(speaker.poll(decision).is_none());
        assert_eq!(speaker.playback.source_deadline_for_test(), Some((3, decision)));
        assert!(speaker.playback.schedule.opus_retry.is_none());
        assert_eq!(speaker.ingest(&packets[2], decision, true, None), Arrival::Ignored);
        let evidence = speaker.playback.take_decode_evidence();
        assert_eq!((evidence.repeat_frames, evidence.plc_frames), (0, 0));
    }
}

#[test]
fn opus_capacity_retry_retires_its_copy_on_an_observed_unqualified_output() {
    let packets = packets();
    let start = Instant::now();
    let phase = Duration::from_millis(1);
    let due = start + Duration::from_millis(56);
    let mut speaker = RetryPlayback::new(start, &packets, phase, false);
    let route = speaker.capacity().playing_route;
    let device = speaker.playout.device_generation();
    speaker.retry(due, due);
    assert_eq!(speaker.ingest(&packets[2], due + Duration::from_micros(500), true, None), Arrival::Repeat);
    speaker.playout.stop_device_buffer();
    assert_eq!(speaker.capacity().playing_route, None);
    speaker.retry(due + phase, due);
    speaker.callback(due + 2 * phase);
    speaker.callback(due + 3 * phase);
    assert_eq!(speaker.capacity().playing_route, route);
    assert_eq!(speaker.capacity().stable_callback, Some((device, CALLBACK_FRAMES)));
    assert!(speaker.poll(due + 3 * phase).unwrap().concealed);
}

#[test]
fn opus_extended_copy_conflict_falls_back_to_real_successor_fec() {
    let packets = encode_packets(25);
    assert_eq!(Decoder::packet_lbrr(&packets[3][HEADER..]), 1);
    let start = Instant::now();
    let phase = Duration::from_millis(1);
    let due = start + Duration::from_millis(56);
    let mut repaired = RetryPlayback::new(start, &packets, phase, false);
    let mut ambiguous = RetryPlayback::new(start, &packets, phase, false);
    let mut fec = RetryPlayback::new(start, &packets, phase, false);
    let mut native = RetryPlayback::new(start, &packets, phase, true);
    for ms in [0, 4, 8] {
        for speaker in [&mut repaired, &mut ambiguous, &mut fec, &mut native] {
            speaker.retry(due + Duration::from_millis(ms), due);
        }
    }
    let received = due + Duration::from_millis(8);
    for speaker in [&mut repaired, &mut ambiguous] {
        assert_eq!(speaker.ingest(&packets[2], received, true, source_tag()), Arrival::Repeat);
    }
    let mut different = packets[3].clone();
    different[..HEADER].copy_from_slice(&packets[2][..HEADER]);
    assert_ne!(&different[HEADER..], &packets[2][HEADER..]);
    assert_eq!(ambiguous.ingest(&different, received + phase, true, source_tag()), Arrival::Ignored);
    assert_eq!(ambiguous.ingest(&packets[2], received + 2 * phase, true, source_tag()), Arrival::Ignored);
    let decision = due + Duration::from_millis(12);
    let exact = repaired.release(decision, due);
    let original = native.release(decision, due);
    let fallback = ambiguous.release(decision, due);
    let ordinary_fec = fec.release(decision, due);
    assert!(!exact.concealed && exact.pcm == original.pcm);
    assert_eq!(exact.tag, source_tag());
    assert!(fallback.pcm == ordinary_fec.pcm);
    assert_eq!(fallback.tag, ordinary_fec.tag);
    let recovered = ambiguous.playback.take_decode_evidence();
    assert!(recovered.fec_frames > 0);
    assert_eq!(recovered.repeat_frames, 0);
    assert_eq!(recovered.fec_frames, fec.playback.take_decode_evidence().fec_frames);
    assert!(ambiguous.finish_successor(decision).pcm == fec.finish_successor(decision).pcm);
    assert!(repaired.finish_successor(decision).pcm == native.finish_successor(decision).pcm);
}
