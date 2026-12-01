// Integrate as a cfg(test) child module of codec.rs. Review-only fixture;
// no production changes and no claim of acoustic or all-codec qualification.
use super::*;

fn packet(encoder: &mut PrimaryEncoder, sequence: u64, slots: u8, next: u8,
          plan: PrimaryEncoding) -> Vec<u8> {
    let pcm: Vec<i16> = (0..FRAME_SAMPLES * usize::from(slots)).map(|i| {
        let frame = sequence as usize * 480 + i / CHANNELS;
        ((frame as f64 * if i % CHANNELS == 0 { 0.043 } else { 0.071 }).sin() * 6000.0) as i16
    }).collect();
    let mut bytes = [0; MAX_PACKET];
    let len = encoder.encode(&pcm, plan, &mut bytes).unwrap();
    let mut result = typed_header(sequence, true, next, plan.format, false).to_vec();
    result.extend_from_slice(&bytes[..len]);
    result
}

fn capacity(route: u64) -> OutputCapacity {
    OutputCapacity {
        staging_advance: 0, writable_frames: OUTPUT_CEILING, route_frames: 0,
        playing_route: Some(route), callback_frames: 192, stable_callback: None,
    }
}

#[test]
fn learned_target_survives_same_route_lc3_duration_and_opus_transitions() {
    let start = Instant::now();
    let mut rx = Playback::new(PrimaryDecoder::new().unwrap(), start);
    let mut encoder = PrimaryEncoder::new().unwrap();
    let opus = PrimaryEncoding::selected(Rate::default(), 0, crate::SendCodec::Opus,
        0, crate::SendChannels::Stereo, crate::OpusSignal::Music);
    let plans = [
        (0, 1, 2, PrimaryEncoding::new(64_000, 1)),
        (1, 2, 1, PrimaryEncoding::new(64_000, 2)),
        (3, 1, 1, opus),
        (4, 1, 1, PrimaryEncoding::new(64_000, 1)),
    ];
    let route = 17;
    for (index, (sequence, slots, next, plan)) in plans.into_iter().enumerate() {
        let received = start + FRAME_TIME * sequence as u32;
        let bytes = packet(&mut encoder, sequence, slots, next, plan);
        assert!(matches!(rx.ingest(&bytes, received), Arrival::Accepted { .. }));
        if index == 0 {
            // Seed already-earned hold: this guard tests its lifecycle, not learning.
            rx.set_measured_hold_route(route);
            rx.measured_hold.target = 27 * FRAMES_PER_MS;
            rx.applied_extra = rx.measured_hold.target;
        }
        let due = rx.deadline.unwrap();
        let mut publications = 0;
        rx.drain_to_route(due, || (route, capacity(route)), |_, _, _| 0,
            |owner, pcm, concealed, recovery, _, _| {
                assert_eq!(owner, route);
                assert!(!concealed);
                assert_eq!(pcm.len(), FRAME_SAMPLES * usize::from(slots));
                assert_eq!(recovery, 0);
                publications += 1;
                Some(owner)
            });
        assert_eq!(publications, 1);
        assert_eq!(rx.next, Some(sequence + u64::from(slots)));
        assert_eq!(rx.measured_hold.target, 27 * FRAMES_PER_MS);
        assert_eq!(rx.applied_extra, 27 * FRAMES_PER_MS);
    }
    assert_eq!(rx.take_decode_evidence().plc_frames, 0);
}

#[test]
fn route_change_keeps_owned_source_and_returns_applied_hold_in_full_native_blocks() {
    let start = Instant::now();
    let mut rx = Playback::new(PrimaryDecoder::new().unwrap(), start);
    let mut encoder = PrimaryEncoder::new().unwrap();
    let plan = PrimaryEncoding::new(64_000, 1);
    let bytes = packet(&mut encoder, 0, 1, 1, plan);
    rx.ingest(&bytes, start);
    rx.set_measured_hold_route(17);
    rx.measured_hold.target = 27 * FRAMES_PER_MS;
    rx.applied_extra = rx.measured_hold.target;
    let due = rx.deadline;
    rx.measured_pcm.grow(rx.applied_extra);
    let owned = rx.blocks[0].data;
    let expires = rx.blocks[0].expires;
    rx.set_measured_hold_route(18);
    assert_eq!(rx.measured_hold.target, 0);
    assert_eq!(rx.applied_extra, 27 * FRAMES_PER_MS);
    assert_eq!(rx.deadline, due);
    assert_eq!(rx.blocks[0].data, owned);
    assert_eq!(rx.blocks[0].expires, expires);
    let mut published_frames = 0;
    let mut released_frames = 0;
    for sequence in 0..3 {
        if sequence != 0 {
            let bytes = packet(&mut encoder, sequence, 1, 1, plan);
            rx.ingest(&bytes, start + FRAME_TIME * sequence as u32);
        }
        let applied = rx.applied_extra;
        rx.drain_to_route(rx.deadline.unwrap(), || (18, capacity(18)), |_, _, _| {
            panic!("returning old applied hold must not reuse another route's reserve")
        }, |route, pcm, concealed, recovery, _, state| {
            assert_eq!(route, 18);
            assert!(!concealed);
            assert_eq!(pcm.len(), FRAME_SAMPLES);
            assert_eq!(recovery, 0);
            assert_eq!(state.measured_recovery, None);
            published_frames += pcm.len() / CHANNELS;
            released_frames += recovery;
            Some(route)
        });
        assert_eq!(rx.applied_extra, applied - SLEW_FRAMES);
        assert_eq!(rx.next, Some(sequence + 1));
    }
    assert_eq!(published_frames, 3 * FRAME_SAMPLES / CHANNELS);
    assert_eq!(released_frames, 0);
    assert_eq!(rx.take_decode_evidence().plc_frames, 0);
}
