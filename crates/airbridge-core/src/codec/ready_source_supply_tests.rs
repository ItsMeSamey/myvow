use super::*;

#[test]
fn ordinary_buffer_growth_cannot_advance_a_native_source_deadline() {
    let encoded = startup_units(3);
    let frames = FRAME_SAMPLES / CHANNELS;
    for prefix in [0, 1, 64, 238] {
        let start = Instant::now();
        let mut speaker = Speaker::buffered(start, &[]);
        speaker.playback.set_protection_preference(100);
        speaker.playback.applied_extra = 36 * SLEW_FRAMES;
        speaker.playback.target_extra = speaker.playback.applied_extra;
        let initial = vec![2300; 3 * FRAME_SAMPLES];
        assert_eq!(speaker.queue.push(&initial), initial.len());
        speaker.render(frames);
        speaker.render(frames);
        assert_eq!(speaker.queue.push(&initial[..FRAME_SAMPLES]), FRAME_SAMPLES);
        speaker.receive(&packet(0, &encoded[0], None), start);
        speaker.receive(&packet(1, &encoded[1], None), start + FRAME_TIME);
        let first_due = speaker.playback.deadline.unwrap();
        speaker.poll_with_observed_callbacks(first_due, true).expect("first genuine source");
        let last_due = speaker.playback.deadline.unwrap();
        let due = last_due + FRAME_TIME + frame_duration(SLEW_FRAMES);
        speaker.playback.target_extra = MAX_EXTRA_FRAMES;
        speaker.receive(&packet(2, &encoded[2], None), due - Duration::from_micros(12_263));
        let keep = (238 + 48) * CHANNELS;
        speaker.queue.discard(speaker.queue.len().checked_sub(keep).unwrap());
        let previous = speaker.poll_with_observed_callbacks(last_due, true).expect("preceding original");
        assert_eq!(previous.len(), (frames + SLEW_FRAMES) * CHANNELS);
        assert_eq!(speaker.playback.deadline, Some(due));
        speaker.render(frames);
        assert_eq!(speaker.playout.stable_callback(), Some((speaker.playout.device_generation(), frames)));
        speaker.queue.discard(speaker.queue.len().checked_sub(prefix * CHANNELS).unwrap());
        let _ = speaker.playback.take_decode_evidence();
        for before in [9_800, 75] {
            let now = due - Duration::from_micros(before);
            let queued = speaker.queue.len();
            assert!(speaker.poll_with_observed_callbacks(now, true).is_none());
            assert_eq!(speaker.playback.next_wake(), Some(due));
            assert_eq!(speaker.queue.len(), queued);
            assert_eq!(speaker.playback.next, Some(2));
        }
        let published = speaker.poll_with_observed_callbacks(due, true).unwrap();
        assert_eq!(published.len(), (frames + SLEW_FRAMES) * CHANNELS);
        assert_eq!(speaker.playback.next, Some(3));
        let evidence = speaker.playback.take_decode_evidence();
        assert_eq!((evidence.original_frames, evidence.history_frames, evidence.plc_frames),
                   (frames as u64, 0, 0));
    }
}
