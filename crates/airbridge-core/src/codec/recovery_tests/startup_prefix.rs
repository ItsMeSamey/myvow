use super::*;

const ACCEPTED: Arrival = Arrival::Accepted { signal: true };

#[test]
fn disconnected_prefix_plays_only_if_its_bridge_arrives_before_first_output() {
    let start = Instant::now();
    let units = encoded_units(1, 4);
    let packet = |i: usize| frame(i, 1, &units[i], None);

    for bridge in [false, true] {
        let mut rx = Playback::new(PrimaryDecoder::new().unwrap(), start);
        let mut reference = Playback::new(PrimaryDecoder::new().unwrap(), start);
        assert_eq!(rx.ingest(&packet(3), start), ACCEPTED);
        let first_due = rx.deadline.unwrap();
        assert_eq!(rx.ingest(&packet(0), start), ACCEPTED);
        assert_eq!(rx.ingest(&packet(0), start), Arrival::Ignored);
        assert_eq!(rx.ingest_repeat(&packet(1), start, None), Arrival::Ignored);
        let first = if bridge {
            for i in [2, 1] {
                assert_eq!(rx.ingest(&packet(i), start), ACCEPTED);
            }
            0
        } else {
            3
        };
        for i in first..=3 {
            assert_eq!(reference.ingest(&packet(i), start), ACCEPTED);
        }
        if bridge {
            assert!(rx.deadline.unwrap() <= first_due);
        } else {
            assert_eq!(rx.deadline, Some(first_due));
        }
        for i in first..=3 {
            let expected = render_next(&mut reference);
            assert!(!expected.1);
            assert_eq!(
                render_next(&mut rx),
                expected,
                "source {i}, bridge {bridge}"
            );
        }
        assert_eq!(rx.next, Some(4));
        let evidence = rx.take_decode_evidence();
        assert_eq!(
            evidence.original_frames,
            (4 - first) as u64 * (FRAME_SAMPLES / CHANNELS) as u64
        );
        assert_eq!(evidence.reorder_discarded_slots, u64::from(!bridge));
        assert_eq!(evidence.plc_frames, 0);
    }
}

#[test]
fn startup_retains_whole_mixed_duration_originals_and_rejects_partial_overlap() {
    let start = Instant::now();
    let units = encoded_units(1, 4);
    let block = |at: usize, slots: usize| {
        let format = if slots == 2 {
            PrimaryFormat::Lc3Stereo20
        } else {
            PrimaryFormat::Lc3Stereo10
        };
        let mut bytes = typed_header(at as u64, true, 1, format, false).to_vec();
        for unit in &units[at..at + slots] {
            bytes.extend_from_slice(unit);
        }
        bytes
    };
    let first = block(0, 2);
    let bridge = block(2, 1);
    let anchor = block(3, 1);
    let mut reference = Playback::new(PrimaryDecoder::new().unwrap(), start);
    let mut rx = Playback::new(PrimaryDecoder::new().unwrap(), start);
    for p in [&first, &bridge, &anchor] {
        assert_eq!(reference.ingest(p, start), ACCEPTED);
    }
    assert_eq!(rx.ingest(&anchor, start), ACCEPTED);
    let due = rx.deadline.unwrap();
    // Includes slot 3, already held as a complete 10 ms original.
    assert_eq!(rx.ingest(&block(2, 2), start), Arrival::Ignored);
    assert_eq!(rx.ingest(&first, start), ACCEPTED);
    // Slot 1 is already covered by the queued 20 ms original.
    assert_eq!(rx.ingest(&block(1, 1), start), Arrival::Ignored);
    assert_eq!(rx.ingest(&bridge, start), ACCEPTED);
    assert!(rx.deadline.unwrap() <= due);
    for next in [2, 3, 4] {
        let expected = render_next(&mut reference);
        assert!(!expected.1);
        assert_eq!(render_next(&mut rx), expected);
        assert_eq!(rx.next, Some(next));
    }
    assert_eq!(rx.take_decode_evidence().reorder_discarded_slots, 0);
}

#[test]
fn an_older_original_cannot_move_a_committed_source_cursor_backwards() {
    let start = Instant::now();
    let units = encoded_units(1, 5);
    let packet = |i: usize| frame(i, 1, &units[i], None);
    let mut rx = Playback::new(PrimaryDecoder::new().unwrap(), start);
    let mut reference = Playback::new(PrimaryDecoder::new().unwrap(), start);
    for playback in [&mut reference, &mut rx] {
        assert_eq!(playback.ingest(&packet(3), start), ACCEPTED);
    }
    let decision = rx.deadline.unwrap();
    assert_eq!(render_next(&mut rx), render_next(&mut reference));
    for earlier in [2, 0, 1, 3] {
        assert_eq!(rx.ingest(&packet(earlier), decision), Arrival::Ignored);
    }
    assert_eq!(rx.next, Some(4));
    for playback in [&mut reference, &mut rx] {
        assert_eq!(playback.ingest(&packet(4), decision), ACCEPTED);
    }
    assert_eq!(render_next(&mut rx), render_next(&mut reference));
    assert_eq!(rx.next, Some(5));
}

#[test]
fn startup_prefix_can_extend_an_anchor_that_has_already_seen_forward_wrap() {
    let start = Instant::now();
    let units = encoded_units(1, 3);
    let base = SEQUENCE_MODULUS - 2;
    let packet = |i: usize| {
        let wire = (base + i as u64) & u64::from(SEQUENCE_MASK);
        frame(wire as usize, 1, &units[i], None)
    };
    let mut rx = Playback::new(PrimaryDecoder::new().unwrap(), start);
    let mut reference = Playback::new(PrimaryDecoder::new().unwrap(), start);
    for i in 0..3 {
        assert_eq!(reference.ingest(&packet(i), start), ACCEPTED);
    }
    for i in [1, 2, 0] {
        assert_eq!(rx.ingest(&packet(i), start), ACCEPTED);
    }
    for i in 0..3 {
        let expected = render_next(&mut reference);
        assert!(!expected.1);
        assert_eq!(render_next(&mut rx), expected);
        assert_eq!(rx.next, Some(base + i + 1));
    }
}

#[test]
fn startup_preserves_anchor_lifetime_output_budget_and_source_zero() {
    let start = Instant::now();
    let unit = encoded_units(1, 1).pop().unwrap();
    let packet = |i| frame(i, 1, &unit, None);
    let mut rx = Playback::new(PrimaryDecoder::new().unwrap(), start);
    assert_eq!(rx.ingest(&packet(20), start), ACCEPTED);
    assert_eq!(rx.ingest(&packet(8), start), Arrival::Ignored);
    let due = rx.deadline.unwrap();
    let full = OutputCapacity {
        route_frames: OUTPUT_CEILING + READY_FRAMES,
        writable_frames: 0,
        staging_advance: 0,
        playing_route: None,
        callback_frames: 0,
        stable_callback: None,
    };
    assert_eq!(
        rx.ingest_record(&packet(19), start, None, false, Some(full)),
        Arrival::Ignored
    );
    rx.blocks[0].expires = due + FRAME_TIME;
    assert_eq!(rx.ingest(&packet(18), start), Arrival::Ignored);
    assert_eq!(rx.blocks[0].expires, due + FRAME_TIME);
    assert_eq!(rx.next, Some(20));
    rx.reset(start);
    assert_eq!(rx.ingest(&packet(0), start), ACCEPTED);
    assert_eq!(
        rx.ingest(&packet((SEQUENCE_MODULUS - MAX_REORDER) as usize), start),
        Arrival::Ignored
    );
    assert_eq!(rx.next, Some(0));
}

#[test]
fn future_quiet_and_a_repeat_anchor_preserve_a_genuine_earlier_original() {
    let start = Instant::now();
    let units = encoded_units(1, 3);
    let packet = |i: usize| frame(i, 1, &units[i], None);
    let mut rx = Playback::new(PrimaryDecoder::new().unwrap(), start);
    let mut direct = Playback::new(PrimaryDecoder::new().unwrap(), start);
    assert_eq!(rx.ingest_repeat(&packet(1), start, None), Arrival::Repeat);
    assert_eq!(rx.ingest(&packet(0), start), Arrival::Ignored);
    assert_eq!(rx.ingest(&packet(1), start), ACCEPTED);
    rx.note_silence(
        crate::silence_run::SilenceSpan {
            first: 4,
            end: 6,
            format: PrimaryFormat::Lc3Stereo10,
            unit_bytes: 50,
        },
        start,
    );
    assert_eq!(
        rx.ingest(&packet(0), start + Duration::from_millis(1)),
        ACCEPTED
    );
    for i in 0..2 {
        assert_eq!(direct.ingest(&packet(i), start), ACCEPTED);
    }
    for _ in 0..2 {
        assert_eq!(render_next(&mut rx), render_next(&mut direct));
    }
}

#[test]
fn two_slot_anchor_keeps_its_immutable_expiry_when_a_shorter_source_precedes_it() {
    let start = Instant::now();
    let units = encoded_units(1, 3);
    let mut earlier = typed_header(0, true, 2, PrimaryFormat::Lc3Stereo10, false).to_vec();
    earlier.extend_from_slice(&units[0]);
    let anchor = frame(1, 2, &[units[1].as_slice(), &units[2]].concat(), None);
    let mut rx = Playback::new(PrimaryDecoder::new().unwrap(), start);
    assert_eq!(rx.ingest(&anchor, start), ACCEPTED);
    let due = rx.deadline.unwrap();
    // One predecessor occupies 10 ms of source. The decoder schedules its
    // successor with the announced 20 ms duration, plus bounded corrections.
    let margin = FRAME_TIME + DEADLINE_CORRECTION + frame_duration(SLEW_FRAMES);
    rx.blocks[0].expires = due + margin;
    assert_eq!(rx.ingest(&earlier, start), Arrival::Ignored);
    assert_eq!(rx.blocks[0].expires, due + margin);
    rx.blocks[0].expires += FRAME_TIME;
    assert_eq!(rx.ingest(&earlier, start), ACCEPTED);
}

#[test]
fn certified_quiet_keeps_both_sides_of_a_startup_gap_distinct() {
    let start = Instant::now();
    let units = encoded_units(1, 4);
    let packet = |i: usize| frame(i, 1, &units[i], None);
    let mut rx = Playback::new(PrimaryDecoder::new().unwrap(), start);
    assert_eq!(rx.ingest(&packet(3), start), ACCEPTED);
    assert_eq!(rx.ingest(&packet(0), start), ACCEPTED);
    let proof = crate::silence_run::SilenceSpan {
        first: 1,
        end: 2,
        format: PrimaryFormat::Lc3Stereo10,
        unit_bytes: 50,
    };
    rx.note_silence(proof, start);
    assert_eq!(rx.ingest(&packet(2), start), ACCEPTED);
    assert_eq!(rx.ingest(&packet(1), start), Arrival::Ignored);
    assert_eq!(rx.next, Some(2));
    let _ = render_next(&mut rx);
    assert_eq!(rx.take_decode_evidence().reorder_discarded_slots, 1);
}

#[test]
fn a_quiet_certificate_retires_an_unbridged_prefix_in_either_arrival_order() {
    let start = Instant::now();
    let units = encoded_units(1, 3);
    let packet = |i: usize| frame(i, 1, &units[i], None);
    let proof = crate::silence_run::SilenceSpan {
        first: 0,
        end: 1,
        format: PrimaryFormat::Lc3Stereo10,
        unit_bytes: 50,
    };
    for original_first in [false, true] {
        let mut rx = Playback::new(PrimaryDecoder::new().unwrap(), start);
        let mut direct = Playback::new(PrimaryDecoder::new().unwrap(), start);
        assert_eq!(rx.ingest(&packet(2), start), ACCEPTED);
        if original_first {
            assert_eq!(rx.ingest(&packet(0), start), ACCEPTED);
        }
        rx.note_silence(proof, start);
        if !original_first {
            assert_eq!(rx.ingest(&packet(0), start), Arrival::Ignored);
        }
        assert_eq!(rx.ingest(&packet(1), start), ACCEPTED);
        assert_eq!(rx.next, Some(1));
        for i in 1..=2 {
            assert_eq!(direct.ingest(&packet(i), start), ACCEPTED);
        }
        for _ in 1..=2 {
            assert_eq!(render_next(&mut rx), render_next(&mut direct));
        }
        assert_eq!(
            rx.take_decode_evidence().reorder_discarded_slots,
            u64::from(original_first)
        );
    }
}
