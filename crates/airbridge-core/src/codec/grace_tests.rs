use super::*;

const SOURCE_FRAMES: u64 = (FRAME_SAMPLES / CHANNELS) as u64;

fn playing_capacity() -> OutputCapacity {
    OutputCapacity {
        staging_advance: 0,
        writable_frames: 2 * FRAME_SAMPLES / CHANNELS,
        route_frames: 25 * FRAMES_PER_MS,
        playing_route: Some(0),
        callback_frames: 0,
        stable_callback: None,
    }
}

fn poll(rx: &mut Playback, at: Instant) -> Option<(Vec<i16>, bool)> {
    let mut block = None;
    rx.drain_to_output(
        at,
        || ((), playing_capacity()),
        |_, _, _| 0,
        |(), pcm, missing, _, _, _| {
            assert!(block.is_none(), "one due source per test poll");
            block = Some((pcm.to_vec(), missing));
        },
    );
    block
}

fn warm(start: Instant, units: &[Vec<u8>], protected: bool, extra_ms: usize) -> Playback {
    let mut rx = Playback::new(PrimaryDecoder::new().unwrap(), start);
    rx.applied_extra = extra_ms * FRAMES_PER_MS;
    rx.target_extra = rx.applied_extra;
    let first = frame(0, 1, &units[0], None);
    let second = frame(1, 1, &units[1], protected.then_some(units[0].as_slice()));
    let accepted = Arrival::Accepted { signal: true };
    assert_eq!(rx.ingest(&first, start), accepted);
    let second_at = start + FRAME_TIME;
    let first_due = start + rx.hold();
    if second_at < first_due {
        assert_eq!(rx.ingest(&second, second_at), accepted);
    }
    assert!(poll(&mut rx, first_due - Duration::from_nanos(1)).is_none());
    assert!(!poll(&mut rx, first_due).unwrap().1);
    if second_at >= first_due {
        assert_eq!(rx.ingest(&second, second_at), accepted);
    }
    let second_due = second_at + rx.hold();
    assert!(poll(&mut rx, second_due - Duration::from_nanos(1)).is_none());
    assert!(!poll(&mut rx, second_due).unwrap().1);
    assert_eq!(rx.next, Some(2));
    rx.take_decode_evidence();
    rx
}

#[test]
fn funded_carrier_recovers_pcm_only_before_the_hole_is_committed() {
    let start = Instant::now();
    let sources = encoded_units(1, 4);
    let original = frame(2, 1, &sources[2], None);
    let carrier = frame(3, 1, &sources[3], Some(&sources[2]));
    // Both preceding sources were plain. The arriving carrier is the first
    // record in this stream that actually pays for predecessor history.
    let mut reference = warm(start, &sources, false, 0);
    let due = reference.deadline.unwrap();
    reference.ingest(&original, start + FRAME_TIME * 2);
    let source_pcm = poll(&mut reference, due).unwrap().0;
    reference.ingest(&carrier, start + FRAME_TIME * 3);
    let next_pcm = poll(&mut reference, due + FRAME_TIME).unwrap().0;

    let cutoff = due + Duration::from_millis(4);
    // The first two carriers arrive 10 and 11 ms after the absent source.
    for (at, poll_before_intake, recovered) in [
        (due + Duration::from_millis(2), false, true),
        (due + Duration::from_millis(3), false, true),
        (cutoff, false, true),
        (cutoff, true, false),
        (cutoff + Duration::from_nanos(1), false, true),
        (cutoff + Duration::from_millis(1), false, true),
        (cutoff + Duration::from_millis(1), true, false),
    ] {
        let mut rx = warm(start, &sources, false, 0);
        assert!(poll(&mut rx, due).is_none());
        assert_eq!(rx.next_wake(), Some(cutoff));

        let duplicate = frame(1, 1, &sources[1], Some(&sources[0]));
        let intermediate = due + Duration::from_millis(1);
        assert_eq!(rx.ingest(&duplicate, intermediate), Arrival::Ignored);
        assert!(poll(&mut rx, intermediate).is_none());
        assert_eq!(rx.next_wake(), Some(cutoff));

        let committed = if poll_before_intake {
            Some(poll(&mut rx, cutoff).unwrap())
        } else {
            None
        };
        assert_eq!(rx.ingest(&carrier, at), Arrival::Accepted { signal: true });
        let (actual, missing) = committed.unwrap_or_else(|| poll(&mut rx, at).unwrap());
        assert!(missing);
        assert_eq!(actual == source_pcm, recovered);
        assert!(poll(&mut rx, at).is_none(), "the slot was already rendered");
        assert_eq!(rx.next, Some(3));
        assert_eq!(rx.deadline, Some(due + FRAME_TIME));
        let evidence = rx.take_decode_evidence();
        assert_eq!(evidence.original_frames, 0);
        assert_eq!(evidence.fec_frames, u64::from(recovered) * SOURCE_FRAMES);
        assert_eq!(evidence.history_frames, evidence.fec_frames);
        assert_eq!(evidence.repair_after_deadline_frames, evidence.fec_frames);
        assert_eq!(evidence.plc_frames, u64::from(!recovered) * SOURCE_FRAMES);
        assert_eq!(evidence.deadline_misses.slots, 1);
        let (successor, missing) = poll(&mut rx, due + FRAME_TIME).unwrap();
        assert!(!missing);
        if recovered {
            assert_eq!(successor, next_pcm);
        }
    }
}

#[test]
fn whole_predecessor_width_limits_wait_without_delaying_healthy_audio() {
    let start = Instant::now();
    // Stereo unit widths are even. Two 118-byte units plus a history mask fit
    // the 240-byte body; two 120-byte units already exceed it.
    for (width, fits) in [(118, true), (120, false), (200, false)] {
        let mut encoder = crate::lc3::Encoder::new().unwrap();
        let units: Vec<_> = (0..4)
            .map(|i| {
                let mut bytes = vec![0; width];
                assert!(encoder.encode(CHANNELS, &source_pcm(i), &mut bytes));
                bytes
            })
            .collect();
        let mut healthy = warm(start, &units, false, 0);
        let due = healthy.deadline.unwrap();
        let plain = frame(2, 1, &units[2], None);
        healthy.ingest(&plain, start + FRAME_TIME * 2);
        assert!(poll(&mut healthy, due - Duration::from_nanos(1)).is_none());
        assert!(!poll(&mut healthy, due).unwrap().1);
        assert_eq!(
            healthy.take_decode_evidence().original_frames,
            SOURCE_FRAMES
        );

        let mut missing = warm(start, &units, false, 0);
        let decision = if fits {
            assert!(poll(&mut missing, due).is_none());
            let cutoff = due + Duration::from_millis(4);
            assert_eq!(missing.next_wake(), Some(cutoff));
            cutoff
        } else {
            due
        };
        assert!(poll(&mut missing, decision).unwrap().1);
        let evidence = missing.take_decode_evidence();
        assert_eq!(
            (evidence.fec_frames, evidence.plc_frames),
            (0, SOURCE_FRAMES)
        );
    }
}

#[test]
fn a_plain_successor_ends_the_wait_and_later_history_cannot_rewind() {
    let start = Instant::now();
    let units = encoded_units(1, 5);
    let mut rx = warm(start, &units, false, 0);
    let due = rx.deadline.unwrap();
    assert!(poll(&mut rx, due).is_none());
    let plain = frame(3, 1, &units[3], None);
    let arrival = due + Duration::from_millis(2);
    rx.ingest(&plain, arrival);
    assert!(poll(&mut rx, arrival).unwrap().1);
    let evidence = rx.take_decode_evidence();
    assert_eq!(
        (evidence.fec_frames, evidence.plc_frames),
        (0, SOURCE_FRAMES)
    );
    assert!(!poll(&mut rx, due + FRAME_TIME).unwrap().1);
    let age_two = frame_with_history(4, 1, &units[4], &[(2, &units[2])]);
    rx.ingest(&age_two, start + FRAME_TIME * 4);
    assert!(!poll(&mut rx, due + FRAME_TIME * 2).unwrap().1);
    let evidence = rx.take_decode_evidence();
    assert_eq!(evidence.fec_frames, 0);
    assert_eq!(evidence.original_frames, SOURCE_FRAMES * 2);
}

#[test]
fn active_receive_hold_limits_grace_to_the_first_missing_unit() {
    let sources = encoded_units(1, 3);
    let start = Instant::now();
    for (extra_ms, grace_ms) in [(0, 4), (3, 1), (4, 0), (8, 0)] {
        let mut rx = warm(start, &sources, false, extra_ms);
        let due = rx.deadline.unwrap();
        if grace_ms > 0 {
            assert!(poll(&mut rx, due).is_none());
            assert_eq!(rx.next_wake(), Some(due + Duration::from_millis(grace_ms)));
        }
        assert!(
            poll(&mut rx, due + Duration::from_millis(grace_ms))
                .unwrap()
                .1
        );
        assert_eq!(rx.deadline, Some(due + FRAME_TIME));
        assert!(poll(&mut rx, due + FRAME_TIME).unwrap().1);
        let evidence = rx.take_decode_evidence();
        assert_eq!(evidence.plc_frames, 2 * SOURCE_FRAMES);
        assert_eq!(evidence.fec_frames, 0);
    }
}

#[test]
fn age_two_history_is_used_if_already_queued_at_the_actual_decision() {
    let sources = encoded_units(1, 5);
    let start = Instant::now();
    let mut direct = warm(start, &sources, true, 0);
    let due = direct.deadline.unwrap();
    direct.ingest(
        &frame(2, 1, &sources[2], None),
        due - Duration::from_millis(1),
    );
    let expected = poll(&mut direct, due).unwrap().0;
    let cutoff = due + Duration::from_millis(4);
    for (at, already_committed) in [
        (due - Duration::from_millis(1), false),
        (cutoff + Duration::from_millis(1), false),
        (cutoff + Duration::from_millis(1), true),
    ] {
        let mut rx = warm(start, &sources, true, 0);
        if at > due {
            assert!(poll(&mut rx, due).is_none());
            assert_eq!(rx.next_wake(), Some(cutoff));
        }
        if already_committed {
            assert!(poll(&mut rx, cutoff).unwrap().1);
        }
        let age_two = frame_with_history(4, 1, &sources[4], &[(2, &sources[2])]);
        rx.ingest(&age_two, at);
        if already_committed {
            assert!(poll(&mut rx, at).is_none());
        } else {
            let (pcm, missing) = poll(&mut rx, at.max(due)).unwrap();
            assert!(missing);
            assert_eq!(pcm, expected);
        }
        let evidence = rx.take_decode_evidence();
        assert_eq!(
            evidence.fec_frames,
            u64::from(!already_committed) * SOURCE_FRAMES
        );
        assert_eq!(
            evidence.plc_frames,
            u64::from(already_committed) * SOURCE_FRAMES
        );
    }
}

#[test]
fn direct_source_keeps_ordinary_pcm_and_provenance_until_commitment() {
    let start = Instant::now();
    let units = encoded_units(1, 5);
    for width in [1, 2] {
        let payload = units[2..2 + usize::from(width)].concat();
        let body = frame(2, width, &payload, None);
        let mut direct = warm(start, &units, true, 0);
        let due = direct.deadline.unwrap();
        direct.ingest(&body, due - Duration::from_millis(1));
        let reference = poll(&mut direct, due).unwrap();
        for repeat in [false, true] {
            for lag in [Duration::from_nanos(1), Duration::from_millis(1)] {
                let mut rx = warm(start, &units, true, 0);
                assert!(poll(&mut rx, due).is_none());
                let at = due + Duration::from_millis(4) + lag;
                if repeat {
                    assert_eq!(rx.ingest_repeat(&body, at, None), Arrival::Repeat);
                } else {
                    assert_eq!(rx.ingest(&body, at), Arrival::Accepted { signal: true });
                }
                // The worker next runs after the cutoff. No output was committed
                // for this source, and its whole direct record is already available.
                let actual_decision = due + Duration::from_millis(6);
                assert_eq!(poll(&mut rx, actual_decision).unwrap(), reference);
                assert_eq!(rx.next, Some(2 + u64::from(width)));
                assert!(poll(&mut rx, actual_decision).is_none());
                let evidence = rx.take_decode_evidence();
                let frames = u64::from(width) * SOURCE_FRAMES;
                assert_eq!(evidence.original_frames, if repeat { 0 } else { frames });
                assert_eq!(evidence.fec_frames, if repeat { frames } else { 0 });
                assert_eq!(evidence.repeat_frames, evidence.fec_frames);
                assert_eq!(evidence.repair_after_deadline_frames, evidence.fec_frames);
                assert_eq!(evidence.plc_frames, 0);
                assert_eq!(
                    evidence.deadline_misses.slots,
                    u64::from(repeat) * u64::from(width)
                );
                assert_eq!(rx.take_lost_packets(), u64::from(repeat));
            }
        }
    }
}

#[test]
fn queued_history_upgrade_survives_a_delayed_worker_poll() {
    let start = Instant::now();
    let units = encoded_units(1, 4);
    let mut rx = warm(start, &units, true, 0);
    let due = rx.deadline.unwrap();
    let cutoff = due + Duration::from_millis(4);
    assert!(poll(&mut rx, due).is_none());
    let repeat = frame(3, 1, &units[3], None);
    let original = frame(3, 1, &units[3], Some(&units[2]));
    assert_eq!(
        rx.ingest_repeat(&repeat, due + Duration::from_millis(2), None),
        Arrival::Repeat
    );
    // The matching original first supplies predecessor bytes after the cutoff,
    // but before the worker has committed any PCM for that predecessor.
    let after = cutoff + Duration::from_nanos(1);
    rx.ingest(&original, after);
    let mut reference = warm(start, &units, true, 0);
    reference.ingest(
        &frame(2, 1, &units[2], None),
        due - Duration::from_millis(1),
    );
    let expected = poll(&mut reference, due).unwrap().0;
    assert_eq!(poll(&mut rx, after).unwrap(), (expected, true));
    let gap = rx.take_decode_evidence();
    assert_eq!((gap.fec_frames, gap.plc_frames), (SOURCE_FRAMES, 0));
    assert!(!poll(&mut rx, due + FRAME_TIME).unwrap().1);
    let successor = rx.take_decode_evidence();
    assert_eq!(successor.original_frames, SOURCE_FRAMES);
    assert_eq!(successor.fec_frames, 0);
}

#[test]
fn direct_arrival_after_committed_concealment_cannot_replay_a_source() {
    let start = Instant::now();
    let units = encoded_units(1, 5);
    for width in [1, 2] {
        let body = frame(2, width, &units[2..2 + usize::from(width)].concat(), None);
        for repeat in [false, true] {
            let mut rx = warm(start, &units, true, 0);
            let due = rx.deadline.unwrap();
            let cutoff = due + Duration::from_millis(4);
            assert!(poll(&mut rx, due).is_none());
            assert!(poll(&mut rx, cutoff).unwrap().1);
            let late = cutoff + Duration::from_nanos(1);
            if repeat {
                assert_eq!(rx.ingest_repeat(&body, late, None), Arrival::Ignored);
            } else {
                assert_eq!(rx.ingest(&body, late), Arrival::Late);
            }
            assert!(poll(&mut rx, late).is_none());
            assert_eq!(rx.next, Some(3));
            let evidence = rx.take_decode_evidence();
            assert_eq!(evidence.original_frames + evidence.fec_frames, 0);
            assert_eq!(evidence.plc_frames, SOURCE_FRAMES);
            let next = frame(3, 1, &units[3], None);
            assert_eq!(rx.ingest(&next, late), Arrival::Accepted { signal: true });
            let next_due = rx.deadline.unwrap();
            assert!(!poll(&mut rx, next_due).unwrap().1);
            assert_eq!(rx.take_decode_evidence().original_frames, SOURCE_FRAMES);
            rx.finalize_missing(late + LATE_GRACE + FRAME_TIME);
            assert_eq!(rx.take_lost_packets(), u64::from(repeat));
        }
    }
}

#[test]
fn reanchor_excludes_the_queued_original_from_the_unreceived_gap() {
    let start = Instant::now();
    let units = encoded_units(1, 15);
    let mut rx = warm(start, &units, true, 0);
    let due = rx.deadline.unwrap();
    assert!(poll(&mut rx, due).is_none());
    let after_cutoff = due + Duration::from_millis(4) + Duration::from_nanos(1);
    let queued = frame(2, 1, &units[2], None);
    assert_eq!(
        rx.ingest(&queued, after_cutoff),
        Arrival::Accepted { signal: true }
    );
    assert_eq!(rx.ingest(&queued, after_cutoff), Arrival::Ignored);

    let anchor = frame(14, 1, &units[14], None);
    let arrive = after_cutoff + Duration::from_millis(1);
    assert_eq!(
        rx.ingest(&anchor, arrive),
        Arrival::Accepted { signal: true }
    );
    assert_eq!(rx.next, Some(14));
    assert_eq!(rx.take_lost_packets(), 11); // Only sources 3 through 13.
    assert_eq!(rx.ingest(&queued, arrive), Arrival::Ignored);
    let skipped = rx.take_decode_evidence();
    assert_eq!(skipped.reorder_discarded_slots, 1);
    assert_eq!(
        skipped.original_frames + skipped.plc_frames + skipped.fec_frames,
        0
    );
    let anchor_due = rx.deadline.unwrap();
    assert!(!poll(&mut rx, anchor_due).unwrap().1);
    assert!(poll(&mut rx, anchor_due).is_none());
    let rendered = rx.take_decode_evidence();
    assert_eq!(rendered.original_frames, SOURCE_FRAMES);
    assert_eq!(rendered.plc_frames + rendered.fec_frames, 0);
    assert_eq!(rx.take_lost_packets(), 0);
}

#[test]
fn useful_repairs_earn_one_small_margin_then_clean_playback_releases_it() {
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Damage {
        History,
        HistoryThenLate,
        Repeat,
        EarlyRepeat,
        RepeatThenTimelyOriginal,
        PaidButUnused,
        Erasure,
    }
    use Damage::*;

    const HOLES: [usize; 3] = [40, 130, 220];
    const COUNT: usize = 730;
    let units = encoded_units(1, COUNT);
    for damage in [
        History,
        HistoryThenLate,
        Repeat,
        EarlyRepeat,
        RepeatThenTimelyOriginal,
        PaidButUnused,
        Erasure,
    ] {
        let start = Instant::now();
        let mut rx = Playback::new(PrimaryDecoder::new().unwrap(), start);
        let mut peak = 0;
        let mut published = 0;
        for ms in 0..COUNT * 10 {
            let at = start + Duration::from_millis(ms as u64);
            let seq = ms / 10;
            let hole = HOLES.contains(&seq);
            let original = || frame(seq, 1, &units[seq], None);
            if ms % 10 == 0 {
                if !hole || damage == PaidButUnused {
                    let paid = seq > 0
                        && HOLES.contains(&(seq - 1))
                        && matches!(damage, History | HistoryThenLate | PaidButUnused);
                    let previous = paid.then(|| units[seq - 1].as_slice());
                    rx.ingest(&frame(seq, 1, &units[seq], previous), at);
                }
                if hole && damage == EarlyRepeat {
                    rx.ingest_repeat(&original(), at, None);
                }
            }
            if hole && ms % 10 == 7 && damage == RepeatThenTimelyOriginal {
                rx.ingest_repeat(&original(), at, None);
            }
            if hole && ms % 10 == 8 && damage == RepeatThenTimelyOriginal {
                rx.ingest(&original(), at);
            }
            if hole && ms % 10 == 8 && damage == Repeat {
                rx.ingest_repeat(&original(), at, None);
            }
            if seq > 0 && HOLES.contains(&(seq - 1)) && ms % 10 == 5 && damage == HistoryThenLate {
                assert_eq!(
                    rx.ingest(&frame(seq - 1, 1, &units[seq - 1], None), at),
                    Arrival::Late
                );
            }
            if poll(&mut rx, at).is_some() {
                published += 1;
            }
            rx.feedback(at);
            peak = peak.max(rx.target_extra);
            if matches!(ms, 750 | 1750 | 2750) && matches!(damage, History | Repeat) {
                assert_eq!(rx.target_extra, LATE_HOLD_STEP, "{damage:?} at {ms}");
                assert_eq!(rx.applied_extra, LATE_HOLD_STEP, "{damage:?} at {ms}");
            }
        }
        let evidence = rx.take_decode_evidence();
        let repaired = SOURCE_FRAMES * HOLES.len() as u64;
        assert_eq!(
            evidence.history_frames,
            if matches!(damage, History | HistoryThenLate) {
                repaired
            } else {
                0
            }
        );
        assert_eq!(
            evidence.repeat_frames,
            if matches!(damage, Repeat | EarlyRepeat) {
                repaired
            } else {
                0
            }
        );
        assert_eq!(
            evidence.plc_frames,
            if damage == Erasure { repaired } else { 0 }
        );
        let expected = match damage {
            History | Repeat => LATE_HOLD_STEP,
            HistoryThenLate => LATE_HOLD_STEP * HOLES.len(),
            _ => 0,
        };
        assert_eq!(peak, expected, "{damage:?}");
        assert_eq!((rx.target_extra, rx.applied_extra), (0, 0), "{damage:?}");
        assert!(published >= COUNT - 1);
    }
}

#[test]
fn stale_or_reset_repair_cannot_earn_a_new_margin() {
    let start = Instant::now();
    let units = encoded_units(1, 4);
    for reset in [false, true] {
        let mut rx = warm(start, &units, false, 0);
        let due = rx.deadline.unwrap();
        assert!(poll(&mut rx, due).is_none());
        let carrier = frame(3, 1, &units[3], Some(&units[2]));
        let at = due + Duration::from_millis(2);
        rx.ingest(&carrier, at);
        assert!(poll(&mut rx, at).unwrap().1);
        assert_eq!(rx.take_decode_evidence().history_frames, SOURCE_FRAMES);
        if reset {
            rx.reset(at + LATE_GRACE);
        }
        rx.feedback(if reset {
            at + LATE_GRACE + FEEDBACK_INTERVAL
        } else {
            at + LATE_GRACE + FEEDBACK_INTERVAL + Duration::from_nanos(1)
        });
        assert_eq!(rx.target_extra, 0);
    }
}

#[test]
fn repair_margin_requires_complete_publication_on_the_current_route() {
    #[derive(Clone, Copy, PartialEq)]
    enum Publication {
        Complete,
        Partial,
        ResetBeforeWrite,
        ResetAfterWrite,
    }
    use Publication::*;

    let start = Instant::now();
    let units = encoded_units(1, 4);
    for history in [true, false] {
        for publication in [Complete, Partial, ResetBeforeWrite, ResetAfterWrite] {
            let session = crate::Session::start(crate::Config {
                bind: "127.0.0.1:0".parse().unwrap(),
                mode: crate::Mode::Host,
                key: crate::PairingKey::generate().unwrap(),
            })
            .unwrap();
            session.shutdown();
            let s = &session.inner;
            let mut rx = warm(start, &units, false, 0);
            let due = rx.deadline.unwrap();
            let at = due + Duration::from_millis(2);
            if history {
                rx.ingest(&frame(3, 1, &units[3], Some(&units[2])), at);
            } else {
                let packet = frame(2, 1, &units[2], None);
                rx.ingest_repeat(&packet, due, None);
                rx.ingest(&packet, at);
            }
            let mut written = None;
            rx.drain_to_route(
                at,
                || s.playback_capacity(),
                |_, _, _| 0,
                |epoch, pcm, _, recovery, _, state| {
                    assert!(state.interrupts_clean_playback);
                    if publication == ResetBeforeWrite {
                        session.reset_playback();
                    } else if publication == Partial {
                        let free = crate::playout::BUFFER_SAMPLES - crate::CHANNELS;
                        assert_eq!(s.playback.push(&vec![0; free]), free);
                    }
                    // A route reset may independently interrupt callbacks.
                    s.playout.take_buffered_interruption();
                    let count = s.enqueue_decoded_playback(epoch, pcm, recovery, state, |_, _| {});
                    assert_eq!(s.playout.take_buffered_interruption(), count == pcm.len());
                    written = Some(count);
                    (count == pcm.len()).then_some(epoch)
                },
            );
            assert_eq!(
                written,
                Some(match publication {
                    Complete | ResetAfterWrite => FRAME_SAMPLES,
                    ResetBeforeWrite => 0,
                    Partial => crate::CHANNELS,
                })
            );
            if publication == ResetAfterWrite {
                session.reset_playback();
            }
            let evidence = rx.take_decode_evidence();
            assert_eq!(evidence.fec_frames, SOURCE_FRAMES);
            rx.feedback_for_route(start + FEEDBACK_INTERVAL, s.playout.recovery_epoch());
            assert_eq!(
                rx.target_extra,
                if publication == Complete {
                    LATE_HOLD_STEP
                } else {
                    0
                }
            );
        }
    }
}

#[test]
fn twenty_ms_history_earns_a_margin_only_when_both_slots_decode() {
    let start = Instant::now();
    let units = encoded_units(2, 3);
    for damaged in [None, Some(0), Some(1)] {
        let mut rx = Playback::new(PrimaryDecoder::new().unwrap(), start);
        rx.ingest(&frame(0, 2, &units[0], None), start);
        render_next(&mut rx);
        let deadline = rx.deadline.unwrap();
        let mut history = units[1].clone();
        if let Some(slot) = damaged {
            let width = history.len() / 2;
            history[slot * width..(slot + 1) * width].fill(0xff);
        }
        rx.ingest(&frame(4, 2, &units[2], Some(&history)), deadline);
        render_next(&mut rx);
        let evidence = rx.take_decode_evidence();
        let expected = if damaged.is_some() {
            SOURCE_FRAMES
        } else {
            2 * SOURCE_FRAMES
        };
        assert_eq!(evidence.history_frames, expected);
        rx.feedback(start + FEEDBACK_INTERVAL);
        assert_eq!(
            rx.target_extra,
            if damaged.is_none() { LATE_HOLD_STEP } else { 0 }
        );
    }
}

#[test]
fn source_receipt_determines_whether_late_worker_output_interrupts_clean_playback() {
    let start = Instant::now();
    let units = encoded_units(1, 4);
    for late_source in [false, true] {
        let mut rx = warm(start, &units, false, 0);
        let due = rx.deadline.unwrap();
        let ms = Duration::from_millis(1);
        let received = if late_source { due + ms } else { due - ms };
        rx.ingest(&frame(2, 1, &units[2], None), received);
        let mut published = 0;
        rx.drain_to_route(
            due + 2 * ms,
            || (0, playing_capacity()),
            |_, _, _| 0,
            |epoch, pcm, concealed, _, _, state| {
                assert!(!concealed);
                assert_eq!(pcm.len(), FRAME_SAMPLES);
                assert_eq!(state.interrupts_clean_playback, late_source);
                published += 1;
                Some(epoch)
            },
        );
        assert_eq!(published, 1);
        let evidence = rx.take_decode_evidence();
        assert_eq!(evidence.original_frames, SOURCE_FRAMES);
        assert_eq!(evidence.history_frames + evidence.plc_frames, 0);
    }
}

#[test]
fn native_frontier_grace_requires_paying_for_the_observed_callback() {
    let start = Instant::now();
    let sources = encoded_units(1, 4);
    let original = frame(2, 1, &sources[2], None);
    let mut reference = warm(start, &sources, false, 20);
    let due = reference.deadline.unwrap();
    assert_eq!(
        reference.ingest(&original, due - Duration::from_millis(1)),
        Arrival::Accepted { signal: true }
    );
    let expected = poll(&mut reference, due).unwrap().0;
    let poll_with_room = |rx: &mut Playback, at, frames, strength| {
        rx.set_protection_preference(strength);
        let mut decoded = None;
        rx.drain_to_output(
            at,
            || {
                (
                    (),
                    OutputCapacity {
                        route_frames: frames,
                        callback_frames: 192,
                        stable_callback: None,
                        ..playing_capacity()
                    },
                )
            },
            |_, _, _| 0,
            |(), pcm, missing, _, _, _| {
                assert!(decoded.replace((pcm.to_vec(), missing)).is_none());
            },
        );
        decoded
    };
    let mut repair = warm(start, &sources, false, 0);
    let repair_due = repair.deadline.unwrap();
    assert!(poll_with_room(&mut repair, repair_due, 1200, 100).is_none());
    assert_eq!(
        repair.next_wake(),
        Some(repair_due + Duration::from_millis(4))
    );

    let mut rx = warm(start, &sources, false, 20);
    assert!(poll_with_room(&mut rx, due, 480, 100).is_none());
    assert_eq!(rx.next_wake(), Some(due + Duration::from_millis(1)));
    let received = due + Duration::from_micros(300);
    assert_eq!(
        rx.ingest(&original, received),
        Arrival::Accepted { signal: true }
    );
    assert_eq!(
        poll_with_room(&mut rx, received, 480, 100),
        Some((expected, false))
    );
    assert_eq!(rx.take_decode_evidence().original_frames, SOURCE_FRAMES);

    let mut missing = warm(start, &sources, false, 20);
    assert!(poll_with_room(&mut missing, due, 480, 100).is_none());
    assert!(
        poll_with_room(&mut missing, due + Duration::from_millis(1), 480, 100)
            .unwrap()
            .1
    );
    assert_eq!(missing.take_decode_evidence().plc_frames, SOURCE_FRAMES);

    for (frames, strength) in [(480, 0), (224, 100)] {
        let mut rx = warm(start, &sources, false, 20);
        assert!(poll_with_room(&mut rx, due, frames, strength).unwrap().1);
        assert_eq!(rx.next, Some(3));
    }
}

#[path = "frontier_render_tests.rs"]
mod frontier_render_tests;
