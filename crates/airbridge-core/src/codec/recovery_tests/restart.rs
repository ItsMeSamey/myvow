use super::*;

#[test]
fn partial_stereo_restart_history_keeps_the_intact_lane() {
    let units = encoded_units(1, 9);
    let format = PrimaryFormat::Lc3Stereo10;
    let start = Instant::now();
    let resumed = start + Duration::from_millis(200);
    for damaged_lane in 0..2 {
        let mut previous = units[7].clone();
        let lane_bytes = previous.len() / 2;
        previous[damaged_lane * lane_bytes..(damaged_lane + 1) * lane_bytes].fill(0xff);
        let carrier = frame(8, 1, &units[8], Some(&previous));
        let mut rx = empty_after_six_missing(start, &units[0]);
        let tag = idle_tag(41);
        rx.ingest_tagged(&carrier, resumed, tag);

        // The intact channel must match its output in an undamaged packet.
        let mut reference = PrimaryDecoder::new().unwrap();
        let mut clean = PrimaryDecoder::new().unwrap();
        let mut mixed = [0; FRAME_SAMPLES];
        let mut undamaged = [0; FRAME_SAMPLES];
        assert_eq!(reference.decode_original(format, &previous, &mut mixed), 0);
        assert_eq!(clean.decode_original(format, &units[7], &mut undamaged), 1);
        ramp(&mut mixed, true);
        ramp(&mut undamaged, true);
        let intact = 1 - damaged_lane;
        assert!(mixed.iter().skip(intact).step_by(2).any(|&s| s != 0));
        assert!(mixed
            .iter()
            .skip(intact)
            .step_by(2)
            .eq(undamaged.iter().skip(intact).step_by(2)));

        let due = resumed + JITTER_HOLD;
        let first = idle_poll(&mut rx, due, 480);
        assert_eq!(first.len(), 1);
        assert_eq!(
            (first[0].1, first[0].2),
            (true, None),
            "the first output must be the partial predecessor"
        );
        assert!(first[0].0.as_slice() == mixed.as_slice());
        let mut next = [0; FRAME_SAMPLES];
        assert_eq!(reference.decode_original(format, &units[8], &mut next), 1);
        let carrier_output = idle_poll(&mut rx, due + FRAME_TIME, 480);
        assert_eq!(carrier_output.len(), 1);
        assert_eq!((carrier_output[0].1, carrier_output[0].2), (false, tag));
        assert!(carrier_output[0].0.as_slice() == next.as_slice());
        let evidence = rx.take_decode_evidence();
        assert_eq!(
            (
                evidence.original_frames,
                evidence.history_frames,
                evidence.plc_frames
            ),
            (480, 0, 480)
        );
    }
}

#[test]
fn concealment_limit_preserves_contiguous_sent_history_on_both_sides_of_restart() {
    let format = PrimaryFormat::Lc3Mono10;
    let mut encoder = PrimaryEncoder::new().unwrap();
    let plan = PrimaryEncoding::with_budget(24_000, 20_800, 1);
    assert_eq!(plan.format, format);
    let units: Vec<_> = (0..=11)
        .map(|id| {
            let mut bytes = [0; MAX_PACKET];
            let count = encoder.encode(&source_pcm(id), plan, &mut bytes).unwrap();
            assert_eq!(count, 26);
            bytes[..count].to_vec()
        })
        .collect();
    let plain = |id: usize| {
        [
            typed_header(id as u64, true, 1, format, false).as_slice(),
            units[id].as_slice(),
        ]
        .concat()
    };
    let mut failures = Vec::new();
    for (carrier, depth) in [(9usize, 2usize), (11, 4)] {
        // The sender's equal-width mask stores nearest to farthest, with
        // the carrier's primary first. The 24 kb/s mono profile fits four.
        let mut packet = typed_header(carrier as u64, true, 1, format, true).to_vec();
        packet.push((1 << depth) - 1);
        packet.extend_from_slice(&units[carrier]);
        for age in 1..=depth {
            packet.extend_from_slice(&units[carrier - age]);
        }
        assert!(packet.len() - HEADER <= MAX_PACKET);
        let epoch = Instant::now();
        let zero_at = epoch + Duration::from_millis(if depth == 2 { 40 } else { 50 });
        let sixth = zero_at + JITTER_HOLD + FRAME_TIME * 6;
        for (before, direct_eight) in [(false, false), (true, false), (true, true)] {
            let arrival = if before {
                sixth - Duration::from_millis(2)
            } else {
                sixth + Duration::from_millis(2)
            };
            assert!(arrival >= epoch + FRAME_TIME * carrier as u32);
            let mut rx = Playback::new(PrimaryDecoder::new().unwrap(), epoch);
            rx.ingest(&plain(0), zero_at);
            for id in 0..=6 {
                let due = zero_at + JITTER_HOLD + FRAME_TIME * id;
                if id == 6 && before {
                    rx.ingest_tagged(&packet, arrival, idle_tag(1));
                    if direct_eight {
                        rx.ingest_tagged(
                            &plain(8),
                            arrival + Duration::from_millis(1),
                            idle_tag(2),
                        );
                    }
                }
                let rendered = idle_poll(&mut rx, due, 480);
                assert_eq!(rendered.len(), 1);
                assert_eq!(rendered[0].1, id != 0);
            }
            if !before {
                rx.ingest_tagged(&packet, arrival, idle_tag(1));
            }
            let first = sixth.max(arrival) + JITTER_HOLD;
            let expected_history = depth - usize::from(direct_eight);
            // Keep every ordering visible when running the old source.
            if rx.next != Some(7) {
                failures.push((carrier, before, direct_eight, rx.next));
                continue;
            }
            assert_eq!(rx.deadline, Some(first));
            let mut reference = PrimaryDecoder::new().unwrap();
            for id in 7..=carrier {
                let due = rx.deadline.unwrap();
                let output = idle_poll(&mut rx, due, 480);
                let original = id == carrier || (id == 8 && direct_eight);
                let mut expected = [0; FRAME_SAMPLES];
                assert_eq!(
                    reference.decode_original(format, &units[id], &mut expected),
                    1
                );
                if id == 7 {
                    ramp(&mut expected, true);
                }
                assert_eq!(output.len(), 1);
                assert!(output[0].0.as_slice() == expected.as_slice(),
                        "restart source {id}, carrier {carrier}, before {before}, direct8 {direct_eight}");
                assert_eq!(output[0].1, !original);
                assert_eq!(
                    output[0].2,
                    if id == carrier {
                        idle_tag(1)
                    } else if original {
                        idle_tag(2)
                    } else {
                        None
                    }
                );
                if id == carrier {
                    let delay = due.duration_since(first);
                    assert!(delay <= FRAME_TIME * depth as u32 + DEADLINE_CORRECTION);
                    eprintln!("restart carrier={carrier} before={before} direct8={direct_eight} recovered={expected_history} presentation_delay_us={}", delay.as_micros());
                }
            }
            let evidence = rx.take_decode_evidence();
            assert_eq!(evidence.history_frames, expected_history as u64 * 480);
            assert_eq!(
                evidence.original_frames,
                (2 + u64::from(direct_eight)) * 480
            );
            assert_eq!(evidence.plc_frames, 6 * 480);
            assert_eq!(rx.next, Some(carrier as u64 + 1));
            rx.finalize_missing(rx.deadline.unwrap() + LATE_GRACE);
            assert_eq!(rx.take_lost_packets(), 6 + expected_history as u64);
        }
    }
    assert!(
        failures.is_empty(),
        "unplayed history skipped: {failures:?}"
    );
}

#[test]
fn four_undecodable_history_units_do_not_defer_the_restart_primary() {
    let start = Instant::now();
    let resumed = start + Duration::from_millis(200);
    let primer = encoded_units(1, 1);
    let format = PrimaryFormat::Lc3Mono10;
    let mut encoder = crate::lc3::Encoder::new().unwrap();
    let mut primary = [0; 26];
    assert!(encoder.encode(1, &source_pcm(13), &mut primary));
    let plain = [
        typed_header(13, true, 1, format, false).as_slice(),
        &primary,
    ]
    .concat();
    let mut carrier = typed_header(13, true, 1, format, true).to_vec();
    carrier.push(0x0f);
    carrier.extend_from_slice(&primary);
    carrier.extend_from_slice(&[0xff; 4 * 26]);

    let mut rx = empty_after_six_missing(start, &primer[0]);
    let mut reference = empty_after_six_missing(start, &primer[0]);
    let tag = idle_tag(400);
    assert_eq!(
        rx.ingest_tagged(&carrier, resumed, tag),
        Arrival::Accepted { signal: true }
    );
    reference.ingest_tagged(&plain, resumed, tag);
    let due = resumed + JITTER_HOLD;
    let expected = idle_poll(&mut reference, due, 480);
    assert_eq!(expected.len(), 1);
    assert!(!expected[0].1);
    assert!(expected[0].0.iter().any(|sample| *sample != 0));
    let got = idle_poll(&mut rx, due, 480);
    assert!(
        got == expected,
        "the one poll must publish the native primary"
    );
    assert_eq!(rx.deadline, reference.deadline);
    assert_eq!(rx.next, Some(14));
    let counts = rx.take_decode_evidence();
    assert_eq!(
        (
            counts.original_frames,
            counts.history_frames,
            counts.plc_frames
        ),
        (480, 0, 0)
    );
    assert_eq!(rx.take_lost_packets(), reference.take_lost_packets());
}

#[test]
fn invalid_restart_unit_after_good_history_advances_the_decoder_without_publishing() {
    let units = encoded_units(1, 12);
    let damaged = vec![0xff; units[10].len()];
    let carrier = frame_with_history(11, 1, &units[11], &[(1, &damaged), (2, &units[9])]);
    let start = Instant::now();
    let resumed = start + Duration::from_millis(200);
    let first_due = resumed + JITTER_HOLD;
    let second_due = first_due + FRAME_TIME;
    let tag = idle_tag(400);
    let mut rx = empty_after_six_missing(start, &units[0]);
    assert_eq!(
        rx.ingest_tagged(&carrier, resumed, tag),
        Arrival::Accepted { signal: true }
    );

    // Advance one independent native decoder through all three source units.
    // Native LC3 already concealed the damaged unit internally. Its output
    // is intentionally never written to the output ring.
    let format = PrimaryFormat::Lc3Stereo10;
    let mut decoder = PrimaryDecoder::new().unwrap();
    let mut expected9 = [0; FRAME_SAMPLES];
    let mut skipped10 = [0; FRAME_SAMPLES];
    let mut expected11 = [0; FRAME_SAMPLES];
    assert_eq!(
        decoder.decode_original(format, &units[9], &mut expected9),
        1
    );
    assert_eq!(decoder.decode_original(format, &damaged, &mut skipped10), 0);
    assert_eq!(
        decoder.decode_original(format, &units[11], &mut expected11),
        1
    );
    ramp(&mut expected9, true);

    let first = idle_poll(&mut rx, first_due, 480);
    assert_eq!(first.len(), 1);
    assert!(first[0].0.as_slice() == expected9.as_slice());
    assert_eq!((first[0].1, first[0].2), (true, None));
    assert!(idle_poll(&mut rx, second_due - Duration::from_nanos(1), 480).is_empty());
    let second = idle_poll(&mut rx, second_due, 480);
    assert_eq!(second.len(), 1);
    assert!(second[0].0.as_slice() == expected11.as_slice());
    assert_eq!((second[0].1, second[0].2), (false, tag));
    assert_eq!(rx.next, Some(12));

    let after = second_due + Duration::from_micros(100);
    rx.ingest(&frame(10, 1, &units[10], None), after);
    assert!(idle_poll(&mut rx, after, 480).is_empty());
    assert_eq!(rx.next, Some(12));
    let evidence = rx.take_decode_evidence();
    assert_eq!(
        (
            evidence.original_frames,
            evidence.history_frames,
            evidence.plc_frames
        ),
        (480, 480, 0)
    );
    rx.finalize_missing(second_due + LATE_GRACE);
    assert_eq!(rx.take_lost_packets(), 10);
}

fn restart_with_separate_history_supplier(release_ms: u64, expect_history: bool) {
    let format = PrimaryFormat::Lc3Stereo10;
    let plan = PrimaryEncoding::with_budget(64_000, repair::primary_bitrate(64_000, 100), 1);
    assert_eq!(plan.format, format);
    let mut encoder = PrimaryEncoder::new().unwrap();
    let units: Vec<_> = (0..=24)
        .map(|id| {
            let mut bytes = [0; MAX_PACKET];
            let len = encoder.encode(&source_pcm(id), plan, &mut bytes).unwrap();
            bytes[..len].to_vec()
        })
        .collect();
    let carrier = frame_with_history(24, 1, &units[24], &[(1, &units[23]), (2, &units[22])]);
    assert!(carrier.len() - HEADER <= MAX_PACKET);
    let epoch = Instant::now();
    let at = |ms| epoch + Duration::from_millis(ms);
    let mut rx = Playback::new(PrimaryDecoder::new().unwrap(), epoch);
    rx.ingest(&frame(15, 1, &units[15], None), at(238));
    for offset in 0..=6 {
        if offset == 4 {
            rx.ingest(&carrier, at(283));
        }
        if offset == 6 {
            rx.ingest_tagged(&frame(23, 1, &units[23], None), at(301), idle_tag(400));
        }
        let out = idle_poll(&mut rx, at(246 + offset * 10), 480);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].1, offset != 0);
    }
    // The 24 carrier arrived first and expires before the independent 23.
    // A full output ring makes that difference observable at restart.
    let expiry = |seq| {
        rx.blocks
            .iter()
            .find(|b| b.sequence == seq)
            .unwrap()
            .expires
    };
    assert_eq!(expiry(24), at(407));
    assert_eq!(expiry(23), at(425));
    assert_eq!(rx.deadline, Some(at(314)));
    let e = rx.take_decode_evidence();
    assert_eq!((e.original_frames, e.plc_frames), (480, 6 * 480));
    for t in (314..release_ms).step_by(4) {
        assert!(idle_poll(&mut rx, at(t), 0).is_empty());
    }
    let mut reference = PrimaryDecoder::new().unwrap();
    let first_id = if expect_history { 22 } else { 23 };
    for id in first_id..=23 {
        let due = if id == first_id {
            at(release_ms)
        } else {
            rx.deadline.unwrap()
        };
        assert!(due <= at(425));
        let out = idle_poll(&mut rx, due, 480);
        assert_eq!(out.len(), 1, "source {id} at output recovery");
        let mut expected = [0; FRAME_SAMPLES];
        assert_eq!(
            reference.decode_original(format, &units[id], &mut expected),
            1
        );
        if id == first_id {
            ramp(&mut expected, true);
        }
        assert!(
            out[0].0.as_slice() == expected.as_slice(),
            "source {id} PCM, release {release_ms} ms"
        );
        assert_eq!(out[0].1, id == 22);
        assert_eq!(out[0].2, if id == 23 { idle_tag(400) } else { None });
    }
    let e = rx.take_decode_evidence();
    assert_eq!(e.history_frames, if expect_history { 480 } else { 0 });
    assert_eq!(
        (e.original_frames, e.repeat_frames, e.plc_frames),
        (480, 0, 0)
    );
}

#[test]
fn queued_restart_uses_live_history_supplier_near_its_own_expiry() {
    restart_with_separate_history_supplier(402, true);
}

#[test]
fn queued_restart_skips_expired_history_supplier_and_preserves_live_primary() {
    restart_with_separate_history_supplier(408, false);
}

#[test]
fn restart_can_spend_exactly_one_history_interval_before_primary_expires() {
    let units = encoded_units(1, 14);
    let start = Instant::now();
    let resumed = start + Duration::from_millis(200);
    let carrier = frame(13, 1, &units[13], Some(&units[12]));
    let mut rx = empty_after_six_missing(start, &units[0]);
    rx.ingest(&carrier, resumed);
    assert!(idle_poll(&mut rx, resumed + JITTER_HOLD, 0).is_empty());

    let expires = rx.blocks[0].expires;
    let first = idle_poll(&mut rx, expires - FRAME_TIME, 480);
    assert_eq!(first.len(), 1);
    assert!(first[0].1);
    assert_eq!(rx.deadline, Some(expires));
    let second = idle_poll(&mut rx, expires, 480);
    assert_eq!(second.len(), 1);
    assert!(!second[0].1);
    let e = rx.take_decode_evidence();
    assert_eq!(
        (e.original_frames, e.history_frames, e.plc_frames),
        (480, 480, 0)
    );
}
