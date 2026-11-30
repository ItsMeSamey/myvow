use super::*;

#[test]
fn reset_invalidates_route_audio_without_reclaiming_physical_capacity() {
    let queue = SampleRing::new(playout::BUFFER_SAMPLES);
    let full = vec![123; playout::BUFFER_SAMPLES];
    assert_eq!(queue.push(&full), full.len());
    let before = output_capacity(&queue, 0);
    assert_eq!(before.writable_frames, 0);
    assert_eq!(before.route_frames, full.len() / CHANNELS);

    let floor = queue.write_cursor();
    let reset = output_capacity(&queue, floor);
    assert_eq!(reset.route_frames, 0);
    assert_eq!(reset.writable_frames, 0);

    queue.discard_before(floor);
    let drained = output_capacity(&queue, floor);
    assert_eq!(drained.route_frames, 0);
    assert_eq!(drained.writable_frames, full.len() / CHANNELS);
    assert_eq!(queue.push(&full[..480 * CHANNELS]), 480 * CHANNELS);
    let next = output_capacity(&queue, floor);
    assert_eq!(next.route_frames, 480);
    assert_eq!(next.writable_frames, full.len() / CHANNELS - 480);
}

#[test]
fn consumer_progress_makes_the_capacity_snapshot_conservative() {
    let queue = SampleRing::new(playout::BUFFER_SAMPLES);
    assert_eq!(queue.push(&[7; 960 * CHANNELS]), 960 * CHANNELS);
    let floor = 480 * CHANNELS;
    let before = output_capacity(&queue, floor);
    assert_eq!(before.route_frames, 480);
    let mut consumed = [0; 600 * CHANNELS];
    assert_eq!(queue.pop(&mut consumed), consumed.len());
    let after = output_capacity(&queue, floor);
    assert_eq!(after.route_frames, 360);
    assert_eq!(after.writable_frames, before.writable_frames + 600);
}

#[test]
fn parked_and_cancelled_samples_occupy_space_without_funding_admission() {
    let queue = SampleRing::playback(playout::BUFFER_SAMPLES);
    let check = |floor, physical, route| {
        let capacity = output_capacity(&queue, floor);
        assert_eq!(
            capacity.writable_frames,
            playout::BUFFER_SAMPLES / CHANNELS - physical
        );
        assert_eq!(capacity.route_frames, route);
    };
    queue.push(&[1; 14 * CHANNELS]);
    let floor = queue.write_cursor();
    queue.push(&[2; 18 * CHANNELS]);
    let due = Instant::now();
    let start = queue
        .push_demand_timed_with(
            11,
            42,
            queue.demand_registration_epoch(), crate::codec::DemandCondition::RecoveryDebt,
            due,
            due,
            due,
            &[3; codec::FRAME_SAMPLES],
            |_, _| {},
        )
        .unwrap();
    let parked = codec::FRAME_SAMPLES / CHANNELS;
    check(floor, 32 + parked, 18);

    assert_eq!(queue.cancel_demand(11, start), Some(queue.write_cursor()));
    queue.push(&[4; 7 * CHANNELS]);
    check(floor, 32 + parked + 7, 18);
    queue.discard_before(start);
    check(floor, parked + 7, 0);
    queue.skip_cancelled_prefix();
    check(floor, 7, 7);

    let floor = queue.write_cursor();
    queue.reset_demand();
    queue.push(&[5; 4 * CHANNELS]);
    check(floor, 11, 0);
    queue.discard_before(floor);
    check(floor, 4, 4);
}
