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
        warm_width: usize,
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
        for _ in 0..3 {
            let mut warm_output = vec![0; warm_width * CHANNELS];
            assert_eq!(ses.pull_playback(&mut warm_output), warm_output.len());
        }
        let due2 = rx.deadline.unwrap();
        rx.ingest(
            &frame(2, 1, &units[2], None),
            due2 - Duration::from_millis(8),
        );
        poll(&mut rx, due2);
        let due = rx.deadline.unwrap();
        s.playback.discard(s.playback.len() - prefix * CHANNELS);
        let tag = AudioTag {
            frame: 160,
            timing: crate::CaptureTiming {
                time_ns: 123456789,
                uncertainty_ns: 4,
            },
        };
        if !late {
            rx.ingest_record(
                &frame(3, 1, &units[3], None),
                due - Duration::from_micros(14540),
                Some(tag),
                false,
                Some(s.playback_capacity().1),
            );
        }
        let mut oracle = PrimaryDecoder::new().unwrap();
        assert!(rx.decoder.copy_lc3_state_to(&mut oracle));
        let mut expected = [0; FRAME_SAMPLES];
        oracle.decode_source(PrimaryFormat::Lc3Stereo10, &units[3], &mut expected);
        poll(&mut rx, due - Duration::from_millis(2));
        assert_eq!(rx.next, Some(3));
        assert_eq!(rx.deadline, Some(due));
        let parked = rx.parked_cue().is_some();
        if parked {
            assert_eq!(rx.cue_buffer.as_ref().unwrap().pcm, expected);
        }
        let when = if early {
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
        if !late && !early && width == warm_width && prefix < width {
            assert_eq!(n / 2, width);
            if timed && width == 480 {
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
        s.playback
            .set_demand_worker_test_time(Some(due + Duration::from_millis(1)));
        poll(&mut rx, due + Duration::from_millis(1));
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
        if prefix >= 480 || late {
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
            run(false, late, early, w, p, 480),
            run(true, late, early, w, p, 480)
        );
    }
    for width in [96, 192, 240] {
        assert_eq!(
            run(false, false, false, width, 32, width),
            run(true, false, false, width, 32, width)
        );
    }
}
