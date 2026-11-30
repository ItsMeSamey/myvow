use super::*;

#[test]
fn unrelated_future_audio_preserves_the_originals_paid_cutoff() {
    let start = Instant::now();
    let units = encoded_units(1, 6);
    let device = Device::running();
    let capacity = device.capacity();
    let original = frame(2, 1, &units[2], None);
    // Slot four even carries slot three. Neither settles the missing slot two.
    let future = frame(4, 1, &units[4], Some(&units[3]));
    for before in [true, false] {
        let mut rx = warm(start, &units, false, 20);
        let mut reference = warm(start, &units, false, 20);
        let due = rx.deadline.unwrap();
        if before {
            rx.ingest(&future, due - Duration::from_micros(400));
        }
        assert!(poll_with(&mut rx, due, capacity).is_none());
        let cutoff = rx.next_wake().unwrap();
        assert_eq!(cutoff, due + Duration::from_millis(3));
        let intermediate = due + Duration::from_micros(1450);
        if !before {
            rx.ingest(&future, intermediate);
        }
        assert!(poll_with(&mut rx, intermediate, capacity).is_none());
        assert_eq!(rx.next_wake(), Some(cutoff));
        let arrival = due + Duration::from_micros(2758);
        for decoder in [&mut rx, &mut reference] {
            assert_eq!(
                decoder.ingest(&original, arrival),
                Arrival::Accepted { signal: true }
            );
        }
        let actual = poll_with(&mut rx, arrival, capacity).unwrap();
        assert!(!actual.1);
        assert_eq!(
            actual,
            poll_with(&mut reference, arrival, capacity).unwrap()
        );
        assert_eq!(rx.deadline, reference.deadline);
        assert!(poll_with(&mut rx, cutoff, capacity).is_none());
        let evidence = rx.take_decode_evidence();
        assert_eq!(
            (
                evidence.original_frames,
                evidence.history_frames,
                evidence.plc_frames
            ),
            (SOURCE_FRAMES, 0, 0)
        );
    }
}

#[test]
fn a_plain_successor_or_an_exact_repair_ends_the_wait_immediately() {
    let start = Instant::now();
    let units = encoded_units(1, 6);
    let capacity = Device::running().capacity();
    for (id, history) in [(3, false), (3, true), (4, true)] {
        let mut rx = warm(start, &units, false, 20);
        let due = rx.deadline.unwrap();
        assert!(poll_with(&mut rx, due, capacity).is_none());
        let arrival = due + Duration::from_micros(450);
        let carrier = if history {
            frame_with_history(id, 1, &units[id], &[((id - 2) as u8, &units[2])])
        } else {
            frame(id, 1, &units[id], None)
        };
        assert_eq!(
            rx.ingest(&carrier, arrival),
            Arrival::Accepted { signal: true }
        );
        assert!(poll_with(&mut rx, arrival, capacity).is_some());
        assert!(poll_with(&mut rx, arrival, capacity).is_none());
        let evidence = rx.take_decode_evidence();
        assert_eq!(
            (evidence.history_frames, evidence.plc_frames),
            if history {
                (SOURCE_FRAMES, 0)
            } else {
                (0, SOURCE_FRAMES)
            }
        );
        assert_eq!(rx.next, Some(3));
    }
}

#[test]
fn extended_grace_requires_room_for_two_observed_callbacks() {
    let start = Instant::now();
    let units = encoded_units(1, 4);
    for (depth, expected_ms) in [(800, 1), (960, 3)] {
        let device = Device::running();
        let needed = depth * CHANNELS;
        let have = device.queue.len();
        if have > needed {
            device.queue.discard(have - needed);
        } else {
            let pad = vec![1800; needed - have];
            assert_eq!(device.queue.push(&pad), pad.len());
        }
        let capacity = device.capacity();
        assert_eq!(
            (capacity.route_frames, capacity.callback_frames),
            (depth, CALLBACK)
        );
        let mut rx = warm(start, &units, false, 20);
        let due = rx.deadline.unwrap();
        assert!(poll_with(&mut rx, due, capacity).is_none());
        let cutoff = due + Duration::from_millis(expected_ms);
        assert_eq!(rx.next_wake(), Some(cutoff));
        let richer = OutputCapacity {
            route_frames: 1200,
            ..capacity
        };
        // New depth while waiting cannot roll that source deadline forward.
        assert!(poll_with(&mut rx, cutoff - Duration::from_micros(100), richer).is_none());
        assert_eq!(rx.next_wake(), Some(cutoff));
        assert!(poll_with(&mut rx, cutoff, richer).unwrap().1);
        device.pull();
        let second = device.playout.render(
            &device.queue,
            &mut [0; FRAME_SAMPLES],
            PLAYOUT_TARGET_FRAMES,
        );
        assert_eq!(second.samples == FRAME_SAMPLES, depth == 960);
    }
}

#[test]
fn reordering_does_not_extend_payment_across_a_replaced_route_or_depleted_queue() {
    let start = Instant::now();
    let units = encoded_units(1, 5);
    let capacity = Device::running().capacity();
    for cap in [
        OutputCapacity {
            playing_route: None,
            ..capacity
        },
        OutputCapacity {
            playing_route: Some(1),
            ..capacity
        },
        OutputCapacity {
            route_frames: CALLBACK,
            ..capacity
        },
    ] {
        let mut rx = warm(start, &units, false, 20);
        let due = rx.deadline.unwrap();
        let arrival = due + Duration::from_micros(1100);
        assert!(poll_with(&mut rx, due, capacity).is_none());
        rx.ingest(&frame(4, 1, &units[4], None), arrival);
        assert!(poll_with(&mut rx, arrival, cap).unwrap().1);
        assert!(poll_with(&mut rx, arrival, capacity).is_none());
        assert_eq!(rx.take_decode_evidence().plc_frames, SOURCE_FRAMES);
    }
}

#[test]
fn an_already_overtaken_plain_successor_does_not_end_its_predecessors_wait() {
    let start = Instant::now();
    let units = encoded_units(1, 6);
    let capacity = Device::running().capacity();
    for (offset_us, carries_history, repeat_only, should_wait) in [
        (-400, false, false, true),
        (0, false, false, false),
        (400, false, false, false),
        (-400, true, false, false),
        (-400, false, true, false),
    ] {
        let mut rx = warm(start, &units, false, 20);
        let due = rx.deadline.unwrap();
        let native_at = due - Duration::from_millis(2);
        let lookahead = frame(4, 1, &units[4], carries_history.then_some(&units[3][..]));
        let put_lookahead = |rx: &mut Playback, at| {
            if repeat_only {
                assert_eq!(rx.ingest_repeat(&lookahead, at, None), Arrival::Repeat);
            } else {
                assert_eq!(
                    rx.ingest(&lookahead, at),
                    Arrival::Accepted { signal: true }
                );
            }
        };
        if offset_us <= 0 {
            put_lookahead(
                &mut rx,
                native_at - Duration::from_micros((-offset_us) as u64),
            );
        }
        let native = frame(2, 1, &units[2], None);
        assert_eq!(
            rx.ingest(&native, native_at),
            Arrival::Accepted { signal: true }
        );
        if offset_us > 0 {
            put_lookahead(&mut rx, native_at + Duration::from_micros(offset_us as u64));
        }
        assert!(!poll_with(&mut rx, due, capacity).unwrap().1);
        let next = rx.deadline.unwrap();
        let committed = poll_with(&mut rx, next, capacity);
        assert_eq!(
            committed.is_none(),
            should_wait,
            "offset={offset_us} history={carries_history} repeat={repeat_only}"
        );
        if should_wait {
            let at = next + Duration::from_micros(2758);
            assert!(rx.next_wake().unwrap() >= at);
            let exact = frame(3, 1, &units[3], None);
            assert_eq!(rx.ingest(&exact, at), Arrival::Accepted { signal: true });
            assert!(!poll_with(&mut rx, at, capacity).unwrap().1);
        }
        let evidence = rx.take_decode_evidence();
        assert_eq!(
            evidence.history_frames,
            u64::from(carries_history) * SOURCE_FRAMES
        );
        assert_eq!(
            evidence.plc_frames,
            u64::from(!should_wait && !carries_history) * SOURCE_FRAMES
        );
    }
}
