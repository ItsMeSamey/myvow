#[cfg(feature = "audio-latency")]
#[test]
fn due_stereo_head_behind_167_frames() {
    use crate::{Config, Mode, PairingKey, Session};
    use std::sync::atomic::Ordering;
    fn run(
        timed: bool,
        late: bool,
        early: bool,
        width: usize,
        prefix: usize,
        warmup: &[usize],
    ) -> (usize, Vec<i16>) {
        let ses = Session::start(Config {
            bind: "127.0.0.1:0".parse().unwrap(),
            mode: Mode::Host,
            key: PairingKey::generate().unwrap(),
        })
        .unwrap();
        ses.shutdown();
        let s = &*ses.inner;
        s.connected.store(true, Ordering::Release);
        s.stopped.store(false, Ordering::Release);
        let units = encoded_units(1, 7);
        let mut rx = warm(s.start + Duration::from_secs(1), &units, false, 8);
        let poll = |rx: &mut Playback, at: Instant| {
            rx.drain_to_route_budget(
                at,
                Some(s),
                1,
                || s.playback_capacity(),
                |epoch, frames, step| s.reuse_playback_reserve(*epoch, frames, step),
                |route, pcm, _, rec, _, st| {
                    (s.enqueue_decoded_playback(route, pcm, rec, st, |_, _| {}) == pcm.len())
                        .then_some(route)
                },
            )
        };
        s.enqueue_playback(&[120; 4 * FRAME_SAMPLES]);
        let warm_width = *warmup.last().unwrap();
        for &frames in warmup {
            let mut warm_output = vec![0; frames * CHANNELS];
            assert_eq!(ses.pull_playback(&mut warm_output), warm_output.len());
        }
        let historical_max = *warmup.iter().max().unwrap();
        assert_eq!(s.playout.device_callback_frames(), historical_max);
        assert_eq!(s.playout.stable_callback(), Some((s.playout.device_generation(), warm_width)));
        let settled_smaller = warm_width < historical_max;
        let due2 = rx.deadline.unwrap();
        rx.ingest(
            &frame(2, 1, &units[2], None),
            due2 - Duration::from_millis(8),
        );
        poll(&mut rx, due2);
        let due = rx.deadline.unwrap();
        s.playback.discard(s.playback.len() - prefix * CHANNELS);
        // When one callback can still be filled, delay the receive worker
        // through the next pull too. Keep the marker inside the second pull.
        let paired = prefix >= width && warm_width == width;
        let tag = AudioTag {
            commitment: s.latency.presentation_admission(
                s.audio_evidence.link_generation.load(Ordering::Acquire)),
            frame: if paired || settled_smaller { 11 } else { 160 },
            timing: crate::CaptureTiming {
                time_ns: 123456789,
                uncertainty_ns: 4,
            },
        };
        if !late {
            rx.ingest_record(
                &frame(3, 1, &units[3], None),
                due - Duration::from_micros(if paired { 7125 } else { 14540 }),
                Some(tag),
                false,
                Some(s.playback_capacity().1),
            );
        }
        if late && settled_smaller {
            // The next ordinal was received but cannot supply the missing head.
            assert_eq!(rx.ingest_record(
                &frame(4, 1, &units[4], None),
                due - Duration::from_millis(2),
                Some(tag),
                false,
                Some(s.playback_capacity().1),
            ), Arrival::Accepted { signal: true });
        }
        let mut oracle = PrimaryDecoder::new().unwrap();
        assert!(rx.decoder.copy_lc3_state_to(&mut oracle));
        let mut expected = [0; FRAME_SAMPLES];
        oracle.decode_source(PrimaryFormat::Lc3Stereo10, &units[3], &mut expected);
        poll(&mut rx, due - Duration::from_millis(2));
        assert_eq!(rx.next, Some(3));
        assert_eq!(rx.deadline, Some(due));
        let parked = rx.parked_cue().is_some();
        if settled_smaller {
            assert_eq!(parked, !late);
        }
        if parked {
            assert_eq!(rx.cue_buffer.as_ref().unwrap().pcm, expected);
        }
        let when = if paired {
            let first_at = due - Duration::from_micros(250);
            s.playback.set_demand_test_time(Some(first_at));
            let mut leading = vec![0; width * CHANNELS];
            let first = ses.pull_playback_timed(&mut leading);
            assert_eq!(first.samples, leading.len());
            assert!(first.marker.is_none());
            first_at + frame_duration(width)
        } else if early {
            due - Duration::from_micros(1)
        } else {
            due + Duration::from_micros(266)
        };
        s.playback.set_demand_test_time(Some(when));
        let mut pcm = vec![0; width * CHANNELS];
        let (n, mark) = if timed {
            let r = ses.pull_playback_timed(&mut pcm);
            (r.samples, r.marker.map(|(_, m)| m.timing.time_ns))
        } else {
            (ses.pull_playback(&mut pcm), None)
        };
        eprintln!(
            "timed={timed} late={late} early={early} width={width} prefix={prefix} parked={parked} supported={} mark={mark:?}",
            n / 2
        );
        if paired && width == 480 && prefix == 500 {
            // The nominal prefix covers one complete decoder period. Once the
            // worker misses its next turn, only the unread prefix is available.
            assert!(n > 0 && n < width * CHANNELS);
            assert_eq!(mark, None);
        } else if paired {
            assert_eq!(n, width * CHANNELS);
            if prefix == 250 && width == 192 && timed {
                assert_eq!(mark, Some(123456789));
            }
        } else if !late && !early && width == warm_width && prefix < width {
            assert_eq!(n / 2, width);
            if timed && (width == 480 || settled_smaller) {
                assert_eq!(mark, Some(123456789));
            }
        } else if prefix == 167 && width >= 174 {
            assert_eq!(n / 2, 174);
            assert_eq!(mark, None);
        }
        if late {
            rx.ingest_record(
                &frame(3, 1, &units[3], None),
                due + Duration::from_micros(738),
                None,
                false,
                Some(s.playback_capacity().1),
            );
        }
        let resumed = (due + Duration::from_millis(1)).max(when + Duration::from_micros(100));
        s.playback.set_demand_worker_test_time(Some(resumed));
        poll(&mut rx, resumed);
        assert_eq!(rx.next, Some(4));
        assert_eq!(rx.applied_extra, 8 * FRAMES_PER_MS);
        assert_eq!(s.playout.recovery_frames(), 0);
        let mut after = PrimaryDecoder::new().unwrap();
        assert!(rx.decoder.copy_lc3_state_to(&mut after));
        for source in &units[4..6] {
            let mut actual = [0; FRAME_SAMPLES];
            oracle.decode_source(PrimaryFormat::Lc3Stereo10, source, &mut expected);
            after.decode_source(PrimaryFormat::Lc3Stereo10, source, &mut actual);
            assert_eq!(actual, expected);
        }
        if prefix >= crate::playout::paired_callback_reserve(warm_width)
            || (prefix == 500 && warm_width == 480)
            || late
        {
            assert!(!parked);
        }
        (n, pcm)
    }
    for (late, early, w, p) in [
        (false, false, 480, 167),
        (false, true, 480, 167),
        (true, false, 480, 167),
        (false, false, 960, 167),
        (false, false, 192, 167),
        (false, false, 96, 167),
        (false, false, 480, 500),
    ] {
        assert_eq!(
            run(false, late, early, w, p, &[480; 3]),
            run(true, late, early, w, p, &[480; 3])
        );
    }
    // The full-period callback must hear exactly the nominal waveform even
    // when the next authentic original is already available to the decoder.
    let available = run(true, false, false, 480, 500, &[480; 3]);
    let withheld = run(true, true, false, 480, 500, &[480; 3]);
    assert_eq!(available, withheld);
    for width in [96, 192, 240] {
        assert_eq!(
            run(false, false, false, width, 32, &[width; 3]),
            run(true, false, false, width, 32, &[width; 3])
        );
    }
    // A 250-frame prefix covers the first 192-frame pull. The second must
    // render the already-received source. 448 frames cover both callbacks.
    for prefix in [192, 250, 315, 448] {
        assert_eq!(
            run(false, false, false, 192, prefix, &[192; 3]),
            run(true, false, false, 192, prefix, &[192; 3])
        );
    }
    // On one real route a backed 480-frame callback permanently sets the
    // high-water mark. Two subsequent full 192-frame pulls establish the
    // current width. Only that width can use the ready source when due.
    for (late, early, width) in [
        (false, false, 192), (false, true, 192), (true, false, 192),
        (false, false, 480),
    ] {
        let history = [480, 192, 192];
        assert_eq!(
            run(false, late, early, width, 167, &history),
            run(true, late, early, width, 167, &history)
        );
    }
}
