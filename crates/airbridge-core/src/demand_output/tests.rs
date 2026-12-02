use crate::codec::{DemandOutput, OutputState, FRAME_SAMPLES};
use crate::{Config, Mode, PairingKey, Session, CHANNELS};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

fn active_with_debt(ordinary_frames: usize) -> (Session, u64, Instant) {
    let session = Session::start(Config {
        bind: "127.0.0.1:0".parse().unwrap(),
        mode: Mode::Host,
        key: PairingKey::generate().unwrap(),
    })
    .unwrap();
    session.shutdown();
    let shared = &session.inner;
    shared.connected.store(true, Ordering::Release);
    shared.stopped.store(false, Ordering::Release);
    assert_eq!(
        shared.enqueue_playback(&[121; 3 * FRAME_SAMPLES]),
        3 * FRAME_SAMPLES
    );
    assert_eq!(
        session.pull_playback(&mut [0; FRAME_SAMPLES]),
        FRAME_SAMPLES
    );
    let route = shared.playout.playing_route().unwrap();
    let keep = ordinary_frames * CHANNELS;
    let prior = shared.playback.len();
    assert!(prior >= keep);
    shared.playback.discard(prior - keep);
    assert_eq!(shared.active_debt_route(), None);
    assert!(shared.playout.add_recovery_frames_for(route, 42));
    assert_eq!(shared.active_debt_route(), Some(route));
    let deadline = shared.start + Duration::from_secs(1);
    (session, route, deadline)
}

fn original() -> [i16; FRAME_SAMPLES] {
    std::array::from_fn(|i| [7_200, -6_100][i % CHANNELS])
}

fn regular_source() -> OutputState {
    OutputState {
        buffered: false,
        interrupts_clean_playback: false,
        measured_recovery: None,
        timing_recovery: 0,
    }
}

#[cfg(feature = "audio-latency")]
fn tag(shared: &crate::Shared, frame: usize) -> crate::codec::AudioTag {
    crate::codec::AudioTag {
        frame,
        timing: crate::latency::CaptureTiming {
            time_ns: 73_000_000,
            uncertainty_ns: 120,
        },
        commitment: shared.latency.presentation_admission(
            shared.audio_evidence.link_generation.load(Ordering::Acquire),
        ),
    }
}

#[cfg(feature = "audio-latency")]
#[test]
fn a_callback_entering_before_the_deadline_cannot_advertise_or_play_the_cue() {
    let (session, route, due) = active_with_debt(64);
    let shared = &session.inner;
    let device = shared.playout.device_generation();
    // A resumed output can fade in for 96 frames. Tag a genuine frame beyond that fade.
    let marker = tag(shared, 160);
    let start = shared
        .park_at(
            route, crate::codec::DemandCondition::RecoveryDebt,
            due,
            due + Duration::from_millis(115),
            &original(),
            Some(marker),
        )
        .unwrap();
    // Its final output frame is well after the deadline, but its actual entry is before it.
    shared
        .playback
        .set_demand_test_time(Some(due - Duration::from_nanos(1)));
    let mut pcm = [0; FRAME_SAMPLES];
    let result = session.pull_playback_timed(&mut pcm);
    assert!(result.samples > 0 && result.samples < pcm.len());
    assert!(result.marker.is_none());
    assert!(pcm.iter().all(|x| x.unsigned_abs() < 1_000));

    assert_eq!(shared.playout.device_generation(), device);
    assert_eq!(shared.playout.recovery_epoch(), route);
    shared.playback.set_demand_test_time(Some(due));
    let prior = shared.playout.recovery_frames();
    assert!(shared.promote(route, start, regular_source(), 6));
    assert_eq!(shared.playout.recovery_frames(), prior + 6);
    assert!(!shared.promote(route, start, regular_source(), 6));
    assert_eq!(shared.playout.recovery_frames(), prior + 6);

    let mut resumed = [0; 240 * CHANNELS];
    let result = session.pull_playback_timed(&mut resumed);
    assert_eq!(result.samples, resumed.len());
    let (frame, heard) = result
        .marker
        .expect("first on-time rendering of the original");
    assert_eq!(heard.timing.time_ns, marker.timing.time_ns);
    assert!(resumed[frame * CHANNELS] > 6_000 && resumed[frame * CHANNELS + 1] < -5_000);
    let mut following = [0; 120 * CHANNELS];
    let result = session.pull_playback_timed(&mut following);
    assert_eq!(result.samples, following.len());
    assert!(result.marker.is_none());
}

#[cfg(feature = "audio-latency")]
#[test]
fn the_first_callback_using_the_original_owns_its_marker_and_promotion_charges_once() {
    let (session, route, due) = active_with_debt(64);
    let shared = &session.inner;
    let source_mark = tag(shared, 32);
    let start = shared
        .park_at(
            route, crate::codec::DemandCondition::RecoveryDebt,
            due,
            due + Duration::from_millis(115),
            &original(),
            Some(source_mark),
        )
        .unwrap();
    shared
        .playback
        .set_demand_test_time(Some(due + Duration::from_millis(16)));
    let mut pcm = [0; 192 * CHANNELS];
    let output = session.pull_playback_timed(&mut pcm);
    assert_eq!(output.samples, pcm.len());
    let (frame, heard) = output
        .marker
        .expect("first callback containing the tagged original");
    assert_eq!(heard.timing.time_ns, source_mark.timing.time_ns);
    assert!(frame >= 64);
    assert!(pcm[frame * CHANNELS] > 6_000 && pcm[frame * CHANNELS + 1] < -5_000);
    let prior = shared.playout.recovery_frames();
    assert!(shared.promote(route, start, regular_source(), 6));
    assert_eq!(shared.playout.recovery_frames(), prior + 6);
    assert!(!shared.promote(route, start, regular_source(), 6));
    assert_eq!(shared.playout.recovery_frames(), prior + 6);
    let next = session.pull_playback_timed(&mut pcm);
    assert_eq!(next.samples, pcm.len());
    assert!(next.marker.is_none());
}

#[cfg(feature = "audio-latency")]
#[test]
fn a_worker_promoted_original_is_timed_only_in_its_audible_callback() {
    let (session, route, due) = active_with_debt(64);
    let shared = &session.inner;
    let marker = tag(shared, 210);
    let start = shared
        .park_at(
            route, crate::codec::DemandCondition::RecoveryDebt,
            due,
            due + Duration::from_millis(115),
            &original(),
            Some(marker),
        )
        .unwrap();
    assert!(shared.promote(route, start, regular_source(), 6));

    let mut pcm = [0; 160 * CHANNELS];
    let first = session.pull_playback_timed(&mut pcm);
    assert_eq!(first.samples, pcm.len());
    assert!(first.marker.is_none());
    let second = session.pull_playback_timed(&mut pcm);
    let (frame, heard) = second.marker.expect("marker in second ordinary callback");
    assert_eq!(heard.timing.time_ns, marker.timing.time_ns);
    assert!(pcm[frame * CHANNELS] > 6_000 && pcm[frame * CHANNELS + 1] < -5_000);
    let third = session.pull_playback_timed(&mut pcm);
    assert_eq!(third.samples, pcm.len());
    assert!(third.marker.is_none());
}

#[cfg(feature = "audio-latency")]
#[test]
fn cancelling_after_a_partial_read_retires_the_unheard_marker_with_its_pcm() {
    let (session, route, due) = active_with_debt(64);
    let shared = &session.inner;
    let start = shared
        .park_at(
            route, crate::codec::DemandCondition::RecoveryDebt,
            due,
            due + Duration::from_millis(115),
            &original(),
            Some(tag(shared, 240)),
        )
        .unwrap();
    shared.playback.set_demand_test_time(Some(due));
    let mut first = [0; 144 * CHANNELS];
    let output = session.pull_playback_timed(&mut first);
    assert_eq!(output.samples, first.len());
    assert!(first
        .chunks_exact(CHANNELS)
        .any(|v| v[0] > 6_000 && v[1] < -5_000));
    assert!(output.marker.is_none());

    shared.cancel(route, start);
    assert!(!shared.promote(route, start, regular_source(), 6));
    assert_eq!(
        shared.enqueue_playback(&[-1_700; FRAME_SAMPLES]),
        FRAME_SAMPLES
    );
    let mut next = [0; 120 * CHANNELS];
    let output = session.pull_playback_timed(&mut next);
    assert_eq!(output.samples, next.len());
    assert!(output.marker.is_none());
    assert!(next.iter().rev().take(32).all(|&s| s == -1_700));
}

#[test]
fn stopping_and_restarting_the_same_output_cannot_promote_its_old_cue() {
    let (session, route, due) = active_with_debt(880);
    let shared = &session.inner;
    let start = shared
        .park_at(
            route, crate::codec::DemandCondition::RecoveryDebt,
            due,
            due + Duration::from_millis(115),
            &original(),
            None,
        )
        .unwrap();
    let device = shared.playout.device_generation();
    session.discard_inactive_playback();
    // A device stop/resume can reuse both the recovery route and the hardware identifier.
    assert_eq!(shared.playout.device_generation(), device);
    assert_eq!(shared.active_debt_route(), None);
    assert_eq!(
        session.pull_playback(&mut [0; 64 * CHANNELS]),
        64 * CHANNELS
    );
    assert_eq!(shared.playout.device_generation(), device);
    assert_eq!(shared.playout.recovery_epoch(), route);
    assert!(!shared.promote(route, start, regular_source(), 6));
}

#[cfg(feature = "audio-latency")]
#[test]
fn overlapping_render_keeps_authentic_pcm_for_ordinary_publication() {
    use crate::codec::DemandCondition::StableCallback;
    const WIDTH: usize = 192;
    for partially_read in [false, true] {
        let session = Session::start(Config {
            bind: "127.0.0.1:0".parse().unwrap(), mode: Mode::Host,
            key: PairingKey::generate().unwrap(),
        }).unwrap();
        session.shutdown();
        let s = &session.inner;
        s.connected.store(true, Ordering::Release);
        s.stopped.store(false, Ordering::Release);
        s.enqueue_playback(&[121; 4 * FRAME_SAMPLES]);
        let mut out = [0; WIDTH * CHANNELS];
        for _ in 0..3 {
            assert_eq!(session.pull_playback(&mut out), out.len());
        }
        let route = s.playout.playing_route().unwrap();
        s.playback.discard(s.playback.len() - 64 * CHANNELS);
        let due = s.start + Duration::from_secs(1);
        let device = s.playout.device_generation();
        let cursors = (s.playback.read_cursor(), s.playback.write_cursor());
        for (old_route, old_device) in [(route, device.wrapping_add(2)), (route.wrapping_add(1), device)] {
            assert_eq!(s.park_at(
                old_route, StableCallback { device: old_device, frames: WIDTH },
                due, due + Duration::from_millis(30), &original(), Some(tag(s, 200)),
            ), None);
            assert_eq!((s.playback.read_cursor(), s.playback.write_cursor()), cursors);
        }
        let start = s.park_at(
            route, StableCallback { device, frames: WIDTH }, due, due + Duration::from_millis(30),
            &original(), Some(tag(s, 200)),
        ).unwrap();
        if partially_read {
            s.playback.set_demand_test_time(Some(due));
            let timing = session.pull_playback_timed(&mut out);
            assert_eq!(timing.samples, out.len());
            assert!(timing.marker.is_none());
            assert!(s.playback.read_cursor() > start);
        }
        let before = (s.playback.read_cursor(), s.playback.write_cursor());
        let reader = crate::CallbackGuard::acquire(&s.playback_reading).unwrap();
        assert_eq!(session.pull_playback(&mut out), 0);
        assert!(out.iter().all(|&v| v == 0));
        drop(reader);
        s.playback.set_demand_worker_test_time(Some(due));
        assert!(s.promote(route, start, regular_source(), 0));
        assert_eq!(before, (s.playback.read_cursor(), s.playback.write_cursor()));
        assert!(!s.promote(route, start, regular_source(), 0));
        let mut heard_marks = 0;
        for _ in 0..3 {
            let timing = session.pull_playback_timed(&mut out);
            heard_marks += usize::from(timing.marker.is_some());
        }
        assert_eq!(heard_marks, 1);
        assert_eq!(s.playback.read_cursor(), before.1);
    }
}
