use super::*;

mod startup_prefix;

fn source_pcm(slot: usize) -> [i16; FRAME_SAMPLES] {
    let offset = FRAME_SAMPLES / CHANNELS * slot;
    let mut pcm = [0; FRAME_SAMPLES];
    for (i, frame) in pcm.chunks_exact_mut(CHANNELS).enumerate() {
        let phase = std::f32::consts::TAU * (offset + i) as f32 / SAMPLE_RATE as f32;
        frame[0] = (9_000.0 * (441.0 * phase).sin()) as i16;
        frame[1] = (7_000.0 * (937.0 * phase).sin()) as i16;
    }
    pcm
}

fn encoded_units(slots: u8, count: usize) -> Vec<Vec<u8>> {
    let mut encoder = crate::lc3::Encoder::new().unwrap();
    (0..count)
        .map(|packet| {
            let mut payload = Vec::new();
            for slot in 0..usize::from(slots) {
                let mut encoded = [0; 50];
                let pcm = source_pcm(packet * usize::from(slots) + slot);
                assert!(encoder.encode(CHANNELS, &pcm, &mut encoded));
                payload.extend_from_slice(&encoded);
            }
            payload
        })
        .collect()
}

// Exercise the full duration, header and payload parsing path.
fn frame(sequence: usize, slots: u8, primary: &[u8], previous: Option<&[u8]>) -> Vec<u8> {
    match previous {
        Some(previous) => frame_with_history(sequence, slots, primary, &[(1, previous)]),
        None => frame_with_history(sequence, slots, primary, &[]),
    }
}

fn frame_with_history(
    sequence: usize,
    slots: u8,
    primary: &[u8],
    history: &[(u8, &[u8])],
) -> Vec<u8> {
    let format = match slots {
        1 => 1_u32,
        2 => 2_u32,
        _ => unreachable!(),
    };
    let mut header = SIGNAL | (format << 27) | sequence as u32;
    if slots == 2 {
        header |= LONG_NEXT;
    }
    if !history.is_empty() {
        header |= REPAIR;
    }
    let mut bytes = header.to_le_bytes().to_vec();
    let mut mask = 0u8;
    let mut last_age = 0;
    for &(age, unit) in history {
        assert!(age > last_age && age <= 4);
        assert_eq!(unit.len(), primary.len());
        mask |= 1 << (age - 1);
        last_age = age;
    }
    if mask != 0 {
        bytes.push(mask);
    }
    bytes.extend_from_slice(primary);
    for &(_, unit) in history {
        bytes.extend_from_slice(unit);
    }
    bytes
}

fn render_next(playback: &mut Playback) -> (Vec<i16>, bool) {
    let (pcm, missing, _) = render_next_tagged(playback);
    (pcm, missing)
}

fn render_next_tagged(playback: &mut Playback) -> (Vec<i16>, bool, Option<AudioTag>) {
    let mut output = None;
    playback.drain_tagged(
        playback.deadline.unwrap(),
        || (),
        |(), pcm, missing, _, tag| {
            assert!(output.is_none());
            output = Some((pcm.to_vec(), missing, tag));
        },
    );
    output.unwrap()
}

#[test]
fn consecutive_originals_before_the_first_anchor_play_in_source_order() {
    let start = Instant::now();
    let units = encoded_units(1, 4);
    let packet = |i: usize| frame(i, 1, &units[i], None);
    let mut baseline = Playback::new(PrimaryDecoder::new().unwrap(), start);
    let mut reordered = Playback::new(PrimaryDecoder::new().unwrap(), start);
    let accepted = Arrival::Accepted { signal: true };
    for i in 0..4 {
        assert_eq!(baseline.ingest(&packet(i), start), accepted);
    }
    assert_eq!(reordered.ingest(&packet(3), start), accepted);
    let first_due = reordered.deadline.unwrap();
    for (arrival, i) in [2, 1, 0].into_iter().enumerate() {
        let at = start + Duration::from_millis(1 + arrival as u64);
        assert_eq!(reordered.ingest(&packet(i), at), accepted, "source {i}");
    }
    assert!(reordered.deadline.unwrap() <= first_due);
    let mut decisions = Vec::new();
    for i in 0..4 {
        decisions.push(reordered.deadline.unwrap().duration_since(start));
        let (expected, missing) = render_next(&mut baseline);
        assert!(!missing);
        let (actual, missing) = render_next(&mut reordered);
        assert!(!missing && expected.iter().any(|&s| s != 0));
        assert_eq!(actual, expected, "source {i}");
    }
    assert_eq!(reordered.finalized_packets, 0);
    let initial = first_due.duration_since(start);
    assert_eq!(decisions[0], initial);
    assert!((initial + 2 * FRAME_TIME..=initial + 3 * FRAME_TIME + DEADLINE_CORRECTION).contains(&decisions[3]));
}

#[test]
fn lc3_history_matches_chronological_pcm_through_a_mono_stereo_switch() {
    use PrimaryFormat::{Lc3Mono10, Lc3Stereo10};

    for (old, new) in [(Lc3Stereo10, Lc3Mono10), (Lc3Mono10, Lc3Stereo10)] {
        let formats = [old, old, new, new];
        let mut encoder = crate::lc3::Encoder::new().unwrap();
        let mut packets = formats.map(|format| {
            let channels = format.channels().unwrap();
            // Exercise the native bandwidth transition along with channel layout.
            vec![0u8; if channels == 1 { 25 } else { 70 }]
        });
        for (seq, bytes) in packets.iter_mut().enumerate() {
            assert!(encoder.encode(formats[seq].channels().unwrap(), &source_pcm(seq), bytes));
        }
        let plain = |seq: usize| {
            [
                typed_header(seq as u64, true, 1, formats[seq], false).as_slice(),
                &packets[seq],
            ]
            .concat()
        };
        let mut transition = typed_header(2, true, 1, new, true).to_vec();
        transition.extend_from_slice(&[0x80 | old as u8, packets[2].len() as u8]);
        transition.extend_from_slice(&packets[2]);
        transition.extend_from_slice(&packets[1]);

        let start = Instant::now();
        let mut direct = Playback::new(PrimaryDecoder::new().unwrap(), start);
        let mut recovered = Playback::new(PrimaryDecoder::new().unwrap(), start);
        let accepted = Arrival::Accepted { signal: true };
        for playback in [&mut direct, &mut recovered] {
            assert_eq!(playback.ingest(&plain(0), start), accepted);
        }
        assert_eq!(render_next(&mut direct), render_next(&mut recovered));
        let due = recovered.deadline.unwrap();
        let carrier_at = due - Duration::from_millis(1);
        assert_eq!(direct.ingest(&plain(1), start + FRAME_TIME), accepted);
        #[cfg(feature = "audio-latency")]
        let carrier_tag = Some(AudioTag {
            commitment: Some(crate::latency::PresentationCommitment::for_test()),
            frame: 37,
            timing: crate::latency::CaptureTiming {
                time_ns: 42_000,
                uncertainty_ns: 4,
            },
        });
        #[cfg(not(feature = "audio-latency"))]
        let carrier_tag = None;
        assert_eq!(
            direct.ingest_tagged(&plain(2), carrier_at, carrier_tag),
            accepted
        );
        assert_eq!(
            recovered.ingest_tagged(&transition, carrier_at, carrier_tag),
            accepted
        );
        let (expected, direct_missing, _) = render_next_tagged(&mut direct);
        let (pcm, original_missing, prior_tag) = render_next_tagged(&mut recovered);
        assert!(!direct_missing && original_missing);
        assert!(expected.iter().any(|sample| *sample != 0));
        assert_eq!(pcm, expected, "previous {old:?}");
        assert_eq!(prior_tag, None);
        let switched = render_next_tagged(&mut recovered);
        assert_eq!(switched, render_next_tagged(&mut direct));
        assert!(!switched.1);
        assert_eq!(switched.2, carrier_tag);
        for playback in [&mut direct, &mut recovered] {
            assert_eq!(playback.ingest(&plain(3), start + FRAME_TIME * 3), accepted);
        }
        let successor = render_next(&mut recovered);
        assert_eq!(successor, render_next(&mut direct));
        assert!(!successor.1);
        let evidence = recovered.take_decode_evidence();
        assert_eq!(evidence.original_frames, 1440);
        assert_eq!(evidence.fec_frames, 480);
        assert_eq!(evidence.plc_frames, 0);
        assert_eq!(evidence.deadline_misses.slots, 1);
        assert_eq!(direct.take_decode_evidence().original_frames, 1920);
    }
}

#[test]
fn lc3_history_recovers_the_missing_primary_and_preserves_successor_decode_state() {
    for slots in [1_u8, 2] {
        let units = encoded_units(slots, 4);
        let start = Instant::now();
        let duration = FRAME_TIME * u32::from(slots);
        let mut direct = Playback::new(PrimaryDecoder::new().unwrap(), start);
        let mut repaired = Playback::new(PrimaryDecoder::new().unwrap(), start);
        let accepted = Arrival::Accepted { signal: true };
        let first = frame(0, slots, &units[0], None);
        assert_eq!(direct.ingest(&first, start), accepted);
        assert_eq!(repaired.ingest(&first, start), accepted);
        assert_eq!(render_next(&mut direct), render_next(&mut repaired));

        let due = repaired.deadline.unwrap();
        let second = frame(usize::from(slots), slots, &units[1], None);
        assert_eq!(direct.ingest(&second, start + duration), accepted);
        let carrier = frame(2 * usize::from(slots), slots, &units[2], Some(&units[1]));
        for session in [&mut direct, &mut repaired] {
            assert_eq!(
                session.ingest(&carrier, due - Duration::from_millis(1)),
                accepted
            );
        }
        let (expected, missing) = render_next(&mut direct);
        assert!(!missing);
        let (output, missing) = render_next(&mut repaired);
        assert!(missing);
        assert!(expected.iter().any(|sample| *sample != 0));
        assert_eq!(output, expected);
        assert_eq!(render_next(&mut repaired), render_next(&mut direct));
        let next = frame(3 * usize::from(slots), slots, &units[3], None);
        for session in [&mut direct, &mut repaired] {
            assert_eq!(session.ingest(&next, start + duration * 3), accepted);
        }
        assert_eq!(render_next(&mut repaired), render_next(&mut direct));
        let evidence = repaired.take_decode_evidence();
        let frames = u64::from(slots) * (FRAME_SAMPLES / CHANNELS) as u64;
        assert_eq!(evidence.fec_frames, frames);
        assert_eq!(evidence.plc_frames, 0);
        assert_eq!(evidence.original_frames, frames * 3);
        assert_eq!(evidence.deadline_misses.slots, u64::from(slots));
        assert_eq!(direct.take_decode_evidence().fec_frames, 0);
    }
}

#[test]
fn lc3_history_only_applies_to_the_immediate_predecessor() {
    let units = encoded_units(1, 4);
    let start = Instant::now();
    let mut playback = Playback::new(PrimaryDecoder::new().unwrap(), start);
    assert_eq!(
        playback.ingest(&frame(0, 1, &units[0], None), start),
        Arrival::Accepted { signal: true }
    );
    render_next(&mut playback);
    let due = playback.deadline.unwrap();
    let carrier = frame(3, 1, &units[3], Some(&units[2]));
    assert_eq!(
        playback.ingest(&carrier, due),
        Arrival::Accepted { signal: true }
    );
    assert!(render_next(&mut playback).1);
    let first = playback.take_decode_evidence();
    assert_eq!(first.fec_frames, 0);
    assert_eq!(first.plc_frames, (FRAME_SAMPLES / CHANNELS) as u64);
    assert!(render_next(&mut playback).1);
    let second = playback.take_decode_evidence();
    assert_eq!(second.fec_frames, (FRAME_SAMPLES / CHANNELS) as u64);
    assert_eq!(second.plc_frames, 0);
    playback.reset(start);
    assert!(playback.blocks.is_empty());
    assert!(playback.deadline.is_none());
}

#[test]
fn later_lc3_carriers_restore_a_burst_and_periodic_omissions_in_order() {
    // In each case the earliest available carrier lacks the first missing
    // interval. A later carrier advertises it under its own age mask.
    for missing in [[1usize, 2], [1usize, 3]] {
        let units = encoded_units(1, 6);
        let start = Instant::now();
        let mut direct = Playback::new(PrimaryDecoder::new().unwrap(), start);
        let mut recovered = Playback::new(PrimaryDecoder::new().unwrap(), start);
        let accepted = Arrival::Accepted { signal: true };
        for playback in [&mut direct, &mut recovered] {
            assert_eq!(
                playback.ingest(&frame(0, 1, &units[0], None), start),
                accepted
            );
        }
        assert_eq!(render_next(&mut direct), render_next(&mut recovered));
        let due = recovered.deadline.unwrap();
        for sequence in 1..=4 {
            let packet = match sequence {
                3 if missing[1] == 2 => frame(3, 1, &units[3], Some(&units[2])),
                4 if missing[1] == 3 => {
                    frame_with_history(4, 1, &units[4], &[(1, &units[3]), (3, &units[1])])
                }
                4 => frame_with_history(4, 1, &units[4], &[(3, &units[1])]),
                _ => frame(sequence, 1, &units[sequence], None),
            };
            let at = due - Duration::from_millis(5 - sequence as u64);
            assert_eq!(direct.ingest(&packet, at), accepted);
            if !missing.contains(&sequence) {
                assert_eq!(recovered.ingest(&packet, at), accepted);
            }
        }
        for sequence in 1..=4 {
            let (expected, direct_missing) = render_next(&mut direct);
            let (pcm, original_missing) = render_next(&mut recovered);
            assert!(!direct_missing);
            assert_eq!(original_missing, missing.contains(&sequence));
            assert_eq!(
                pcm, expected,
                "LC3 source interval {sequence}, missing {missing:?}"
            );
        }
        let evidence = recovered.take_decode_evidence();
        assert_eq!(evidence.fec_frames, 960);
        assert_eq!(evidence.plc_frames, 0);
        assert_eq!(evidence.original_frames, 1440);
        assert_eq!(evidence.deadline_misses.slots, 2);
        assert_eq!(direct.take_decode_evidence().fec_frames, 0);
    }
}

#[test]
fn damaged_lc3_history_advances_the_decoder_once_per_ten_milliseconds() {
    let mut units = encoded_units(2, 3);
    let first_half = units[1].len() / 2;
    units[1][..first_half].fill(0xff);
    let start = Instant::now();
    let mut direct = Playback::new(PrimaryDecoder::new().unwrap(), start);
    let mut recovered = Playback::new(PrimaryDecoder::new().unwrap(), start);
    let accepted = Arrival::Accepted { signal: true };
    for playback in [&mut direct, &mut recovered] {
        assert_eq!(
            playback.ingest(&frame(0, 2, &units[0], None), start),
            accepted
        );
    }
    assert_eq!(render_next(&mut direct), render_next(&mut recovered));
    let due = recovered.deadline.unwrap();
    let prior = frame(2, 2, &units[1], None);
    let carrier = frame(4, 2, &units[2], Some(&units[1]));
    assert_eq!(
        direct.ingest(&prior, due - Duration::from_millis(2)),
        accepted
    );
    for playback in [&mut direct, &mut recovered] {
        assert_eq!(
            playback.ingest(&carrier, due - Duration::from_millis(1)),
            accepted
        );
    }
    let (prior_pcm, _) = render_next(&mut direct);
    let (repair_pcm, original_missing) = render_next(&mut recovered);
    assert!(original_missing);
    assert_eq!(repair_pcm, prior_pcm);
    assert_eq!(render_next(&mut recovered), render_next(&mut direct));
    let evidence = recovered.take_decode_evidence();
    assert_eq!(evidence.fec_frames, 480);
    assert_eq!(evidence.plc_frames, 480);
    assert_eq!(evidence.original_frames, 1920);
    assert_eq!(evidence.deadline_misses.slots, 2);
    let direct_evidence = direct.take_decode_evidence();
    assert_eq!(direct_evidence.original_frames, 2400);
    assert_eq!(direct_evidence.plc_frames, 480);
    assert_eq!(direct_evidence.fec_frames, 0);
}

#[test]
fn steady_lc3_carrier_after_playout_does_not_rewind_a_concealed_slot() {
    for slots in [1_u8, 2] {
        let units = encoded_units(slots, 3);
        let start = Instant::now();
        let mut protected = Playback::new(PrimaryDecoder::new().unwrap(), start);
        let mut plain = Playback::new(PrimaryDecoder::new().unwrap(), start);
        let first = frame(0, slots, &units[0], None);
        for playback in [&mut protected, &mut plain] {
            assert_eq!(
                playback.ingest(&first, start),
                Arrival::Accepted { signal: true }
            );
            render_next(playback);
        }
        let carrier_at = start + FRAME_TIME * (2 * u32::from(slots));
        assert!(protected.deadline.unwrap() < carrier_at);
        let miss = render_next(&mut protected);
        assert!(miss.1);
        assert_eq!(miss, render_next(&mut plain));

        // Equal-path arrivals at 10 or 20 ms cadence miss the default
        // 8 ms hold for the preceding block. The carrier still plays on time.
        let sequence = 2 * usize::from(slots);
        let with_previous = frame(sequence, slots, &units[2], Some(&units[1]));
        let without_previous = frame(sequence, slots, &units[2], None);
        assert_eq!(
            protected.ingest(&with_previous, carrier_at),
            Arrival::Accepted { signal: true }
        );
        assert_eq!(
            plain.ingest(&without_previous, carrier_at),
            Arrival::Accepted { signal: true }
        );
        let carrier = render_next(&mut protected);
        assert!(!carrier.1);
        assert_eq!(carrier, render_next(&mut plain));
        let evidence = protected.take_decode_evidence();
        assert_eq!(evidence.fec_frames, 0);
        assert_eq!(
            evidence.plc_frames,
            (FRAME_SAMPLES / CHANNELS * usize::from(slots)) as u64
        );
    }
}

#[path = "grace_tests.rs"]
mod grace_tests;

// These fixtures exercise the shipping LC3 parser, decoder and feedback path.
// A seeded hold represents a previously earned reserve; the longer mixed trace
// below separately earns the same reserve through actual delayed originals.
fn playback_with_earned_hold(start: Instant) -> Playback {
    let mut playback = Playback::new(PrimaryDecoder::new().unwrap(), start);
    playback.target_extra = 14 * FRAMES_PER_MS;
    playback.applied_extra = playback.target_extra;
    playback
}

fn feedback_without_retiming(playback: &mut Playback, at: Instant) -> Option<u16> {
    let queued = |playback: &Playback| {
        playback
            .blocks
            .iter()
            .map(|block| (block.sequence, block.received, block.expires, block.slots))
            .collect::<Vec<_>>()
    };
    let before = (
        playback.next,
        playback.deadline,
        playback.applied_extra,
        queued(playback),
    );
    let result = playback.feedback(at);
    assert_eq!(
        before,
        (
            playback.next,
            playback.deadline,
            playback.applied_extra,
            queued(playback),
        ),
        "a feedback decision must not reset current source, deadline or queued audio",
    );
    result
}

#[test]
fn lc3_earned_hold_survives_mixed_impairment_then_returns_after_healthy_playback() {
    let start = Instant::now();
    let units = encoded_units(1, 1_600);
    let mut events = Vec::new();
    for (sequence, unit) in units.iter().enumerate() {
        let source_ms = sequence as u64 * 10;
        let delay_ms = if (2_000..6_000).contains(&source_ms) && sequence % 20 < 2 {
            22
        } else if (6_000..10_500).contains(&source_ms) {
            if sequence % 25 == 4 {
                continue;
            }
            if sequence % 25 == 12 {
                38
            } else {
                0
            }
        } else {
            0
        };
        events.push((source_ms + delay_ms, frame(sequence, 1, unit, None)));
    }
    events.sort_unstable_by_key(|event| event.0);
    let mut events = events.into_iter().peekable();
    let mut playback = Playback::new(PrimaryDecoder::new().unwrap(), start);
    let mut supplied_frames = 0;
    let mut late_arrivals = 0;
    let mut loss_reports = 0;
    for ms in 0..16_000 {
        let at = start + Duration::from_millis(ms);
        while events.peek().is_some_and(|event| event.0 == ms) {
            let (_, packet) = events.next().unwrap();
            late_arrivals += usize::from(matches!(playback.ingest(&packet, at), Arrival::Late));
        }
        let previous_extra = playback.applied_extra;
        playback.drain_with_recovery(at, |pcm, _, recovery| {
            supplied_frames += pcm.len() / CHANNELS - recovery;
        });
        assert!(previous_extra.abs_diff(playback.applied_extra) <= SLEW_FRAMES);
        assert_eq!(
            supplied_frames,
            playback.next.unwrap_or(0) as usize * FRAME_SAMPLES / CHANNELS + playback.applied_extra,
            "each decoded source frame remains accounted for at {ms} ms",
        );
        if playback.feedback_due(at) {
            loss_reports += usize::from(
                feedback_without_retiming(&mut playback, at).is_some_and(|loss| loss > 0),
            );
        }
        if ms == 5_500 || ms == 10_000 {
            assert_eq!(playback.applied_extra, 14 * FRAMES_PER_MS);
            assert_eq!(playback.target_extra, 14 * FRAMES_PER_MS);
        }
    }
    assert!(
        late_arrivals > 0,
        "the trace must exercise actual late classification"
    );
    assert!(
        loss_reports > 0,
        "the trace must also contain confirmed missing originals"
    );
    assert!(playback.take_lost_packets() > 0);
    assert_eq!(
        playback.target_extra, 0,
        "sustained healthy playback still releases reserve"
    );
    assert_eq!(playback.applied_extra, 0);
}

#[test]
fn lc3_late_originals_with_zero_loss_feedback_keep_the_earned_hold() {
    let start = Instant::now();
    let units = encoded_units(1, 600);
    let mut events: Vec<_> = units
        .iter()
        .enumerate()
        .map(|(sequence, unit)| {
            let delay = if sequence % 25 == 12 { 38 } else { 0 };
            (sequence as u64 * 10 + delay, frame(sequence, 1, unit, None))
        })
        .collect();
    events.sort_unstable_by_key(|event| event.0);
    let mut events = events.into_iter().peekable();
    let mut playback = playback_with_earned_hold(start);
    let mut late_arrivals = 0;
    let mut clean_reports = 0;
    for ms in 0..6_000 {
        let at = start + Duration::from_millis(ms);
        while events.peek().is_some_and(|event| event.0 == ms) {
            late_arrivals += usize::from(matches!(
                playback.ingest(&events.next().unwrap().1, at),
                Arrival::Late
            ));
        }
        playback.drain(at, |_, _| {});
        if playback.feedback_due(at) {
            if let Some(loss) = feedback_without_retiming(&mut playback, at) {
                assert_eq!(
                    loss, 0,
                    "recovered late arrivals retain the existing loss semantics"
                );
                clean_reports += 1;
            }
            assert_eq!(playback.target_extra, 14 * FRAMES_PER_MS);
        }
    }
    assert!(late_arrivals > 0 && clean_reports > 0);
    assert_eq!(playback.take_lost_packets(), 0);
}

#[test]
fn lc3_empty_feedback_does_not_spend_an_earned_hold() {
    let start = Instant::now();
    let mut playback = playback_with_earned_hold(start);
    for tick in 1..=24 {
        assert_eq!(
            feedback_without_retiming(&mut playback, start + FEEDBACK_INTERVAL * tick),
            None,
        );
        assert_eq!(playback.target_extra, 14 * FRAMES_PER_MS);
    }
}

// Stop polling immediately after the last real source is decoded. The following
// feedback call tests the retained observations, without inventing an absent
// source or a future callback. No timing or PCM ownership is supplied by a fake.
fn lc3_recent_originals(
    start: Instant,
    slots: u8,
    count: usize,
    duplicate: bool,
    repeat_first: bool,
    first_source_ms: u64,
) -> Playback {
    let units = encoded_units(slots, count);
    let mut playback = playback_with_earned_hold(start);
    playback.decay_at = start;
    let last_source_ms = first_source_ms + (count as u64 - 1) * u64::from(slots) * 10;
    for ms in 0..=last_source_ms + 22 {
        let at = start + Duration::from_millis(ms);
        if ms >= first_source_ms && (ms - first_source_ms) % (u64::from(slots) * 10) == 0 {
            let index = ((ms - first_source_ms) / (u64::from(slots) * 10)) as usize;
            if index < count {
                let packet = frame(index * usize::from(slots), slots, &units[index], None);
                if repeat_first {
                    playback.ingest_repeat(&packet, at, None);
                }
                playback.ingest(&packet, at);
                if duplicate {
                    playback.ingest(&packet, at);
                    playback.ingest(&packet, at);
                }
            }
        }
        playback.drain(at, |_, concealed| assert!(!concealed));
    }
    assert_eq!(playback.next, Some((count * usize::from(slots)) as u64));
    assert!(playback.provisional.is_empty());
    assert_eq!(playback.missing, 0);
    playback
}

#[test]
fn lc3_hold_decay_counts_timely_physical_sources_once_across_packet_layouts() {
    for (slots, count, duplicate, repeat_first, qualifies) in [
        (1, 9, false, false, false),
        (1, 5, true, false, false),
        (2, 5, false, false, true),
        (1, 10, false, true, true),
    ] {
        let start = Instant::now();
        let mut playback = lc3_recent_originals(start, slots, count, duplicate, repeat_first, 50);
        let expected_loss = (count * usize::from(slots) >= 10).then_some(0);
        assert_eq!(
            feedback_without_retiming(&mut playback, start + FEEDBACK_INTERVAL),
            expected_loss,
        );
        assert_eq!(
            playback.target_extra,
            (14 - usize::from(qualifies)) * FRAMES_PER_MS,
            "slots={slots}, count={count}, duplicate={duplicate}, repeat_first={repeat_first}",
        );
    }
}

#[test]
fn lc3_hold_release_respects_the_originals_deadline_slack() {
    let start = Instant::now();
    let units = encoded_units(1, 330);
    let packets: Vec<_> = units.iter().enumerate()
        .map(|(sequence, unit)| frame(sequence, 1, unit, None))
        .collect();
    let arrival = |sequence: usize, slack_us: u64| {
        if sequence == 0 {
            0
        } else {
            // After the first 22 ms deadline, native arrivals just before
            // their own deadline drive the same existing +300 us cadence
            // correction until either arm changes hold. Both arms receive
            // these immutable arrival times, including after a release.
            32_000 + (sequence as u64 - 1) * 10_300 - slack_us
        }
    };
    let run = |require_slack, slack_us| {
        let mut playback = playback_with_earned_hold(start);
        let mut sequence = 0;
        let mut concealed_frames = 0;
        let mut zero_loss_before_release = false;
        let mut clean_quality_before_release = false;
        let end = arrival(packets.len() - 1, slack_us) + slack_us + 100;
        for us in (0..=end).step_by(25) {
            let now = start + Duration::from_micros(us);
            if sequence < packets.len() && us == arrival(sequence, slack_us) {
                playback.ingest(&packets[sequence], now);
                sequence += 1;
            }
            playback.drain(now, |pcm, concealed| {
                if concealed {
                    concealed_frames += pcm.len() / CHANNELS;
                }
            });
            if playback.feedback_due(now) {
                if us == 2_000_000 {
                    assert!(playback.hold_recovery.healthy(now));
                    let originals = &playback.hold_recovery.originals;
                    assert!(originals.iter().all(|source| {
                        source.unwrap().release_slack == Some((
                            14 * FRAMES_PER_MS,
                            Duration::from_micros(slack_us),
                        ))
                    }));
                }
                let loss = if require_slack {
                    playback.feedback_for_route(now, 0)
                } else {
                    playback.feedback_for_route_inner::<false>(now, 0)
                };
                let quality = playback.quality_sample(now);
                if us == 2_000_000 {
                    zero_loss_before_release = loss == Some(0);
                    clean_quality_before_release = quality == Some(0);
                }
            }
        }
        assert_eq!(sequence, packets.len());
        assert!(zero_loss_before_release && clean_quality_before_release);
        let evidence = playback.take_decode_evidence();
        (
            playback.target_extra,
            playback.applied_extra,
            evidence.deadline_misses.slots,
            evidence.plc_frames,
            concealed_frames,
        )
    };

    let old = run(false, 200);
    let guarded = run(true, 200);
    assert!(old.0 < 14 * FRAMES_PER_MS && old.1 < 14 * FRAMES_PER_MS, "{old:?}");
    assert!(old.2 > 0 && old.3 > 0 && old.4 > 0, "{old:?}");
    assert_eq!(guarded, (14 * FRAMES_PER_MS, 14 * FRAMES_PER_MS, 0, 0, 0));

    let old = run(false, 8_000);
    let guarded = run(true, 8_000);
    assert_eq!(old, guarded);
    assert!(guarded.0 < 14 * FRAMES_PER_MS && guarded.1 < 14 * FRAMES_PER_MS);
    assert_eq!((guarded.2, guarded.3, guarded.4), (0, 0, 0));
}

#[test]
fn lc3_one_native_intake_batch_cannot_authorize_hold_release() {
    let start = Instant::now();
    for slots in [1, 2] {
        let mut playback = playback_with_earned_hold(start);
        playback.decay_at = start;
        let units = encoded_units(slots, 10 / usize::from(slots));
        let received = start + Duration::from_millis(50);
        for (packet, unit) in units.iter().enumerate() {
            assert!(matches!(
                playback.ingest(&frame(packet * usize::from(slots), slots, unit, None), received),
                Arrival::Accepted { .. }
            ));
        }
        // All ten slots were delivered and decoded. Use ordinary deadline
        // polling so the negative result is not due to retained-source mode.
        for ms in 72..172 {
            playback.drain(start + Duration::from_millis(ms), |_, concealed| assert!(!concealed));
            if playback.next == Some(10) {
                break;
            }
        }
        assert_eq!(playback.next, Some(10));
        assert!(!playback.schedule.buffered_source);
        let now = start + FEEDBACK_INTERVAL;
        assert!(playback.hold_recovery.healthy(now));
        assert!(playback.hold_recovery.originals.iter().all(|entry| {
            entry.unwrap().release_slack.is_some_and(|(_, slack)| slack >= Duration::from_millis(1))
        }));
        assert_eq!(playback.feedback(now), Some(0));
        assert_eq!(playback.target_extra, 14 * FRAMES_PER_MS);
    }
}

#[test]
fn lc3_hold_release_cannot_spend_originals_from_a_retired_output_route() {
    let start = Instant::now();
    let mut playback = lc3_recent_originals(start, 2, 5, false, false, 50);
    let now = start + FEEDBACK_INTERVAL;
    assert!(playback.hold_recovery.healthy(now));
    assert!(playback.hold_recovery.can_reduce(playback.applied_extra, Duration::from_millis(1)));
    let originals = playback.hold_recovery.originals;
    playback.set_measured_hold_route(1);
    assert_eq!(playback.hold_recovery.originals, originals);
    assert!(!playback.hold_recovery.can_reduce(playback.applied_extra, Duration::from_millis(1)));
    assert_eq!(playback.feedback_for_route(now, 1), Some(0));
    assert_eq!(playback.target_extra, 14 * FRAMES_PER_MS);
}

#[test]
fn hold_release_needs_all_ten_current_sources_after_a_timing_boundary() {
    let start = Instant::now();
    let applied = 14 * FRAMES_PER_MS;
    let slack = Some((applied, Duration::from_millis(8)));
    let advance = Duration::from_millis(1);
    let mut evidence = HoldRecoveryEvidence::default();
    for slot in 0..10 {
        evidence.original(start + FRAME_TIME * slot, 1, slack);
    }
    assert!(evidence.can_reduce(applied, advance));

    let earlier = evidence.originals;
    let cursor = evidence.cursor;
    evidence.invalidate_release_proof();
    assert_eq!(evidence.originals, earlier);
    assert_eq!(evidence.cursor, cursor);
    for slot in 10..19 {
        evidence.original(start + FRAME_TIME * slot, 1, slack);
    }
    assert!(evidence.healthy(start + FEEDBACK_INTERVAL));
    assert!(!evidence.can_reduce(applied, advance), "one old source remains");
    evidence.original(start + FRAME_TIME * 19, 1, slack);
    assert!(evidence.healthy(start + FEEDBACK_INTERVAL));
    assert!(evidence.can_reduce(applied, advance));
}

#[cfg(feature = "audio-latency")]
#[test]
fn retained_mode_allows_current_native_slack_to_return_earned_hold() {
    use crate::latency::CaptureTiming;
    use crate::playback_preroll::startup_test_session;
    use std::sync::atomic::Ordering;

    const HORIZON_MS: u64 = 20_000;
    const CALLBACK: usize = 192;
    const NATIVE: usize = FRAME_SAMPLES / CHANNELS;
    const EXTRA: usize = 2 * FRAMES_PER_MS;
    const CLUSTER_END_MS: u64 = 820;
    const MARKER_FRAME: usize = 240 + crate::lc3::DELAY_FRAMES;

    #[derive(Debug)]
    struct Witness {
        pre_return: (usize, usize, usize),
        returned_steps: Vec<(u64, usize)>,
        buffered_at_end: bool,
        hold_at_end: usize,
        written: usize,
        read: usize,
        queued: usize,
        output_frames: usize,
        learned: ([usize; 3], usize),
        progressive: usize,
        tail: Vec<(u64, u64)>,
    }

    let origin = Instant::now();
    let inputs = encoded_units(1, (HORIZON_MS / 10 + 1) as usize);
    let run = |retain_old_veto: bool| {
        let session = startup_test_session();
        let shared = session.inner.as_ref();
        let q = &shared.playback;
        let p = &shared.playout;
        let route = p.recovery_epoch();
        let mut rx =
            Playback::new(PrimaryDecoder::new().unwrap(), origin).with_protection_floor(100);
        let floor = rx.floor_frames();
        assert_eq!(floor, 28 * FRAMES_PER_MS);
        let mut first_source = None;
        let mut entered = None;
        let mut accepted = 0usize;
        let mut written = 0usize;
        let mut read = 0usize;
        let mut output_frames = 0usize;
        let mut pre_return = None;
        let mut returned_steps = Vec::new();
        let mut tail = Vec::new();

        for ms in 0..=HORIZON_MS {
            let now = origin + Duration::from_millis(ms);
            q.set_demand_worker_test_time(Some(now));
            if ms == 300 {
                // Start both arms with the same previously corroborated hold.
                // Seed only the prior observation, not PCM, cursor, mode or debt.
                // Production growth must add those 96 frames to this live route.
                assert_eq!(rx.measured_hold.route, Some(route));
                let missed = |received: Instant| MissedOriginal {
                    route,
                    deadline: received - Duration::from_millis(2),
                    applied: floor,
                };
                let first = origin + Duration::from_millis(10);
                let second = origin + Duration::from_millis(270);
                assert!(!rx.measured_hold.observe(1, first, missed(first)));
                rx.measured_hold
                    .timely(2, origin + Duration::from_millis(140));
                assert!(rx.measured_hold.observe(3, second, missed(second)));
                assert_eq!(rx.effective_target_extra(), floor + EXTRA);
                assert_eq!(rx.applied_extra, floor);
            }
            let arrivals: &[u64] = match ms {
                800 | 810 => &[],
                CLUSTER_END_MS => &[800, 810, 820],
                _ if ms.is_multiple_of(10) => std::slice::from_ref(&ms),
                _ => &[],
            };
            for &capture_ms in arrivals {
                let seq = capture_ms / 10;
                assert_eq!(seq as usize, accepted);
                let tag = AudioTag {
                    commitment: shared.latency.presentation_admission(
                        shared.audio_evidence.link_generation.load(Ordering::Acquire)),
                    frame: MARKER_FRAME,
                    timing: CaptureTiming {
                        time_ns: (capture_ms + 5) * 1_000_000,
                        uncertainty_ns: 0,
                    },
                };
                assert!(matches!(
                    rx.ingest_record(
                        &frame(seq as usize, 1, &inputs[seq as usize], None),
                        now,
                        Some(tag),
                        false,
                        Some(shared.playback_capacity().1),
                    ),
                    Arrival::Accepted { .. }
                ));
                accepted += 1;
                if rx.schedule.buffered_source {
                    entered.get_or_insert(ms);
                }
            }
            rx.drain_to_route_budget(
                now,
                Some(shared),
                4,
                || shared.playback_capacity(),
                |&token, frames, step| shared.reuse_playback_reserve(token, frames, step),
                |token, pcm, concealed, recovery, tag, state| {
                    assert_eq!(token, route);
                    assert!(!concealed);
                    if ms >= CLUSTER_END_MS {
                        assert!(state.buffered, "native publication left retained mode at {ms} ms");
                    }
                    let accepted = shared.enqueue_decoded_playback(
                        token,
                        pcm,
                        recovery,
                        state,
                        |cursor, samples| {
                            shared.latency.playback.store_decoded(
                                cursor,
                                samples,
                                pcm.len(),
                                tag,
                                shared.latency.epoch.load(Ordering::Acquire),
                                token,
                            );
                        },
                    );
                    assert_eq!(accepted, pcm.len());
                    written += accepted / CHANNELS;
                    Some(token)
                },
            );
            if ms >= CLUSTER_END_MS {
                assert!(rx.schedule.buffered_source, "receiver left retained mode at {ms} ms");
            }
            if rx.feedback_due(now) {
                let before = rx.effective_target_extra();
                let applied = rx.applied_extra;
                let evidence = rx.hold_recovery.originals;
                if retain_old_veto && rx.schedule.buffered_source {
                    // Model only the old blanket veto. All schedule, decoder,
                    // admission, timestamps and release math remain shared.
                    for source in rx.hold_recovery.originals.iter_mut().flatten() {
                        source.release_slack = None;
                    }
                }
                assert!(rx
                    .feedback_for_route(now, route)
                    .is_none_or(|loss| loss == 0));
                let after = rx.effective_target_extra();
                if after < before {
                    assert!(rx.schedule.buffered_source);
                    let receipts = evidence.iter().flatten().map(|slot| slot.received);
                    let span = receipts.clone().max().unwrap() - receipts.min().unwrap();
                    let slack = evidence
                        .iter()
                        .flatten()
                        .map(|slot| {
                            let (source_hold, slack) = slot.release_slack.unwrap();
                            assert_eq!(source_hold, applied);
                            slack
                        })
                        .min()
                        .unwrap();
                    assert!(span >= Duration::from_millis(50));
                    assert!(slack >= frame_duration(applied.saturating_sub(after)));
                    eprintln!("retained hold step at {ms} ms route={route} applied={applied} target={after} span={span:?} minimum_slack={slack:?}");
                    returned_steps.push((ms, before - after));
                }
            }
            if ms.is_multiple_of(4) {
                let mut samples = [0; CALLBACK * CHANNELS];
                let entry = q.demand_callback_entry(CALLBACK);
                let start = q.read_cursor();
                let (rendered, timing, observed) =
                    session.consume_timed_playback(&mut samples, route, entry);
                assert!(observed);
                assert_eq!(rendered.dropped_frames, 0);
                read += q.read_cursor().wrapping_sub(start) / CHANNELS;
                output_frames += CALLBACK;
                if timing.samples != 0 {
                    first_source.get_or_insert(ms);
                }
                if first_source.is_some() {
                    assert_eq!(timing.samples, samples.len());
                    assert!(!rendered.underrun);
                }
                if let Some((frame, tag)) = timing.marker.filter(|_| ms >= HORIZON_MS - 1000) {
                    assert_eq!(tag.route_epoch, route);
                    assert_eq!(
                        rendered.source.unwrap().output_for(tag.cursor).unwrap().0,
                        frame
                    );
                    assert!(frame * CHANNELS + 1 < timing.samples);
                    let ordinal = tag.timing.time_ns / 10_000_000;
                    let age_ns = ms * 1_000_000
                        + frame as u64 * 1_000_000_000 / u64::from(SAMPLE_RATE)
                        - tag.timing.time_ns;
                    tail.push((ordinal, age_ns));
                }
            }
            if ms == 4_000 {
                assert!(rx.schedule.buffered_source);
                assert_eq!(rx.applied_extra, floor + EXTRA);
                pre_return = Some((written, read, q.len() / CHANNELS));
            }
            assert_eq!(written, read + q.len() / CHANNELS);
        }
        assert_eq!(accepted, inputs.len());
        assert_eq!(entered, Some(CLUSTER_END_MS));
        assert!(first_source.is_some_and(|ms| ms < 100));
        assert_eq!(p.recovery_epoch(), route);
        let evidence = rx.take_decode_evidence();
        assert_eq!(evidence.plc_frames, 0);
        assert_eq!(evidence.deadline_misses.slots, 0);
        assert_eq!(evidence.reorder_discarded_slots, 0);
        assert_eq!(evidence.retired_silent_frames, 0);
        assert_eq!(
            evidence.original_frames as usize,
            rx.next.unwrap() as usize * NATIVE
        );
        Witness {
            pre_return: pre_return.unwrap(),
            returned_steps,
            buffered_at_end: rx.schedule.buffered_source,
            hold_at_end: rx.applied_extra,
            written,
            read,
            queued: q.len() / CHANNELS,
            output_frames,
            learned: p.measured_frame_ledger(),
            progressive: p.learned_repayment_research_state().2,
            tail,
        }
    };

    let old = run(true);
    let guarded = run(false);
    eprintln!("retained hold release old={old:?} guarded={guarded:?}");
    assert_eq!(old.pre_return, guarded.pre_return);
    assert!(old.buffered_at_end && guarded.buffered_at_end);
    assert!(old.returned_steps.is_empty());
    assert_eq!(guarded.returned_steps.len(), 2);
    assert_eq!(
        guarded
            .returned_steps
            .iter()
            .map(|&(_, frames)| frames)
            .sum::<usize>(),
        EXTRA
    );
    assert_eq!(
        (old.hold_at_end, guarded.hold_at_end),
        (30 * FRAMES_PER_MS, 28 * FRAMES_PER_MS)
    );
    assert_eq!(old.learned, ([0, 0, 0], 0));
    let ([issued, splice, native], pending) = guarded.learned;
    assert_eq!((issued, pending), (EXTRA, 0));
    assert_eq!(splice + native + guarded.progressive, issued);
    assert_eq!(old.output_frames, guarded.output_frames);
    assert_eq!(old.written, guarded.written);
    assert_eq!(guarded.read, old.read + EXTRA);
    assert_eq!(old.queued, guarded.queued + EXTRA);
    let matched = old
        .tail
        .iter()
        .filter_map(|&(ordinal, old_age)| {
            guarded
                .tail
                .iter()
                .find(|&&(seq, _)| seq == ordinal)
                .map(|&(_, new_age)| old_age as i64 - new_age as i64)
        })
        .collect::<Vec<_>>();
    assert!(matched.len() >= 50);
    assert!(
        matched.iter().all(|&advance| advance >= 1_000_000),
        "the matched native markers must establish a real output-age decrease: {matched:?}"
    );
}

#[test]
fn lc3_old_receipts_cannot_turn_a_feedback_gap_into_healthy_evidence() {
    let start = Instant::now();
    let mut playback = lc3_recent_originals(start, 1, 10, false, false, 50);
    assert_eq!(
        feedback_without_retiming(&mut playback, start + Duration::from_secs(3)),
        Some(0),
    );
    assert_eq!(playback.target_extra, 14 * FRAMES_PER_MS);
}

#[test]
fn lc3_one_fresh_cohort_cannot_fund_two_hold_reductions() {
    let start = Instant::now();
    let mut playback = lc3_recent_originals(start, 1, 10, false, false, 50);
    assert_eq!(
        feedback_without_retiming(&mut playback, start + FEEDBACK_INTERVAL),
        Some(0)
    );
    assert_eq!(playback.target_extra, 13 * FRAMES_PER_MS);
    assert_eq!(
        feedback_without_retiming(&mut playback, start + FEEDBACK_INTERVAL * 2),
        None
    );
    assert_eq!(playback.target_extra, 13 * FRAMES_PER_MS);
}

#[test]
fn lc3_late_original_accepted_before_a_delayed_decode_keeps_the_hold() {
    let start = Instant::now();
    let mut playback = lc3_recent_originals(start, 1, 10, false, false, 50);
    let next_deadline = playback.deadline.unwrap();
    let late_at = next_deadline + Duration::from_millis(8);
    let units = encoded_units(1, 11);
    assert_eq!(
        playback.ingest(&frame(10, 1, &units[10], None), late_at),
        Arrival::Accepted { signal: true },
        "the source has not been decoded, so arrival classification alone is insufficient",
    );
    let mut decoded = 0;
    playback.drain(late_at, |_, concealed| {
        assert!(!concealed);
        decoded += 1;
    });
    assert_eq!(decoded, 1);
    assert_eq!(playback.good, 11);
    assert_eq!(playback.missing, 0);
    assert!(playback.provisional.is_empty());
    assert_eq!(
        feedback_without_retiming(&mut playback, start + FEEDBACK_INTERVAL),
        Some(0),
    );
    assert_eq!(playback.target_extra, 14 * FRAMES_PER_MS);
}

#[test]
fn lc3_unresolved_missing_source_or_pause_tail_cannot_fund_hold_decay() {
    for feedback_ms in [250, 300] {
        let start = Instant::now();
        let mut playback = lc3_recent_originals(start, 1, 10, false, false, 100);
        let missing_at = playback.deadline.unwrap();
        assert_eq!(missing_at, start + Duration::from_millis(222));
        let mut concealed = 0;
        playback.drain(missing_at, |_, missing| {
            assert!(missing);
            concealed += 1;
        });
        assert_eq!(concealed, 1);
        assert_eq!(playback.good, 10);
        assert_eq!(playback.missing, 0);
        assert_eq!(playback.provisional.len(), 1);
        assert_eq!(
            feedback_without_retiming(&mut playback, start + Duration::from_millis(feedback_ms)),
            Some(0),
            "an unconfirmed pause tail must not invent a lost-packet error",
        );
        assert_eq!(playback.target_extra, 14 * FRAMES_PER_MS);
        if feedback_ms == 250 {
            assert_eq!(playback.provisional.len(), 1);
            assert!(playback.unconfirmed_tail.is_empty());
        } else {
            assert!(playback.provisional.is_empty());
            assert_eq!(
                playback
                    .unconfirmed_tail
                    .iter()
                    .copied()
                    .collect::<Vec<_>>(),
                [(10, 1)]
            );
        }
    }

    // A real missing source also renews the hold when there are too few sources
    // to publish a loss percentage. A subsequent fresh clean cohort must not
    // turn that renewal into a mere one-feedback skip.
    let start = Instant::now();
    let units = encoded_units(1, 13);
    let mut playback = playback_with_earned_hold(start);
    playback.decay_at = start;
    for ms in 0..=152 {
        let at = start + Duration::from_millis(ms);
        if let Some(sequence) = match ms {
            50 => Some(0),
            70 => Some(2),
            _ => None,
        } {
            playback.ingest(&frame(sequence, 1, &units[sequence], None), at);
        }
        playback.drain(at, |_, _| {});
    }
    assert!(
        !playback.active(),
        "the finite source has reached its ordinary pause"
    );
    assert_eq!(playback.good, 2);
    assert_eq!(playback.missing, 1);
    assert_eq!(
        feedback_without_retiming(&mut playback, start + FEEDBACK_INTERVAL),
        None,
    );
    assert_eq!(playback.target_extra, 14 * FRAMES_PER_MS);
    assert_eq!(playback.take_lost_packets(), 1);

    for ms in 300..=412 {
        let at = start + Duration::from_millis(ms);
        if ms <= 390 && (ms - 300) % 10 == 0 {
            let sequence = ((ms - 300) / 10 + 3) as usize;
            playback.ingest(&frame(sequence, 1, &units[sequence], None), at);
        }
        playback.drain(at, |_, concealed| assert!(!concealed));
    }
    assert_eq!(playback.good, 10);
    assert!(playback.provisional.is_empty());
    assert!(playback.unconfirmed_tail.is_empty());
    assert_eq!(
        feedback_without_retiming(&mut playback, start + FEEDBACK_INTERVAL * 2),
        Some(0),
    );
    assert_eq!(playback.target_extra, 14 * FRAMES_PER_MS);
}

fn idle_poll(
    playback: &mut Playback,
    at: Instant,
    writable: usize,
) -> Vec<(Vec<i16>, bool, Option<AudioTag>)> {
    let free = std::cell::Cell::new(writable);
    let mut outputs = Vec::new();
    playback.drain_to_output(
        at,
        || {
            (
                (),
                OutputCapacity {
                    staging_advance: 0,
                    writable_frames: free.get(),
                    route_frames: 0,
                    playing_route: None,
                    callback_frames: 0,
                    stable_callback: None,
                },
            )
        },
        |_, _, _| 0,
        |_, pcm, missing, _, tag, _| {
            free.set(free.get().checked_sub(pcm.len() / CHANNELS).unwrap());
            outputs.push((pcm.to_vec(), missing, tag));
        },
    );
    outputs
}

fn empty_after_six_missing(start: Instant, source0: &[u8]) -> Playback {
    let mut playback = Playback::new(PrimaryDecoder::new().unwrap(), start);
    playback.ingest(&frame(0, 1, source0, None), start);
    for sequence in 0..=6 {
        let at = start + JITTER_HOLD + FRAME_TIME * sequence;
        let outputs = idle_poll(&mut playback, at, FRAME_SAMPLES / CHANNELS);
        assert_eq!(outputs.len(), 1);
        assert_eq!(outputs[0].0.len(), FRAME_SAMPLES);
        assert_eq!(outputs[0].1, sequence != 0);
    }
    assert!(!playback.active());
    assert_eq!(playback.next, None);
    let e = playback.take_decode_evidence();
    assert_eq!((e.original_frames, e.plc_frames), (480, 6 * 480));
    playback
}

fn idle_tag(_frame: usize) -> Option<AudioTag> {
    #[cfg(feature = "audio-latency")]
    let tag = Some(AudioTag {
        commitment: Some(crate::latency::PresentationCommitment::for_test()),
        frame: _frame,
        timing: crate::latency::CaptureTiming {
            time_ns: 42_000,
            uncertainty_ns: 4,
        },
    });
    #[cfg(not(feature = "audio-latency"))]
    let tag = None;
    tag
}

fn idle_restart_pair(direct_seven: bool) {
    let units = encoded_units(1, 9);
    let start = Instant::now();
    let mut playback = empty_after_six_missing(start, &units[0]);
    let resumed = start + Duration::from_secs(2);
    let carrier = frame(8, 1, &units[8], Some(&units[7]));
    let tag = idle_tag(37);
    assert_eq!(
        playback.ingest_tagged(&carrier, resumed, tag),
        Arrival::Accepted { signal: true }
    );
    if direct_seven {
        playback.ingest(
            &frame(7, 1, &units[7], None),
            resumed + Duration::from_millis(4),
        );
    }
    let first = resumed + JITTER_HOLD;
    assert_eq!(playback.deadline, Some(first));
    assert!(idle_poll(&mut playback, first - Duration::from_nanos(1), 480).is_empty());
    let first_output = idle_poll(&mut playback, first, 480);
    let second = playback.deadline.unwrap();
    let second_output = idle_poll(&mut playback, second, 480);

    let mut decoder = PrimaryDecoder::new().unwrap();
    let mut reference7 = [0; FRAME_SAMPLES];
    let mut reference8 = [0; FRAME_SAMPLES];
    for (source, pcm) in [(7, &mut reference7), (8, &mut reference8)] {
        assert_eq!(
            decoder.decode_original(PrimaryFormat::Lc3Stereo10, &units[source], pcm),
            1
        );
    }
    ramp(&mut reference7, true);
    assert!(reference7.iter().any(|&sample| sample != 0));
    let e = playback.take_decode_evidence();
    eprintln!(
        "direct7={direct_seven} restart={:?} next={:?} original={} history={} plc={} missing={}",
        first - resumed,
        second - resumed,
        e.original_frames,
        e.history_frames,
        e.plc_frames,
        playback.missing
    );
    assert_eq!((first_output.len(), second_output.len()), (1, 1));
    assert!(
        first_output[0].0.as_slice() == reference7.as_slice(),
        "source 7 PCM and opening ramp"
    );
    assert!(
        second_output[0].0.as_slice() == reference8.as_slice(),
        "source 8 PCM after 7, without a second ramp"
    );
    assert_eq!(
        (first_output[0].1, second_output[0].1),
        (!direct_seven, false)
    );
    assert_eq!((first_output[0].2, second_output[0].2), (None, tag));
    assert_eq!(
        second - first,
        FRAME_TIME
            + if direct_seven {
                DEADLINE_CORRECTION
            } else {
                Duration::ZERO
            }
    );
    assert_eq!(playback.next, Some(9));
    assert_eq!(e.original_frames, if direct_seven { 960 } else { 480 });
    assert_eq!(e.history_frames, if direct_seven { 0 } else { 480 });
    assert_eq!((e.repeat_frames, e.plc_frames), (0, 0));
    // A later primary confirms the old six-slot gap. Only a missing native 7
    // may contribute a seventh loss, even though its waveform was repaired.
    playback.finalize_missing(second + LATE_GRACE);
    assert_eq!(playback.take_lost_packets(), 6 + u64::from(!direct_seven));
    assert_eq!(e.deadline_misses.slots, 6 + u64::from(!direct_seven));
}

#[test]
fn idle_restart_renders_unplayed_carried_source_before_its_carrier() {
    idle_restart_pair(false);
}

#[test]
fn idle_restart_uses_direct_predecessor_arriving_during_existing_hold() {
    idle_restart_pair(true);
}

#[test]
fn idle_restart_history_requires_an_unplayed_speculative_frontier() {
    let units = encoded_units(1, 9);
    let start = Instant::now();
    let resumed = start + Duration::from_secs(2);
    let room = FRAME_SAMPLES / CHANNELS;
    // Native 1 may still restart after speculative PLC. History for a source
    // already presented as PLC does not rewind the presentation cursor.
    for seq in [1, 2, 7] {
        let mut rx = empty_after_six_missing(start, &units[0]);
        let history = (seq != 1).then(|| units[seq - 1].as_slice());
        rx.ingest(&frame(seq, 1, &units[seq], history), resumed);
        assert_eq!(rx.next, Some(seq as u64));
        assert_eq!(idle_poll(&mut rx, resumed + JITTER_HOLD, room).len(), 1);
        assert_eq!(rx.take_decode_evidence().history_frames, 0);
    }
    let mut rx = empty_after_six_missing(start, &units[0]);
    let older = frame_with_history(8, 1, &units[8], &[(2, &units[6])]);
    rx.ingest(&older, resumed);
    assert_eq!(rx.next, Some(8));
    let carrier = frame(8, 1, &units[8], Some(&units[7]));
    let mut rx = empty_after_six_missing(start, &units[0]);
    rx.reset(resumed);
    rx.ingest(&carrier, resumed);
    assert_eq!(rx.next, Some(8));
    // Expire accepted 6 at a full sink, establishing an explicit boundary 7.
    let mut rx = Playback::new(PrimaryDecoder::new().unwrap(), start);
    rx.ingest(&frame(6, 1, &units[6], None), start);
    assert!(idle_poll(&mut rx, start + Duration::from_millis(125), 0).is_empty());
    assert!(!rx.active());
    assert_eq!(rx.next, Some(7));
    rx.ingest(&carrier, resumed);
    assert_eq!(rx.next, Some(8));
    // Expiry without a primary also stops the timer. No speculative tail
    // reached the output in this case.
    let mut rx = Playback::new(PrimaryDecoder::new().unwrap(), start);
    rx.ingest(&frame(6, 1, &units[6], None), start);
    assert_eq!(idle_poll(&mut rx, start + JITTER_HOLD, room).len(), 1);
    assert!(idle_poll(&mut rx, start + Duration::from_millis(143), 0).is_empty());
    assert!(!rx.active());
    assert_eq!(rx.next, None);
    rx.ingest(&carrier, resumed);
    assert_eq!(rx.next, Some(8));
}

#[test]
fn idle_restart_drops_expired_carried_source_when_capacity_returns() {
    let units = encoded_units(1, 9);
    let start = Instant::now();
    let mut rx = empty_after_six_missing(start, &units[0]);
    let resumed = start + Duration::from_secs(2);
    rx.ingest(&frame(8, 1, &units[8], Some(&units[7])), resumed);
    assert_eq!(rx.blocks[0].expires, resumed + Duration::from_millis(124));
    assert!(idle_poll(&mut rx, resumed + JITTER_HOLD, 479).is_empty());
    assert!(idle_poll(&mut rx, resumed + Duration::from_millis(125), 960).is_empty());
    assert!(!rx.active());
    let e = rx.take_decode_evidence();
    assert_eq!(
        (e.original_frames, e.history_frames, e.plc_frames),
        (0, 0, 0)
    );
    assert_eq!(e.direct_expiry_discarded_slots, 1);
}

#[test]
fn idle_restart_undecodable_history_leaves_carrier_at_its_original_due() {
    let units = encoded_units(1, 9);
    let start = Instant::now();
    let resumed = start + Duration::from_secs(2);
    let mut rx = empty_after_six_missing(start, &units[0]);
    let mut direct = empty_after_six_missing(start, &units[0]);
    let damaged = vec![0xff; units[7].len()];
    let mut incomplete = frame(8, 1, &units[8], Some(&damaged));
    incomplete.pop();
    assert_eq!(rx.ingest(&incomplete, resumed), Arrival::Ignored);
    assert!(!rx.active());
    let tag = idle_tag(400);
    rx.ingest_tagged(&frame(8, 1, &units[8], Some(&damaged)), resumed, tag);
    direct.ingest_tagged(&frame(8, 1, &units[8], None), resumed, tag);
    let due = resumed + JITTER_HOLD;
    let observed = idle_poll(&mut rx, due, 480);
    let expected = idle_poll(&mut direct, due, 480);
    assert_eq!((observed.len(), expected.len()), (1, 1));
    assert!(observed == expected);
    assert_eq!(observed[0].2, tag);
    assert_eq!(rx.next, Some(9));
    assert_eq!(rx.deadline, direct.deadline);
    let evidence = rx.take_decode_evidence();
    assert_eq!(
        (
            evidence.original_frames,
            evidence.history_frames,
            evidence.plc_frames
        ),
        (480, 0, 0)
    );
    assert_eq!(rx.take_lost_packets(), 7);
}

#[test]
fn lc3_small_earned_hold_spans_recurring_late_originals_then_releases() {
    const COUNT: usize = 1250;
    const SPIKES: [usize; 3] = [20, 381, 742];
    let units = encoded_units(1, COUNT);
    let start = Instant::now();
    let capacity = OutputCapacity {
        staging_advance: 0,
        writable_frames: OUTPUT_CEILING - crate::PLAYOUT_TARGET_FRAMES,
        route_frames: crate::PLAYOUT_TARGET_FRAMES,
        playing_route: Some(1),
        callback_frames: 0,
        stable_callback: None,
    };
    // Vary only the receipt times of identical native records. A missing
    // receipt denotes a real erasure without any late original.
    for spike_delay in [Some(9_u64), Some(0), None] {
        let mut rx = Playback::new(PrimaryDecoder::new().unwrap(), start);
        let mut decoder = PrimaryDecoder::new().unwrap();
        decoder.reset();
        let mut published = 0;
        let mut late = 0;
        let mut concealed = 0;
        let mut peak_hold = 0;
        let mut last_held_ms = None;
        for ms in 0..(COUNT as u64 * 10) {
            let now = start + Duration::from_millis(ms);
            let seq = (ms / 10) as usize;
            let erased = spike_delay.is_none() && (20..900).contains(&seq) && seq % 10 == 0;
            let arrival_offset = if erased {
                None
            } else if SPIKES.contains(&seq) {
                Some(spike_delay.unwrap_or(0))
            } else {
                Some(0)
            };
            if Some(ms % 10) == arrival_offset {
                let received = rx.ingest_record(
                    &frame(seq, 1, &units[seq], None),
                    now,
                    None,
                    false,
                    Some(capacity),
                );
                late += usize::from(received == Arrival::Late);
            }
            rx.drain_to_output(
                now,
                || ((), capacity),
                |_, _, _| 0,
                |(), pcm, missing, _, _, _| {
                    let seq = published;
                    published += 1;
                    let mut reference = [0; FRAME_SAMPLES];
                    if missing {
                        decoder.decode_plc(&mut reference);
                        concealed += 1;
                    } else {
                        assert_eq!(
                            decoder.decode_original(
                                PrimaryFormat::Lc3Stereo10,
                                &units[seq],
                                &mut reference
                            ),
                            1
                        );
                    }
                    if SPIKES.contains(&seq) {
                        let expected_missing = (spike_delay.is_none() && seq % 10 == 0)
                            || (spike_delay == Some(9) && seq == SPIKES[0]);
                        assert_eq!(
                            missing, expected_missing,
                            "source {seq}, delay {spike_delay:?}"
                        );
                        assert_eq!(
                            pcm,
                            reference.as_slice(),
                            "source {seq}, delay {spike_delay:?}"
                        );
                        let extra = if spike_delay == Some(9) && seq != SPIKES[0] {
                            2
                        } else {
                            0
                        };
                        assert_eq!(ms, seq as u64 * 10 + 8 + extra);
                    }
                },
            );
            rx.feedback(now);
            peak_hold = peak_hold.max(rx.target_extra);
            if rx.applied_extra > 0 {
                last_held_ms = Some(ms);
            }
        }
        let earned = spike_delay == Some(9);
        assert_eq!(peak_hold, if earned { 2 * FRAMES_PER_MS } else { 0 });
        assert_eq!(late, usize::from(earned));
        assert_eq!(
            concealed,
            if spike_delay.is_none() {
                88
            } else {
                usize::from(earned)
            }
        );
        assert_eq!(published, COUNT);
        if earned {
            assert!(last_held_ms.is_some_and(|ms| (11400..12_200).contains(&ms)));
        } else {
            assert!(last_held_ms.is_none());
        }
        eprintln!("spike_delay={spike_delay:?} late={late} plc={concealed} peak_extra_frames={peak_hold} last_applied_extra_ms={last_held_ms:?}");
        assert_eq!((rx.target_extra, rx.applied_extra), (0, 0));
    }
}

mod restart;

#[test]
fn stereo_twenty_ms_repeat_before_ten_ms_successor_preserves_pcm() {
    let units = encoded_units(1, 5);
    let warm = units[..2].concat();
    let target = units[2..4].concat();
    let packet = |seq, next, format, payload: &[u8]| {
        [
            typed_header(seq, true, next, format, false).as_slice(),
            payload,
        ]
        .concat()
    };
    let first = packet(0, 2, PrimaryFormat::Lc3Stereo20, &warm);
    let second = packet(2, 1, PrimaryFormat::Lc3Stereo20, &target);
    let successor = packet(4, 1, PrimaryFormat::Lc3Stereo10, &units[4]);
    let start = Instant::now();
    let accepted = Arrival::Accepted { signal: true };
    let mut intact = Playback::new(PrimaryDecoder::new().unwrap(), start);
    let mut repeat = Playback::new(PrimaryDecoder::new().unwrap(), start);
    let mut missing = Playback::new(PrimaryDecoder::new().unwrap(), start);
    let mut reference = PrimaryDecoder::new().unwrap();
    let mut long = [0; MAX_SAMPLES];
    assert_eq!(
        reference.decode_original(PrimaryFormat::Lc3Stereo20, &warm, &mut long),
        3
    );
    for rx in [&mut intact, &mut repeat, &mut missing] {
        assert_eq!(rx.ingest(&first, start), accepted);
        assert!(!render_next(rx).1);
    }
    let arrival = intact.deadline.unwrap() - Duration::from_millis(1);
    assert_eq!(intact.ingest(&second, arrival), accepted);
    assert_eq!(
        repeat.ingest_repeat(&second, arrival, None),
        Arrival::Repeat
    );
    for rx in [&mut intact, &mut repeat, &mut missing] {
        assert_eq!(rx.ingest(&successor, arrival), accepted);
    }
    let (expected, _) = render_next(&mut intact);
    assert_eq!(expected.len(), MAX_SAMPLES);
    for lane in 0..CHANNELS {
        assert!(expected[lane..]
            .iter()
            .step_by(CHANNELS)
            .any(|v| v.unsigned_abs() > 1000));
    }
    assert_eq!(render_next(&mut repeat).0, expected);
    reference.decode_plc(&mut long);
    let concealed = render_next(&mut missing);
    assert!(concealed.1);
    assert_eq!(concealed.0, long);
    let next = render_next(&mut intact);
    assert_eq!(next.0.len(), FRAME_SAMPLES);
    assert!(!next.1);
    assert_eq!(render_next(&mut repeat), next);
    let mut short = [0; FRAME_SAMPLES];
    assert_eq!(
        reference.decode_original(PrimaryFormat::Lc3Stereo10, &units[4], &mut short),
        1
    );
    assert_eq!(render_next(&mut missing), (short.to_vec(), false));
    for (rx, original, repeated, plc) in [
        (&mut intact, 2400, 0, 0),
        (&mut repeat, 1440, 960, 0),
        (&mut missing, 1440, 0, 960),
    ] {
        let evidence = rx.take_decode_evidence();
        assert_eq!(
            (
                evidence.original_frames,
                evidence.repeat_frames,
                evidence.plc_frames
            ),
            (original, repeated, plc)
        );
    }
}
