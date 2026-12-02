use super::{RESAMPLE_UNIT, SampleRing};
use crate::{CHANNELS, codec::FRAME_SAMPLES};
use std::time::{Duration, Instant};

const ROUTE: u64 = 11;
const DEVICE: u64 = 42;
const UNTOUCHED: i16 = -30101;

fn original() -> [i16; FRAME_SAMPLES] {
    std::array::from_fn(|i| {
        if i % CHANNELS == 0 {
            1000 + i as i16
        } else {
            -2000 - i as i16
        }
    })
}

fn park(ring: &SampleRing, due: Instant, end: Instant) -> usize {
    ring.push_demand_timed_with(
        ROUTE,
        DEVICE,
        ring.demand_registration_epoch(), crate::codec::DemandCondition::RecoveryDebt,
        due,
        due,
        end,
        &original(),
        |_, _| {},
    )
    .expect("park the full authentic frame")
}

fn begin(ring: &SampleRing, time: Instant, requested_frames: usize) {
    ring.set_demand_test_time(Some(time));
    let entry = ring.demand_callback_entry(requested_frames);
    ring.begin_demand_callback(Some(ROUTE), DEVICE, entry);
}

fn read(ring: &SampleRing, out: &mut [i16]) -> usize {
    ring.pop_resampled(out, &mut 0, RESAMPLE_UNIT).samples
}

#[test]
fn callback_before_deadline_keeps_only_ordinary_prefix_when_first_need_is_later() {
    let ring = SampleRing::playback(2048);
    let due = Instant::now() + Duration::from_millis(2);
    let prefix = [17; 20 * CHANNELS];
    assert_eq!(ring.push(&prefix), prefix.len());
    let start = park(&ring, due, due + Duration::from_millis(30));
    assert_eq!(start, prefix.len());
    // Twenty ordinary frames at 48 kHz last longer than the 389 µs to D.
    ring.set_demand_test_time(Some(due - Duration::from_micros(389)));
    let entry = ring.demand_callback_entry(32);
    ring.set_demand_test_time(Some(due + Duration::from_millis(1)));
    ring.begin_demand_callback(Some(ROUTE), DEVICE, entry);
    let mut out = [UNTOUCHED; 32 * CHANNELS];
    assert_eq!(read(&ring, &mut out), prefix.len());
    assert_eq!(&out[..prefix.len()], &prefix);
    assert!(out[prefix.len()..].iter().all(|&s| s == UNTOUCHED));
    let mut second = [UNTOUCHED; 2];
    assert_eq!(read(&ring, &mut second), 0);
    assert_eq!(second, [UNTOUCHED; 2]);
    assert_eq!(ring.read_cursor(), start);
}

#[test]
fn normal_publication_during_early_callback_matches_ordinary_push() {
    let due = Instant::now() + Duration::from_millis(2);
    let prefix = [23; 2 * CHANNELS];
    for publish in [false, true] {
        let baseline = SampleRing::playback(2048);
        let ring = SampleRing::playback(2048);
        assert_eq!(baseline.push(&prefix), prefix.len());
        assert_eq!(ring.push(&prefix), prefix.len());
        let start = park(&ring, due, due + Duration::from_millis(30));
        let early = due - Duration::from_nanos(1);
        begin(&baseline, early, 16);
        begin(&ring, early, 16);
        ring.set_demand_test_time(Some(due));
        if publish {
            assert_eq!(baseline.push(&original()), FRAME_SAMPLES);
            ring.set_demand_worker_test_time(Some(due));
            assert!(ring.publish_demand_with(ROUTE, Some(DEVICE), start, || {}));
        }
        let mut actual = [UNTOUCHED; 16 * CHANNELS];
        let mut ordinary = actual;
        let ordinary_count = read(&baseline, &mut ordinary);
        assert_eq!(read(&ring, &mut actual), ordinary_count);
        assert_eq!(actual, ordinary);
        assert_eq!(
            ordinary_count,
            if publish {
                ordinary.len()
            } else {
                prefix.len()
            }
        );
        assert_eq!(ring.read_cursor(), baseline.read_cursor());
    }
}

#[test]
fn due_and_expiry_are_inclusive_but_partial_expired_tail_is_hidden() {
    let ring = SampleRing::playback(2048);
    let due = Instant::now();
    let expires = due + Duration::from_millis(20);
    let start = park(&ring, due, expires);
    let expected = original();
    let mut next = 0;
    for time in [due, due + Duration::from_millis(16), expires] {
        begin(&ring, time, 4);
        let mut out = [UNTOUCHED; 4 * CHANNELS];
        assert_eq!(read(&ring, &mut out), out.len());
        assert_eq!(&out, &expected[next..next + out.len()]);
        next += out.len();
        ring.end_demand_callback();
    }
    begin(&ring, expires + Duration::from_nanos(1), 4);
    let mut out = [UNTOUCHED; 4 * CHANNELS];
    assert_eq!(read(&ring, &mut out), 0);
    assert_eq!(out, [UNTOUCHED; 4 * CHANNELS]);
    assert_eq!(ring.read_cursor(), start + next);
    let end = start + FRAME_SAMPLES;
    assert_eq!(ring.cancel_demand(ROUTE, start), Some(end));
    assert_eq!(ring.cancel_demand(ROUTE, start), None);
    assert!(!ring.publish_demand_with(ROUTE, Some(DEVICE), start, || panic!("cancelled frame")));
    let fresh = [-811, 716];
    assert_eq!(ring.push(&fresh), fresh.len());
    assert_eq!(read(&ring, &mut out), 0);
    ring.skip_cancelled_prefix();
    assert_eq!(ring.read_cursor(), end);
    assert_eq!(read(&ring, &mut out), fresh.len());
    assert_eq!(&out[..fresh.len()], &fresh);
}

#[test]
fn publication_after_partial_cue_read_accounts_once_without_replaying_prefix() {
    let ring = SampleRing::playback(2048);
    let due = Instant::now();
    let start = park(&ring, due, due + Duration::from_millis(30));
    let expected = original();
    begin(&ring, due, 13);
    let mut first = [UNTOUCHED; 13 * CHANNELS];
    assert_eq!(read(&ring, &mut first), first.len());
    assert_eq!(&first, &expected[..first.len()]);
    ring.end_demand_callback();
    assert_eq!(ring.nominal_len(), 0);
    let mut publications = 0;
    ring.set_demand_worker_test_time(Some(due));
    assert!(ring.publish_demand_with(ROUTE, Some(DEVICE), start, || publications += 1));
    assert!(!ring.publish_demand_with(ROUTE, Some(DEVICE), start, || publications += 1));
    assert_eq!(publications, 1);
    assert_eq!(ring.nominal_len(), expected.len() - first.len());
    let mut rest = [UNTOUCHED; FRAME_SAMPLES];
    let n = read(&ring, &mut rest);
    assert_eq!(n, expected.len() - first.len());
    assert_eq!(&rest[..n], &expected[first.len()..]);
    assert_eq!(ring.read_cursor(), start + expected.len());
    assert_eq!(read(&ring, &mut rest), 0);
}

#[test]
fn stop_invalidates_registration_and_entry_even_when_route_and_device_are_reused() {
    let ring = SampleRing::playback(2048);
    let due = Instant::now();
    let end = due + Duration::from_millis(30);
    let old_registration = ring.demand_registration_epoch();
    let start = park(&ring, due, end);
    ring.set_demand_test_time(Some(due));
    let entry = ring.demand_callback_entry(8);
    ring.break_demand_continuity();
    ring.begin_demand_callback(Some(ROUTE), DEVICE, entry);
    let mut out = [UNTOUCHED; 8 * CHANNELS];
    assert_eq!(read(&ring, &mut out), 0);
    assert_eq!(out, [UNTOUCHED; 8 * CHANNELS]);
    assert!(!ring.publish_demand_with(ROUTE, Some(DEVICE), start, || panic!("retired frame")));
    assert_eq!(
        ring.cancel_demand(ROUTE, start),
        Some(start + FRAME_SAMPLES)
    );
    ring.skip_cancelled_prefix();
    assert_ne!(ring.demand_registration_epoch(), old_registration);
    let before = ring.write_cursor();
    assert_eq!(
        ring.push_demand_timed_with(
            ROUTE,
            DEVICE,
            old_registration, crate::codec::DemandCondition::RecoveryDebt,
            due,
            due,
            end,
            &original(),
            |_, _| panic!("retired registration"),
        ),
        None
    );
    assert_eq!(ring.write_cursor(), before);
    assert_eq!(park(&ring, due, end), before);
    begin(&ring, due, 8);
    assert_eq!(read(&ring, &mut out), out.len());
    assert_eq!(&out, &original()[..out.len()]);
}

#[test]
fn parking_after_callback_entry_does_not_authorize_that_callback() {
    let due = Instant::now() + Duration::from_millis(1);
    let ring = SampleRing::playback(2048);
    ring.demand_registration_epoch();
    let entry = ring.demand_callback_entry(16);
    let start = park(&ring, due, due + Duration::from_millis(20));
    ring.set_demand_test_time(Some(due + Duration::from_millis(1)));
    ring.begin_demand_callback(Some(ROUTE), DEVICE, entry);
    let mut out = [UNTOUCHED; 16 * CHANNELS];
    assert_eq!(read(&ring, &mut out), 0);
    assert_eq!(out, [UNTOUCHED; 16 * CHANNELS]);
    assert_eq!(ring.read_cursor(), start);
    ring.end_demand_callback();
    begin(&ring, due + Duration::from_millis(2), 16);
    assert_eq!(read(&ring, &mut out), out.len());
    assert_eq!(&out, &original()[..out.len()]);
}

#[test]
fn no_clock_override_uses_real_monotonic_time_for_due_original() {
    let ring = SampleRing::playback(2048);
    let now = Instant::now();
    let span = Duration::from_secs(300);
    park(&ring, now - span, now + span);
    ring.set_demand_test_time(None);
    let entry = ring.demand_callback_entry(16);
    ring.begin_demand_callback(Some(ROUTE), DEVICE, entry);
    let mut out = [UNTOUCHED; 16 * CHANNELS];
    assert_eq!(read(&ring, &mut out), out.len());
    assert_eq!(&out, &original()[..out.len()]);
}

#[test]
fn stop_after_publication_claim_preserves_one_accounted_ordinary_original() {
    let ring = SampleRing::playback(2048);
    let due = Instant::now();
    let start = park(&ring, due, due + Duration::from_millis(30));
    let mut accounted = 0;
    ring.set_demand_worker_test_time(Some(due));
    assert!(ring.publish_demand_with(ROUTE, Some(DEVICE), start, || {
        accounted += 1;
        ring.break_demand_continuity();
    }));
    assert!(!ring.publish_demand_with(ROUTE, Some(DEVICE), start, || accounted += 1));
    assert_eq!(accounted, 1);
    assert_eq!(ring.cancel_demand(ROUTE, start), None);
    assert_eq!(ring.nominal_len(), FRAME_SAMPLES);
    let mut output = [UNTOUCHED; FRAME_SAMPLES];
    assert_eq!(ring.pop(&mut output), output.len());
    assert_eq!(output, original());
    assert_eq!(ring.nominal_len(), 0);
}

#[test]
fn expired_worker_cannot_publish_unheard_or_partly_heard_audio() {
    let now = Instant::now();
    let due = now - Duration::from_secs(300);
    let expires = now + Duration::from_secs(300);
    for heard_frames in [0, 6] {
        let ring = SampleRing::playback(2048);
        let start = park(&ring, due, expires);
        if heard_frames != 0 {
            begin(&ring, due, heard_frames);
            let mut heard = [UNTOUCHED; 6 * CHANNELS];
            assert_eq!(read(&ring, &mut heard), heard.len());
            assert_eq!(&heard, &original()[..heard.len()]);
            ring.end_demand_callback();
        }
        let read_before = ring.read_cursor();
        let write_before = ring.write_cursor();
        assert_eq!(read_before, start + heard_frames * CHANNELS);
        assert_eq!(write_before, start + FRAME_SAMPLES);

        // Only the worker is late. Using the callback clock would wrongly
        // publish this original and charge it to recovery.
        ring.set_demand_test_time(Some(due));
        ring.set_demand_worker_test_time(Some(expires + Duration::from_nanos(1)));
        let mut charged = 0;
        assert!(!ring.publish_demand_with(ROUTE, Some(DEVICE), start, || charged += 1));
        assert_eq!(charged, 0);
        assert_eq!(ring.nominal_len(), 0);
        let entry = ring.demand_callback_entry(6);
        ring.begin_demand_callback(Some(ROUTE), DEVICE, entry);
        let mut out = [UNTOUCHED; 6 * CHANNELS];
        assert_eq!(read(&ring, &mut out), 0);
        assert_eq!(out, [UNTOUCHED; 6 * CHANNELS]);
        assert_eq!(ring.read_cursor(), read_before);
        assert_eq!(ring.write_cursor(), write_before);
        ring.end_demand_callback();

        assert_eq!(ring.cancel_demand(ROUTE, start), Some(write_before));
        assert_eq!(ring.cancel_demand(ROUTE, start), None);
        ring.skip_cancelled_prefix();
        assert_eq!(ring.read_cursor(), write_before);
        let fresh = [-8101, 773];
        assert_eq!(ring.push(&fresh), fresh.len());
        assert_eq!(read(&ring, &mut out), fresh.len());
        assert_eq!(&out[..fresh.len()], &fresh);
        assert_eq!(read(&ring, &mut out), 0);
    }
}

#[test]
fn worker_can_publish_at_exact_expiry_just_once() {
    let ring = SampleRing::playback(2048);
    let due = Instant::now() + Duration::from_secs(300);
    let expires = due + Duration::from_millis(10);
    let start = park(&ring, due, expires);
    ring.set_demand_test_time(Some(expires + Duration::from_nanos(1)));
    ring.set_demand_worker_test_time(Some(expires));
    let mut charged = 0;
    assert!(ring.publish_demand_with(ROUTE, Some(DEVICE), start, || charged += 1));
    assert!(!ring.publish_demand_with(ROUTE, Some(DEVICE), start, || charged += 1));
    assert_eq!(charged, 1);
    let mut out = [UNTOUCHED; FRAME_SAMPLES];
    assert_eq!(ring.pop(&mut out), FRAME_SAMPLES);
    assert_eq!(out, original());
    assert_eq!(ring.pop(&mut out), 0);
}

#[test]
fn worker_without_clock_override_rejects_expired_original() {
    let ring = SampleRing::playback(2048);
    let now = Instant::now();
    let start = park(
        &ring,
        now - Duration::from_secs(600),
        now - Duration::from_secs(300),
    );
    assert!(!ring.publish_demand_with(ROUTE, Some(DEVICE), start, || panic!("expired frame")));
    assert_eq!(ring.nominal_len(), 0);
    assert_eq!(
        ring.cancel_demand(ROUTE, start),
        Some(start + FRAME_SAMPLES)
    );
}

#[test]
fn stable_callback_conflict_preserves_only_the_unexpired_original_on_its_output() {
    use crate::codec::DemandCondition;
    let due = Instant::now();
    let end = due + Duration::from_millis(20);
    for condition in [DemandCondition::StableCallback { device: DEVICE, frames: 8 }, DemandCondition::RecoveryDebt] {
        for (stop, late) in [(false, false), (true, false), (false, true)] {
            let ring = SampleRing::playback(2048);
            let origin = ring.demand_registration_epoch();
            let start = ring.push_demand_timed_with(
                ROUTE, DEVICE, origin, condition, due, due, end, &original(), |_,_| {},
            ).unwrap();
            // An entry captured before the competing reader has no early-claim rights.
            ring.set_demand_test_time(Some(due));
            let entry = ring.demand_callback_entry(8);
            ring.interrupt_demand_callback();
            ring.begin_demand_callback(Some(ROUTE), DEVICE, entry);
            assert_eq!(read(&ring, &mut [0; 8 * CHANNELS]), 0);
            // The callback no longer supplies any verified device observation.
            if stop { ring.break_demand_continuity(); }
            let at = if late { end + Duration::from_nanos(1) } else { due };
            ring.set_demand_worker_test_time(Some(at));
            let valid = matches!(condition, DemandCondition::StableCallback { .. }) && !stop && !late;
            assert_eq!(ring.publish_demand_with(ROUTE, None, start, || {}), valid);
            if valid {
                let mut out = [0; FRAME_SAMPLES];
                assert_eq!(read(&ring, &mut out), FRAME_SAMPLES);
                assert_eq!(out, original());
            } else {
                assert_eq!(read(&ring, &mut [0; FRAME_SAMPLES]), 0);
                assert!(ring.cancel_demand(ROUTE, start).is_some());
            }
            assert!(!ring.publish_demand_with(ROUTE, Some(DEVICE), start, || {}));
        }
    }

    for stop in [true,false] {
        let ring = SampleRing::playback(2048);
        let registration = ring.demand_registration_epoch();
        if stop { ring.break_demand_continuity(); } else { ring.interrupt_demand_callback(); }
        assert!(ring.push_demand_timed_with(
            ROUTE, DEVICE, registration, DemandCondition::StableCallback { device: DEVICE, frames: 8 },
            due, due, end, &original(), |_,_| panic!("stale registration"),
        ).is_none());
    }
}
