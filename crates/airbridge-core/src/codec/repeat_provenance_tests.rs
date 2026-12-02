use super::*;

const FRAMES: u64 = (FRAME_SAMPLES / CHANNELS) as u64;
const FORMAT: PrimaryFormat = PrimaryFormat::Lc3Stereo10;

fn units(count: usize) -> Vec<Vec<u8>> {
    let mut encoder = crate::lc3::Encoder::new().unwrap();
    (0..count)
        .map(|slot| {
            let mut pcm = [0; FRAME_SAMPLES];
            for (i, frame) in pcm.chunks_exact_mut(CHANNELS).enumerate() {
                let t = std::f32::consts::TAU * (slot * FRAMES as usize + i) as f32
                    / SAMPLE_RATE as f32;
                frame[0] = (8_000.0 * (379.0 * t).sin()) as i16;
                frame[1] = (7_500.0 * (941.0 * t).sin()) as i16;
            }
            let mut encoded = vec![0; 60];
            assert!(encoder.encode(CHANNELS, &pcm, &mut encoded));
            encoded
        })
        .collect()
}

fn packet(seq: usize, current: &[u8], previous: Option<&[u8]>) -> Vec<u8> {
    let mut body = typed_header(seq as u64, true, 1, FORMAT, previous.is_some()).to_vec();
    if previous.is_some() {
        body.push(1);
    }
    body.extend_from_slice(current);
    if let Some(prior) = previous {
        assert_eq!(prior.len(), current.len());
        body.extend_from_slice(prior);
    }
    body
}

fn render_at(playback: &mut Playback, now: Instant) -> (Vec<i16>, bool, Option<AudioTag>) {
    let mut block = None;
    playback.drain_tagged(
        now,
        || (),
        |(), pcm, missing, _, mark| {
            assert!(block.is_none(), "multiple outputs for one due interval");
            block = Some((pcm.to_vec(), missing, mark));
        },
    );
    block.unwrap()
}

fn render(playback: &mut Playback) -> (Vec<i16>, bool, Option<AudioTag>) {
    let deadline = playback.deadline.unwrap();
    render_at(playback, deadline)
}

#[cfg(feature = "audio-latency")]
fn source_tag() -> Option<AudioTag> {
    Some(AudioTag {
        frame: 31,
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
fn timely_repeat_recovers_pcm_and_preserves_original_loss_and_stage_timing() {
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    enum Scenario {
        Pristine,
        RepeatOnly,
        OriginalAfterRender,
        OriginalAfterDeadlineBeforeRender,
        Neither,
    }
    use Scenario::*;

    // Slot 25 is sampled by the codec stage timer. Subsequent source audio
    // confirms an active stream even when neither transmission arrived.
    const TARGET: usize = 25;
    let encoded = units(28);
    let marked = source_tag();
    for delivery in [
        Pristine,
        RepeatOnly,
        OriginalAfterRender,
        OriginalAfterDeadlineBeforeRender,
        Neither,
    ] {
        let start = Instant::now();
        let mut original = Playback::new(PrimaryDecoder::new().unwrap(), start);
        let mut test = Playback::new(PrimaryDecoder::new().unwrap(), start);
        let mut source_marks = 0;
        for (seq, unit) in encoded.iter().enumerate() {
            let at = start + FRAME_TIME * (seq as u32);
            let primary = packet(seq, unit, None);
            let tag = if seq == TARGET { marked } else { None };
            let accepted = Arrival::Accepted { signal: true };
            assert_eq!(original.ingest_tagged(&primary, at, tag), accepted);
            if seq != TARGET || delivery == Pristine {
                assert_eq!(test.ingest_tagged(&primary, at, tag), accepted);
            } else if delivery != Neither {
                test.ingest_repeat(&primary, at + Duration::from_millis(3), tag);
                test.ingest_repeat(&primary, at + Duration::from_millis(4), tag);
            }
            let due = test.deadline.unwrap();
            let output_time = if delivery == OriginalAfterDeadlineBeforeRender && seq == TARGET {
                let late = due + Duration::from_millis(1);
                test.ingest_tagged(&primary, late, tag);
                late
            } else {
                due
            };
            let (reference, _, _) = render(&mut original);
            let (actual, _, observed_tag) = render_at(&mut test, output_time);
            source_marks += usize::from(observed_tag.is_some());
            let expected_tag = if delivery == Neither { None } else { tag };
            assert_eq!(observed_tag, expected_tag, "{delivery:?} at {seq}");
            if delivery != Neither || seq < TARGET {
                assert_eq!(actual, reference, "{delivery:?} at slot {seq}");
            } else if seq == TARGET {
                assert_ne!(
                    actual, reference,
                    "concealment must differ from genuine source PCM"
                );
            }
            if seq == TARGET {
                let last_primary = test.decode_evidence.primary_timing.as_ref().unwrap();
                let expected_source_arrival = if delivery == Pristine { at } else { start };
                assert_eq!(last_primary.received_at, expected_source_arrival);
                if delivery == OriginalAfterRender {
                    assert_eq!(
                        test.ingest_tagged(&primary, due + Duration::from_millis(1), tag),
                        Arrival::Ignored
                    );
                } else if delivery == Neither {
                    assert_eq!(
                        test.ingest_repeat(&primary, due + Duration::from_millis(1), tag),
                        Arrival::Ignored,
                        "a repeat after concealment cannot clear a pending original loss"
                    );
                }
            }
        }
        assert_eq!(
            source_marks,
            usize::from(marked.is_some() && delivery != Neither)
        );
        let presentation_miss = u64::from(delivery != Pristine);
        let repeat = u64::from(!matches!(delivery, Pristine | Neither));
        let evidence = test.take_decode_evidence();
        assert_eq!(
            evidence.original_frames,
            FRAMES * (encoded.len() as u64 - presentation_miss)
        );
        assert_eq!(evidence.fec_frames, repeat * FRAMES);
        assert_eq!(evidence.repeat_frames, repeat * FRAMES);
        assert_eq!(evidence.history_frames, 0);
        assert_eq!(evidence.repair_after_deadline_frames, 0);
        assert_eq!(evidence.plc_frames, (presentation_miss - repeat) * FRAMES);
        assert_eq!(evidence.deadline_misses.slots, presentation_miss);
        // Both late originals arrive one millisecond after due, within raw-rate
        // grace, while the repeat still owns presentation at the deadline.
        let matured_transport_loss = u64::from(matches!(delivery, RepeatOnly | Neither));
        assert_eq!(
            test.feedback(start + Duration::from_millis(400)),
            Some((matured_transport_loss * 1000 / encoded.len() as u64) as u16),
            "{delivery:?}"
        );
        assert_eq!(test.take_lost_packets(), presentation_miss);
    }
}

#[test]
fn deferred_matching_original_counts_at_its_own_deadline() {
    let encoded = units(3);
    let start = Instant::now();
    let mut intact = Playback::new(PrimaryDecoder::new().unwrap(), start);
    let mut test = Playback::new(PrimaryDecoder::new().unwrap(), start);
    let warm = packet(0, &encoded[0], None);
    for playback in [&mut intact, &mut test] {
        playback.ingest(&warm, start);
    }
    assert_eq!(render(&mut test), render(&mut intact));

    let previous = packet(1, &encoded[1], None);
    for playback in [&mut intact, &mut test] {
        playback.ingest(&previous, start + FRAME_TIME);
    }
    let previous_due = test.deadline.unwrap();
    let current = packet(2, &encoded[2], None);
    let tag = source_tag();
    assert_eq!(
        test.ingest_repeat(&current, previous_due - Duration::from_millis(1), tag),
        Arrival::Repeat
    );
    let original_at = previous_due + Duration::from_millis(1);
    assert_eq!(
        test.ingest_tagged(&current, original_at, tag),
        Arrival::Ignored,
        "the current slot has no resolved deadline until the worker renders the previous slot"
    );
    intact.ingest_tagged(&current, original_at, tag);
    assert_eq!(
        render_at(&mut test, original_at),
        render_at(&mut intact, original_at)
    );
    assert!(original_at < test.deadline.unwrap());
    assert_eq!(render(&mut test), render(&mut intact));
    let evidence = test.take_decode_evidence();
    assert_eq!(evidence.upgraded_signal_packets, 1);
    assert_eq!(evidence.original_frames, 3 * FRAMES);
    assert_eq!(evidence.fec_frames, 0);
    assert_eq!(evidence.plc_frames, 0);
    assert_eq!(evidence.deadline_misses.slots, 0);
    assert_eq!(test.take_lost_packets(), 0);
}

#[test]
fn primary_and_repeat_arrival_order_preserves_paid_history_and_one_source_mark() {
    let encoded = units(4);
    let tag = source_tag();
    for repeat_first in [true, false] {
        let start = Instant::now();
        let mut intact = Playback::new(PrimaryDecoder::new().unwrap(), start);
        let mut test = Playback::new(PrimaryDecoder::new().unwrap(), start);
        let first = packet(0, &encoded[0], None);
        intact.ingest(&first, start);
        test.ingest(&first, start);
        assert_eq!(render(&mut test), render(&mut intact));
        let deadline = test.deadline.unwrap();
        let original = packet(2, &encoded[2], Some(&encoded[1]));
        let repeat = packet(2, &encoded[2], None);
        let earlier = deadline - Duration::from_millis(2);
        let later = deadline - Duration::from_millis(1);
        intact.ingest(&packet(1, &encoded[1], None), start + FRAME_TIME);
        intact.ingest_tagged(&repeat, later, tag);
        if repeat_first {
            test.ingest_repeat(&repeat, earlier, tag);
            test.ingest_tagged(&original, later, tag);
        } else {
            test.ingest_tagged(&original, earlier, tag);
            test.ingest_repeat(&repeat, later, tag);
        }
        let (previous, missing, old_tag) = render(&mut test);
        assert!(missing);
        assert_eq!(old_tag, None);
        assert_eq!(previous, render(&mut intact).0);
        let carrier = render(&mut test);
        assert_eq!(carrier, render(&mut intact));
        assert!(!carrier.1);
        assert_eq!(carrier.2, tag);
        let successor = packet(3, &encoded[3], None);
        for playback in [&mut intact, &mut test] {
            playback.ingest(&successor, start + FRAME_TIME * 3);
        }
        assert_eq!(render(&mut test), render(&mut intact));
        let evidence = test.take_decode_evidence();
        assert_eq!(evidence.original_frames, 3 * FRAMES);
        assert_eq!(evidence.fec_frames, FRAMES);
        assert_eq!(evidence.repeat_frames, 0);
        assert_eq!(evidence.history_frames, FRAMES);
        assert_eq!(evidence.repair_after_deadline_frames, 0);
        assert_eq!(evidence.plc_frames, 0);
        assert_eq!(evidence.deadline_misses.slots, 1);
    }
}

#[test]
fn exact_repair_provenance_keeps_late_carriers_separate_from_timely_repair() {
    let encoded = units(3);
    for history in [false, true] {
        for late in [false, true] {
            let start = Instant::now();
            let mut rx = Playback::new(PrimaryDecoder::new().unwrap(), start);
            rx.ingest(&packet(0, &encoded[0], None), start);
            render(&mut rx);
            rx.take_decode_evidence();
            let deadline = rx.deadline.unwrap();
            let arrival = if late {
                deadline + Duration::from_micros(1)
            } else {
                deadline - Duration::from_micros(1)
            };
            if history {
                // The earlier repeat has no predecessor data. Its timestamp
                // must not make a late original's embedded history look timely.
                rx.ingest_repeat(
                    &packet(2, &encoded[2], None),
                    deadline - Duration::from_micros(2),
                    None,
                );
                rx.ingest(&packet(2, &encoded[2], Some(&encoded[1])), arrival);
            } else {
                let body = packet(1, &encoded[1], None);
                assert_eq!(rx.ingest_repeat(&body, arrival, None), Arrival::Repeat);
                assert_eq!(rx.ingest_repeat(&body, arrival, None), Arrival::Ignored);
            }
            // A late worker still has this source pending; valid recovered PCM
            // must not imply that its carrier met the scheduled source deadline.
            render_at(&mut rx, deadline.max(arrival));
            let evidence = rx.take_decode_evidence();
            assert_eq!(evidence.original_frames, 0);
            assert_eq!(evidence.fec_frames, FRAMES);
            assert_eq!(evidence.repeat_frames, u64::from(!history) * FRAMES);
            assert_eq!(evidence.history_frames, u64::from(history) * FRAMES);
            assert_eq!(
                evidence.repair_after_deadline_frames,
                u64::from(late) * FRAMES
            );
            assert_eq!(evidence.plc_frames, 0);
            assert_eq!(evidence.deadline_misses.slots, 1);
        }
    }
}

#[test]
fn conflicting_copy_and_malformed_upgrade_cannot_change_queued_audio() {
    let encoded = units(3);
    let tag = source_tag();
    for original_present in [true, false] {
        let start = Instant::now();
        let mut intact = Playback::new(PrimaryDecoder::new().unwrap(), start);
        let mut test = Playback::new(PrimaryDecoder::new().unwrap(), start);
        let warm = packet(0, &encoded[0], None);
        intact.ingest(&warm, start);
        test.ingest(&warm, start);
        assert_eq!(render(&mut intact), render(&mut test));
        let current = packet(1, &encoded[1], None);
        let arrival = start + FRAME_TIME;
        intact.ingest_tagged(&current, arrival, tag);
        let duplicate = arrival + Duration::from_millis(1);
        if original_present {
            test.ingest_tagged(&current, arrival, tag);
            let wrong_audio = packet(1, &encoded[2], None);
            assert_eq!(
                test.ingest_repeat(&wrong_audio, duplicate, None),
                Arrival::Ignored
            );
        } else {
            test.ingest_repeat(&current, arrival, tag);
            let mut malformed = typed_header(1, true, 1, FORMAT, true).to_vec();
            malformed.extend_from_slice(&[0x40, 0]);
            assert_eq!(
                test.ingest_tagged(&malformed, duplicate, None),
                Arrival::Ignored
            );
        }
        let (pcm, _, observed_tag) = render(&mut test);
        assert_eq!(pcm, render(&mut intact).0);
        assert_eq!(observed_tag, tag);
        let evidence = test.take_decode_evidence();
        assert_eq!(
            evidence.original_frames,
            FRAMES * (1 + u64::from(original_present))
        );
        assert_eq!(evidence.fec_frames, FRAMES * u64::from(!original_present));
        assert_eq!(evidence.plc_frames, 0);
    }
}

#[path = "grace_render_tests.rs"]
mod grace_render_tests;
