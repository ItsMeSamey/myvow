//! Real Session readers, publication locks and native-opening authority.
use super::*;
use crate::{
    latency::{AudioTag, CaptureTiming, ReceivedAudioTag},
    PlaybackTiming,
};

struct Clock;
impl Clock {
    fn new() -> Self {
        set_test_now_ns(Some(1));
        Self
    }
    fn at(&self, ns: u64) {
        set_test_now_ns(Some(ns));
    }
}
impl Drop for Clock {
    fn drop(&mut self) {
        set_test_now_ns(None);
    }
}

fn prime(session: &Session, opening: &PlaybackPreroll) -> PlaybackTiming {
    assert!(opening.prepare_callback(264));
    let receipt = session.pull_playback_timed(&mut [0; 264 * CHANNELS]);
    assert_eq!(receipt.samples, 0);
    assert!(receipt.startup_eligible);
    receipt
}

fn put(session: &Session, frames: usize, sample: i16) {
    let shared = &session.inner;
    let pcm = vec![sample; frames * CHANNELS];
    let route = shared.playout.recovery_epoch();
    assert_eq!(
        shared.enqueue_playback_with(route, &pcm, 0, |_, _| {}),
        pcm.len()
    );
}

#[test]
fn successful_prime_obeys_grace_and_both_ownership_guards() {
    let clock = Clock::new();
    let session = startup_test_session();
    let mut opening = session.begin_playback_preroll();
    let mut native = session.begin_playback_startup();
    assert!(!native.arm(&mut opening, PlaybackTiming::default()));
    let receipt = prime(&session, &opening);
    assert!(native.arm(&mut opening, receipt));
    put(&session, 480, 1200);
    let before = session.inner.playback.read_cursor();
    let deadline = opening.callback_deadline_ns.load(Ordering::Relaxed);
    clock.at(deadline);
    assert!(!native.maintain(&mut opening));
    assert_eq!(session.inner.playback.read_cursor(), before);
    clock.at(deadline + 1);
    {
        let _publication = session.inner.playback_publication.lock().unwrap();
        assert!(!native.maintain(&mut opening));
        assert!(!native.arm(&mut opening, receipt));
    }
    {
        let _read = CallbackGuard::acquire(&session.inner.playback_reading).unwrap();
        assert!(!native.maintain(&mut opening));
        let conflict = session.pull_playback_timed(&mut [0; CHANNELS]);
        assert!(!conflict.startup_eligible);
        assert!(!native.arm(&mut opening, conflict));
    }
    assert_eq!(session.inner.playback.read_cursor(), before);
    assert!(native.maintain(&mut opening));
    assert_eq!(session.queued_playback_frames(), 0);
    assert_eq!(
        opening.callback_deadline_ns.load(Ordering::Relaxed),
        deadline
    );
    assert_eq!(
        session.audio_evidence().render_startup_discarded_frames,
        480
    );
}

#[test]
fn native_replacement_retires_only_its_own_authority() {
    let clock = Clock::new();
    let session = startup_test_session();
    let mut opening = session.begin_playback_preroll();
    let mut old = session.begin_playback_startup();
    let receipt = prime(&session, &opening);
    assert!(old.arm(&mut opening, receipt));
    let mut current = session.begin_playback_startup();
    let receipt = prime(&session, &opening);
    assert!(current.arm(&mut opening, receipt));
    put(&session, 480, 1300);
    clock.at(100_000_001);
    let before = session.inner.playback.read_cursor();
    assert!(!old.maintain(&mut opening));
    old.retire();
    drop(old);
    assert_eq!(session.inner.playback.read_cursor(), before);
    assert!(current.maintain(&mut opening));
    assert_eq!(session.queued_playback_frames(), 0);
}

#[test]
fn route_renewal_requires_a_new_silent_write_and_never_trims_on_arm() {
    let clock = Clock::new();
    let session = startup_test_session();
    let mut opening = session.begin_playback_preroll();
    let mut native = session.begin_playback_startup();
    let old = prime(&session, &opening);
    assert!(native.arm(&mut opening, old));
    session.reset_playback();
    put(&session, 480, 1900);
    clock.at(100_000_001);
    let before = session.inner.playback.read_cursor();
    assert!(!native.maintain(&mut opening));
    assert!(!native.arm(&mut opening, old));
    assert_eq!(session.inner.playback.read_cursor(), before);
    // Generic callback preparation may retire old PCM; the arm only seeds.
    let receipt = prime(&session, &opening);
    let before_arm = session.inner.playback.read_cursor();
    assert!(native.arm(&mut opening, receipt));
    assert_eq!(session.inner.playback.read_cursor(), before_arm);
    let seed = (opening.window.recent.time, opening.window.recent.write);
    let deadline = opening.callback_deadline_ns.load(Ordering::Relaxed);
    clock.at(101_000_001);
    assert!(native.arm(&mut opening, receipt));
    assert_eq!(
        (opening.window.recent.time, opening.window.recent.write),
        seed
    );
    assert_eq!(
        opening.callback_deadline_ns.load(Ordering::Relaxed),
        deadline
    );
    put(&session, 480, 2000);
    clock.at(200_000_001);
    assert!(native.maintain(&mut opening));
    assert_eq!(session.queued_playback_frames(), 0);
}

#[test]
fn foreign_receipts_and_stopped_sessions_cannot_arm_or_trim() {
    let clock = Clock::new();
    let session = startup_test_session();
    let other = startup_test_session();
    let mut opening = session.begin_playback_preroll();
    let mut foreign = other.begin_playback_preroll();
    let mut native = session.begin_playback_startup();
    let receipt = prime(&session, &opening);
    let foreign_receipt = prime(&other, &foreign);
    assert!(!native.arm(&mut opening, foreign_receipt));
    assert!(!native.arm(&mut foreign, receipt));
    assert!(native.arm(&mut opening, receipt));
    put(&session, 480, 2100);
    clock.at(100_000_001);
    for connected in [false, true] {
        session.inner.connected.store(connected, Ordering::Release);
        session.inner.stopped.store(connected, Ordering::Release);
        assert!(!native.arm(&mut opening, receipt));
        assert!(!native.maintain(&mut opening));
        assert_eq!(session.queued_playback_frames(), 480);
    }
}

#[test]
fn silent_and_partial_output_claims_close_the_session_fence_before_write_result() {
    let _clock = Clock::new();
    for (sample, requested) in [(0, 192), (1700, 1200)] {
        let session = startup_test_session();
        let mut opening = session.begin_playback_preroll();
        let mut native = session.begin_playback_startup();
        let receipt = prime(&session, &opening);
        assert!(native.arm(&mut opening, receipt));
        put(&session, 960, sample);
        let rendered = session.pull_playback_timed(&mut vec![0; requested * CHANNELS]);
        assert!(rendered.samples > 0);
        if requested == 1200 {
            assert!(rendered.samples < requested * CHANNELS);
        }
        assert!(session
            .inner
            .playback_source_claimed
            .load(Ordering::Acquire));
        // No successful native-write notification: a failed write cannot undo
        // this source claim. Neither peer reset nor native reopen helps.
        session.reset_playback();
        let mut reopened = session.begin_playback_startup();
        let mut new_opening = session.begin_playback_preroll();
        let fresh = prime(&session, &new_opening);
        assert!(!reopened.arm(&mut new_opening, fresh));
        assert!(!native.arm(&mut opening, receipt));
    }
}

#[test]
fn inactive_drain_does_not_claim_output_and_startup_retires_timing_tags() {
    let clock = Clock::new();
    let session = startup_test_session();
    put(&session, 960, 2200);
    let before = session.inner.playback.read_cursor();
    session.discard_inactive_playback();
    assert!(session.inner.playback.read_cursor() > before);
    assert!(!session
        .inner
        .playback_source_claimed
        .load(Ordering::Acquire));
    let mut opening = session.begin_playback_preroll();
    let mut native = session.begin_playback_startup();
    let receipt = prime(&session, &opening);
    assert!(native.arm(&mut opening, receipt));
    let shared = &session.inner;
    let route = shared.playout.recovery_epoch();
    let pcm = vec![2300; 480 * CHANNELS];
    let tag = ReceivedAudioTag::new(AudioTag {
        frame: 240,
        timing: CaptureTiming {
            time_ns: 123,
            uncertainty_ns: 0,
        },
    }, shared.latency.presentation_admission(
        shared.audio_evidence.link_generation.load(Ordering::Acquire),
    ));
    assert_eq!(
        shared.enqueue_playback_with(route, &pcm, 0, |cursor, written| {
            shared.latency.playback.store_decoded(
                cursor,
                written,
                pcm.len(),
                Some(tag),
                shared.latency.epoch.load(Ordering::Acquire),
                route,
            );
        }),
        pcm.len()
    );
    clock.at(100_000_001);
    assert!(native.maintain(&mut opening));
    assert_eq!(session.queued_playback_frames(), 0);
    assert!(shared
        .latency
        .playback
        .latest_match(shared.playback.read_cursor(), Some)
        .is_none());
    assert_eq!(
        session.audio_evidence().render_startup_discarded_frames,
        480
    );
}
