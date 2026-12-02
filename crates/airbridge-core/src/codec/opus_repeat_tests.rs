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
        commitment: Some(crate::latency::PresentationCommitment::for_test()),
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

#[cfg(feature = "audio-latency")]
#[test]
fn repeat_scope_changes_do_not_change_audio_or_requalify_original_timing() {
    use crate::latency::PresentationCommitment;
    let first = PresentationCommitment::for_test();
    let successor = first.next_for_test();
    let packets = packets();
    for native_before_render in [false, true] {
        let start = Instant::now();
        let mut reference = make_playback(start);
        let mut observed = make_playback(start);
        warm(&mut reference, &packets, start);
        warm(&mut observed, &packets, start);
        let (_, due) = observed.source_deadline_for_test().unwrap();
        let at = due - JITTER_HOLD;
        let original = source_tag().unwrap();
        let mut newer = original;
        newer.commitment = Some(successor);
        native(&mut reference, &packets[2], at, Some(original));
        assert_eq!(observed.ingest_record_at(&packets[2], at, Some(original), true,
            None, None, Some(first)), Arrival::Repeat);
        assert_eq!(observed.ingest_record_at(&packets[2], at, Some(newer), true,
            None, None, Some(successor)), Arrival::Ignored);
        if native_before_render {
            assert_eq!(observed.ingest_record_at(&packets[2], at, Some(newer), false,
                None, None, Some(successor)), Arrival::Accepted { signal: true });
            assert_eq!(observed.blocks[0].presentation, Some(first));
        }
        assert_eq!(render(&mut observed, due), render(&mut reference, due));
        if !native_before_render {
            let good = observed.good;
            assert_eq!(observed.ingest_record_at(&packets[2],
                due + Duration::from_millis(1), Some(newer), false,
                None, None, Some(successor)), Arrival::Ignored);
            assert_eq!(observed.good, good + 1, "commitment must not affect late rate settlement");
        }
    }
}

#[cfg(feature = "audio-latency")]
#[test]
fn native_priority_preserves_untagged_unqualified_and_retired_repeat_scope() {
    use crate::latency::PresentationCommitment;
    let first = PresentationCommitment::for_test();
    let successor = first.next_for_test();
    let packets = packets();
    for (scope, tagged, conflict, late) in [
        (None, false, false, false),
        (Some(first), false, true, false),
        (Some(first), true, false, true),
    ] {
        let start = Instant::now();
        let mut reference = make_playback(start);
        let mut observed = make_playback(start);
        warm(&mut reference, &packets, start);
        warm(&mut observed, &packets, start);
        let (_, due) = observed.source_deadline_for_test().unwrap();
        let at = due - JITTER_HOLD;
        let mut expected_tag = source_tag().unwrap();
        expected_tag.commitment = scope;
        assert_eq!(observed.ingest_record_at(&packets[2], at,
            tagged.then_some(expected_tag), true, None, None, scope), Arrival::Repeat);
        if conflict {
            let mut different = packets[3].clone();
            different[..HEADER].copy_from_slice(&packets[2][..HEADER]);
            assert_eq!(observed.ingest_record_at(&different, at,
                tagged.then_some(expected_tag), true, None, None, Some(successor)),
                Arrival::Ignored);
        }
        let native_at = if late { due + Duration::from_millis(1) } else { at };
        let mut current = expected_tag;
        current.commitment = Some(successor);
        assert_eq!(observed.ingest_record_at(&packets[2], native_at, Some(current),
            false, None, None, Some(successor)), Arrival::Accepted { signal: true });
        assert_eq!(observed.blocks[0].presentation, scope);
        assert_eq!(reference.ingest_record_at(&packets[2], native_at, Some(expected_tag),
            false, None, None, scope), Arrival::Accepted { signal: true });
        let played = render(&mut observed, due.max(native_at));
        assert_eq!(played, render(&mut reference, due.max(native_at)));
        assert_eq!(played.2, Some(expected_tag));
    }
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
