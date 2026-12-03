use std::cell::UnsafeCell;
use std::sync::atomic::{fence, AtomicU32, AtomicU64, AtomicU8, Ordering};

const MAX_TIMESTAMP_AGE_NS: u64 = 250_000_000;
pub(super) const MAX_QUEUED_MARKER_WAIT_NS: u64 = 500_000_000;
const DEVICE_UNCERTAINTY_NS: u64 = 2_000_000;
const NANOS_PER_SECOND: u64 = 1_000_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Timestamp {
    pub frame: u64,
    pub time_ns: u64,
    pub xruns: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct OutputFrame {
    pub frame: u64,
    pub observed_ns: u64,
    pub xruns: i32,
}

pub(super) enum DeviceTimestamp {
    Sample { frame: i64, time_ns: i64 },
    Miss,
    Unavailable,
    Unsupported,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum TimestampPoll {
    Confirmed(Timestamp),
    BufferInFlight,
    Miss,
    MissWithUnknownXruns,
    MissWithUnconfirmedWrite,
    Unavailable,
}

/// Timestamp support belongs to one AAudio stream instance.
pub(super) struct TimestampAccess {
    supported: bool,
    output_xruns: Option<u32>,
}

impl TimestampAccess {
    pub fn new() -> Self {
        Self {
            supported: true,
            output_xruns: None,
        }
    }

    pub fn supported(&self) -> bool {
        self.supported
    }

    pub fn output_xruns(&self) -> Option<u32> {
        self.output_xruns
    }

    pub fn poll(
        &mut self,
        mut xruns: impl FnMut() -> i32,
        timestamp: impl FnOnce() -> DeviceTimestamp,
        written: impl FnOnce() -> Option<u64>,
        previous_xrun: i32,
    ) -> Option<TimestampPoll> {
        self.output_xruns = None;
        if !self.supported {
            return None;
        }
        let before = xruns();
        let stamp = timestamp();
        if matches!(stamp, DeviceTimestamp::Unsupported) {
            self.supported = false;
            return None;
        }
        let written = written();
        let after = xruns();
        if before >= 0
            && after >= before
            && matches!(
                stamp,
                DeviceTimestamp::Sample { .. } | DeviceTimestamp::Miss
            )
        {
            // An advancing backend counter is valid even though that xrun can
            // make these presentation timestamps unsuitable for interpolation.
            self.output_xruns = Some(after as u32);
        }
        if matches!(stamp, DeviceTimestamp::Miss) {
            let changed_between_reads = before >= 0 && after >= 0 && before != after;
            let changed_since_anchor = previous_xrun >= 0
                && [before, after].into_iter().any(|count| count >= 0 && count != previous_xrun);
            return Some(if changed_between_reads || changed_since_anchor {
                TimestampPoll::Unavailable
            } else if before < 0 || after < 0 || previous_xrun < 0 {
                TimestampPoll::MissWithUnknownXruns
            } else if written.is_none() {
                TimestampPoll::MissWithUnconfirmedWrite
            } else {
                TimestampPoll::Miss
            });
        }
        let DeviceTimestamp::Sample { frame, time_ns } = stamp else {
            return Some(TimestampPoll::Unavailable);
        };
        let status = if frame < 0 || time_ns <= 0 || before < 0 || before != after {
            TimestampPoll::Unavailable
        } else if written.is_none_or(|written| frame as u64 > written) {
            if previous_xrun >= 0 && previous_xrun != after {
                TimestampPoll::Unavailable
            } else {
                TimestampPoll::BufferInFlight
            }
        } else {
            TimestampPoll::Confirmed(Timestamp {
                frame: frame as u64,
                time_ns: time_ns as u64,
                xruns: after,
            })
        };
        Some(status)
    }
}

/// One cached diagnostic sample written only by the AAudio supervisor. The
/// event reader skips concurrent publication to avoid reading mixed fields.
#[derive(Default)]
pub(super) struct DeviceXrunCache {
    sequence: AtomicU64,
    route: AtomicU64,
    count: AtomicU32,
    observed_ns: AtomicU64,
    failed_route: AtomicU64,
}

impl DeviceXrunCache {
    pub fn record(&self, route: u64, count: Option<u32>, now_ns: u64) {
        self.sequence.fetch_add(1, Ordering::Relaxed);
        // A reader that sees any new field must also see that this write began.
        fence(Ordering::Release);
        if self.route.load(Ordering::Relaxed) != route {
            self.route.store(route, Ordering::Relaxed);
            self.count.store(0, Ordering::Relaxed);
        }
        let observed_ns = match count {
            Some(count) if count >= self.count.load(Ordering::Relaxed) => {
                self.count.store(count, Ordering::Relaxed);
                now_ns
            }
            // An unknown or rolled-back count must never be logged as a reset.
            _ => 0,
        };
        self.observed_ns.store(observed_ns, Ordering::Relaxed);
        self.sequence.fetch_add(1, Ordering::Release);
    }

    pub fn clear(&self) {
        self.record(0, None, 0);
    }

    pub fn fail_route(&self, route: u64) {
        self.failed_route.fetch_max(route, Ordering::Release);
    }

    pub fn snapshot(&self, now_ns: u64) -> Option<(u64, u32)> {
        let sequence = self.sequence.load(Ordering::Acquire);
        if !sequence.is_multiple_of(2) {
            return None;
        }
        let route = self.route.load(Ordering::Relaxed);
        let count = self.count.load(Ordering::Relaxed);
        let observed_ns = self.observed_ns.load(Ordering::Relaxed);
        fence(Ordering::Acquire);
        if sequence != self.sequence.load(Ordering::Relaxed) {
            return None;
        }
        let age = now_ns.checked_sub(observed_ns)?;
        (route > self.failed_route.load(Ordering::Acquire)
            && observed_ns != 0
            && age <= MAX_TIMESTAMP_AGE_NS)
            .then_some((route, count))
    }
}

/// Certify a position in the callback's frame coordinates. A callback can finish
/// while Android is still writing its frames. Do not infer an offset in that gap.
pub(super) fn confirmed_frames(before: u64, written: i64, after: u64) -> Option<u64> {
    let written = u64::try_from(written).ok()?;
    (before == written && written == after).then_some(written)
}

const EMPTY: u8 = 0;
const BUSY: u8 = 1;
const READY: u8 = 2;

pub(super) struct MarkerSlot<T: Copy> {
    state: AtomicU8,
    value: UnsafeCell<Option<T>>,
}

// SAFETY: Only the holder of BUSY can access the value, with acquire/release handoff.
unsafe impl<T: Copy + Send> Sync for MarkerSlot<T> {}

impl<T: Copy> MarkerSlot<T> {
    pub fn new() -> Self {
        Self {
            state: AtomicU8::new(EMPTY),
            value: UnsafeCell::new(None),
        }
    }

    pub fn put(&self, value: T) {
        if self
            .state
            .compare_exchange(EMPTY, BUSY, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
        {
            // SAFETY: This caller exclusively owns BUSY until publishing READY.
            unsafe { self.value.get().write(Some(value)) };
            self.state.store(READY, Ordering::Release);
        }
    }

    pub fn take(&self) -> Option<T> {
        self.state
            .compare_exchange(READY, BUSY, Ordering::Acquire, Ordering::Relaxed)
            .ok()?;
        // SAFETY: This caller exclusively owns BUSY until publishing EMPTY; T is Copy.
        let value = unsafe { self.value.get().read() };
        self.state.store(EMPTY, Ordering::Release);
        value
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Presented {
    Pending,
    Unavailable,
    At { time_ns: u64, before_ns: u64, after_ns: u64 },
}

impl Timestamp {
    fn is_valid_at(self, now_ns: u64) -> bool {
        self.time_ns != 0 && self.xruns >= 0 && self.time_ns <= now_ns
    }

    fn is_fresh(self, now_ns: u64) -> bool {
        self.is_valid_at(now_ns) && now_ns - self.time_ns <= MAX_TIMESTAMP_AGE_NS
    }
}

#[derive(Clone, Copy)]
struct EarlierAnchor {
    stamp: Timestamp,
    coverage: AnchorCoverage,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AnchorCoverage { Interpolate, Enclose, Endpoints }

/// Mapping for one live AAudio output stream. Its frame positions are never reused
/// for another route, even if Android starts the replacement stream at frame zero.
pub(super) struct PresentationClock {
    sample_rate: u64,
    earlier: Option<EarlierAnchor>,
    later: Option<Timestamp>,
    missed_anchor: bool,
    gap: AnchorCoverage,
}

impl PresentationClock {
    pub fn new(sample_rate: u32) -> Self {
        Self {
            sample_rate: u64::from(sample_rate),
            earlier: None,
            later: None,
            missed_anchor: false,
            gap: AnchorCoverage::Interpolate,
        }
    }

    pub fn previous_xruns(&self) -> i32 {
        self.later.map_or(-1, |stamp| stamp.xruns)
    }

    pub fn expire_interpolation(&mut self, now_ns: u64) -> bool {
        // An in-flight write supplies no coordinate for a timestamp miss.
        self.gap = AnchorCoverage::Endpoints;
        if self.missed_anchor || self.later.is_none_or(|stamp| stamp.is_fresh(now_ns)) {
            return false;
        }
        self.miss();
        true
    }

    /// Keep the last clock point to check continuity when timestamps resume.
    /// The core still expires the already-published estimate at its original time.
    pub fn miss(&mut self) {
        self.earlier = None;
        self.missed_anchor = true;
        self.gap = AnchorCoverage::Endpoints;
    }

    pub fn confirmed_counter_miss(&mut self) {
        self.earlier = None;
        self.missed_anchor = true;
        self.gap = if self.gap == AnchorCoverage::Interpolate {
            AnchorCoverage::Enclose
        } else {
            AnchorCoverage::Endpoints
        };
    }

    /// Returns true when the caller must discard the cached measurement.
    pub fn observe(&mut self, stamp: Option<Timestamp>, now_ns: u64) -> bool {
        let Some(stamp) = stamp.filter(|stamp| stamp.is_valid_at(now_ns)) else {
            return self.clear();
        };
        let previous = self.later;
        let continuous = previous
            .is_none_or(|old| old == stamp || self.timestamp_interval(old, stamp).is_some());
        // A stale result cannot bracket new audio. If its timeline is still
        // consistent, leave the last measured latency at its original expiry.
        if !stamp.is_fresh(now_ns) {
            if !continuous {
                return self.clear();
            }
            self.miss();
            return false;
        }
        if previous == Some(stamp) {
            return false;
        }
        self.earlier = previous
            .filter(|old| continuous && old.is_fresh(now_ns))
            .map(|stamp| EarlierAnchor {
                stamp,
                coverage: if self.missed_anchor { self.gap } else { AnchorCoverage::Interpolate },
            });
        self.later = Some(stamp);
        self.missed_anchor = false;
        self.gap = AnchorCoverage::Interpolate;
        !continuous
    }

    fn clear(&mut self) -> bool {
        self.earlier = None;
        self.missed_anchor = false;
        self.gap = AnchorCoverage::Interpolate;
        self.later.take().is_some()
    }

    pub fn presented(&self, marker: OutputFrame, now_ns: u64) -> Presented {
        self.presented_observed(marker, now_ns).0
    }

    // The flag identifies only the existing unresolved-wait expiry branch;
    // valid timestamp brackets still win even after the waiting age threshold.
    pub fn presented_observed(&self, marker: OutputFrame, now_ns: u64) -> (Presented, bool) {
        if marker.observed_ns == 0 || marker.observed_ns > now_ns {
            return (Presented::Unavailable, false);
        }
        let later = self.later.filter(|stamp| stamp.is_fresh(now_ns));
        // The deadline limits waiting for an unresolved frame. Fresh device
        // anchors on this poll can already prove when the frame was presented.
        let max_wait = if later.is_some() {
            MAX_QUEUED_MARKER_WAIT_NS
        } else {
            MAX_TIMESTAMP_AGE_NS
        };
        let waiting = if now_ns - marker.observed_ns <= max_wait {
            (Presented::Pending, false)
        } else {
            (Presented::Unavailable, true)
        };
        let Some(later) = later else {
            return waiting;
        };
        if marker.xruns != later.xruns {
            return (Presented::Unavailable, false);
        }
        if marker.frame > later.frame {
            return waiting;
        }
        let Some(anchor) = self.earlier.filter(|anchor|
            marker.frame >= anchor.stamp.frame && anchor.stamp.is_fresh(now_ns))
        else {
            return if marker.frame == later.frame { waiting } else { (Presented::Unavailable, false) };
        };
        let earlier = anchor.stamp;
        let endpoint = marker.frame == earlier.frame || marker.frame == later.frame;
        if anchor.coverage == AnchorCoverage::Endpoints && marker.frame != later.frame {
            return (Presented::Unavailable, false);
        }
        let Some((span_ns, frames, clock_error)) = self.timestamp_interval(earlier, later) else {
            return (Presented::Unavailable, false);
        };
        let offset = marker.frame - earlier.frame;
        let time_ns = earlier.time_ns
            + (u128::from(offset) * u128::from(span_ns) / u128::from(frames)) as u64;
        let padding = DEVICE_UNCERTAINTY_NS + clock_error + NANOS_PER_SECOND.div_ceil(self.sample_rate);
        let (before_ns, after_ns) = if anchor.coverage == AnchorCoverage::Enclose && !endpoint {
            // The failed query cannot locate an interior crossing. The bracketing
            // hardware timestamps bound it; the nominal coordinate only identifies the frame.
            (time_ns - earlier.time_ns + padding, later.time_ns - time_ns + padding)
        } else {
            (padding, padding)
        };
        (Presented::At { time_ns, before_ns, after_ns }, false)
    }

    fn timestamp_interval(&self, earlier: Timestamp, later: Timestamp) -> Option<(u64, u64, u64)> {
        if earlier.xruns != later.xruns {
            return None;
        }
        let elapsed = later.time_ns.checked_sub(earlier.time_ns)?;
        let frames = later.frame.checked_sub(earlier.frame)?;
        if elapsed == 0 || frames == 0 {
            return None;
        }
        let expected = frames.checked_mul(NANOS_PER_SECOND)? / self.sample_rate;
        let clock_error = expected.abs_diff(elapsed);
        if clock_error > DEVICE_UNCERTAINTY_NS * 2 + elapsed / 500 {
            return None;
        }
        Some((elapsed, frames, clock_error))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    const MILLIS: u64 = 1_000_000;

    fn stamp(frame: u64, milliseconds: u64, xruns: i32) -> Timestamp {
        Timestamp {
            frame,
            time_ns: milliseconds * MILLIS,
            xruns,
        }
    }

    fn marker(frame: u64, observed_ms: u64, xruns: i32) -> OutputFrame {
        OutputFrame {
            frame,
            observed_ns: observed_ms * MILLIS,
            xruns,
        }
    }

    #[test]
    fn observed_expiry_reports_only_the_actual_unresolved_wait_branch() {
        let clock = PresentationClock::new(48_000);
        assert_eq!(
            clock.presented_observed(marker(480, 1, 0), 251 * MILLIS),
            (Presented::Pending, false)
        );
        assert_eq!(
            clock.presented_observed(marker(480, 1, 0), 251 * MILLIS + 1),
            (Presented::Unavailable, true)
        );
        assert_eq!(
            clock.presented_observed(marker(480, 0, 0), 251 * MILLIS),
            (Presented::Unavailable, false)
        );
        let mut clock = PresentationClock::new(48_000);
        clock.observe(Some(stamp(0, 590, 0)), 591 * MILLIS);
        clock.observe(Some(stamp(960, 610, 0)), 611 * MILLIS);
        let (result, expired) = clock.presented_observed(marker(480, 1, 0), 611 * MILLIS);
        assert!(matches!(result, Presented::At { .. }));
        assert!(!expired);
    }

    #[test]
    fn only_an_explicit_unsupported_stream_skips_later_platform_queries() {
        let calls = Cell::new(0);
        let poll = |access: &mut TimestampAccess, stamp| {
            let queried = || calls.set(calls.get() + 1);
            access.poll(
                || {
                    queried();
                    0
                },
                || {
                    queried();
                    stamp
                },
                || {
                    queried();
                    Some(9_600)
                },
                0,
            )
        };
        let mut route = TimestampAccess::new();
        let mut clock = PresentationClock::new(48_000);
        let observe = |clock: &mut PresentationClock, outcome, now_ms| {
            let time = match outcome {
                Some(TimestampPoll::Confirmed(stamp)) => Some(stamp),
                Some(TimestampPoll::Miss | TimestampPoll::MissWithUnknownXruns | TimestampPoll::MissWithUnconfirmedWrite) => {
                    clock.miss();
                    return;
                }
                Some(TimestampPoll::Unavailable) | None => None,
                Some(TimestampPoll::BufferInFlight) => {
                    panic!("mock has a stable submission cursor")
                }
            };
            clock.observe(time, now_ms * MILLIS);
        };
        let sample = |frame, milliseconds| DeviceTimestamp::Sample {
            frame,
            time_ns: milliseconds * MILLIS as i64,
        };
        observe(
            &mut clock,
            poll(&mut route, DeviceTimestamp::Unavailable),
            90,
        );
        assert!(route.supported());
        assert_eq!(calls.get(), 4);
        // No marker yet. Both ordinary idle and delayed samples still query the
        // backend, preserving the earlier anchor when a marker does arrive.
        observe(&mut clock, poll(&mut route, sample(4_800, 100)), 105);
        observe(&mut clock, poll(&mut route, sample(5_760, 120)), 146);
        assert_eq!(calls.get(), 12);
        assert!(
            matches!(clock.presented(marker(5_280, 130, 0), 146 * MILLIS), Presented::At { time_ns, .. } if time_ns == 110 * MILLIS)
        );
        observe(
            &mut clock,
            poll(&mut route, DeviceTimestamp::Unsupported),
            170,
        );
        assert!(!route.supported());
        assert_eq!(calls.get(), 14);
        for _ in 0..40 {
            assert_eq!(poll(&mut route, sample(6_720, 140)), None);
        }
        assert_eq!(calls.get(), 14);
        assert_eq!(
            clock.presented(marker(5_280, 130, 0), 171 * MILLIS),
            Presented::Pending
        );

        let mut reopened = TimestampAccess::new();
        let mut reopened_clock = PresentationClock::new(48_000);
        observe(
            &mut reopened_clock,
            poll(&mut reopened, sample(0, 210)),
            212,
        );
        observe(
            &mut reopened_clock,
            poll(&mut reopened, sample(960, 230)),
            233,
        );
        assert!(reopened.supported());
        assert_eq!(calls.get(), 22);
        assert!(
            matches!(reopened_clock.presented(marker(480, 230, 0), 233 * MILLIS), Presented::At { time_ns, .. } if time_ns == 220 * MILLIS)
        );
    }

    #[test]
    fn aaudio_callback_submission_and_platform_position_must_match() {
        assert_eq!(confirmed_frames(720, 720, 720), Some(720));
        assert_eq!(confirmed_frames(720, 640, 720), None);
        assert_eq!(confirmed_frames(720, 700, 960), None);
        assert_eq!(confirmed_frames(720, 960, 720), None);
        assert_eq!(confirmed_frames(720, -1, 720), None);
    }

    #[test]
    fn full_marker_slot_preserves_the_first_observation() {
        let slot = MarkerSlot::new();
        assert_eq!(slot.take(), None);
        slot.put(42);
        slot.put(53);
        assert_eq!(slot.take(), Some(42));
        assert_eq!(slot.take(), None);
        slot.put(65);
        assert_eq!(slot.take(), Some(65));
    }

    #[test]
    fn exact_stereo_frame_is_matched_between_device_timestamps() {
        let mut clock = PresentationClock::new(48_000);
        assert!(!clock.observe(Some(stamp(4_800, 101, 0)), 107 * MILLIS));
        let frame = marker(5_040, 104, 0);
        assert_eq!(clock.presented(frame, 107 * MILLIS), Presented::Pending);
        assert!(!clock.observe(Some(stamp(5_760, 121, 0)), 127 * MILLIS));
        assert_eq!(
            clock.presented(frame, 127 * MILLIS),
            Presented::At {
                time_ns: 106 * MILLIS,
                before_ns: 2 * MILLIS + 20_834,
                after_ns: 2 * MILLIS + 20_834,
            }
        );
    }

    #[test]
    fn slow_output_keeps_its_marker_until_fresh_device_timestamps_bracket_it() {
        let mut clock = PresentationClock::new(48_000);
        let queued = marker(16_320, 20, 0);
        for ms in (25..=325).step_by(25) {
            clock.observe(Some(stamp(ms * 48, ms, 0)), ms * MILLIS);
            assert_eq!(clock.presented(queued, ms * MILLIS), Presented::Pending);
        }
        clock.observe(Some(stamp(16_800, 350, 0)), 350 * MILLIS);
        assert_eq!(
            clock.presented(queued, 350 * MILLIS),
            Presented::At {
                time_ns: 340 * MILLIS,
                before_ns: 2 * MILLIS + 20_834,
                after_ns: 2 * MILLIS + 20_834
            }
        );
        // A fresh clock does not keep the same pending entry indefinitely.
        let far = marker(30_000, 20, 0);
        clock.observe(Some(stamp(24_960, 520, 0)), 520 * MILLIS);
        assert_eq!(clock.presented(far, 520 * MILLIS), Presented::Pending);
        assert_eq!(clock.presented(far, 521 * MILLIS), Presented::Unavailable);
    }

    #[test]
    fn overdue_marker_uses_the_original_time_from_a_fresh_hardware_bracket() {
        let mut clock = PresentationClock::new(48_000);
        let queued = marker(62_400, 1000, 0);
        // Hardware updates every 200 ms. The last poll within the wait limit
        // still sees an anchor two milliseconds before presentation.
        for now in (1000..=1500).step_by(25) {
            let hardware_ms = 898 + ((now - 925) / 200) * 200;
            assert!(!clock.observe(Some(stamp(hardware_ms * 48, hardware_ms, 0)), now * MILLIS));
            assert_eq!(clock.presented(queued, now * MILLIS), Presented::Pending);
        }
        assert!(!clock.observe(Some(stamp(71_904, 1498, 0)), 1525 * MILLIS));
        let expected = Presented::At {
            time_ns: 1300 * MILLIS,
            before_ns: 2 * MILLIS + 20_834,
            after_ns: 2 * MILLIS + 20_834,
        };
        assert_eq!(clock.presented(queued, 1525 * MILLIS), expected);
        // A worker may also collect a callback marker after actual presentation.
        assert_eq!(
            clock.presented(marker(62_400, 1350, 0), 1525 * MILLIS),
            expected
        );

        let mut clock = PresentationClock::new(48_000);
        let slower = marker(1510 * 48, 1000, 0);
        assert!(!clock.observe(Some(stamp(1480 * 48, 1480, 0)), 1500 * MILLIS));
        assert_eq!(clock.presented(slower, 1500 * MILLIS), Presented::Pending);
        assert!(!clock.observe(Some(stamp(1520 * 48, 1520, 0)), 1525 * MILLIS));
        assert_eq!(
            clock.presented(slower, 1525 * MILLIS),
            Presented::At {
                time_ns: 1510 * MILLIS,
                before_ns: 2 * MILLIS + 20_834,
                after_ns: 2 * MILLIS + 20_834,
            }
        );
    }

    #[test]
    fn a_late_poll_preserves_marker_deadlines_and_proof_requirements() {
        let mut clock = PresentationClock::new(48_000);
        let now = 1525 * MILLIS;
        let queued = marker(62_400, 1000, 0);
        assert!(!clock.observe(Some(stamp(62_304, 1298, 0)), 1500 * MILLIS));
        assert!(!clock.observe(Some(stamp(71_904, 1498, 0)), now));
        for observed_ns in [0, now + 1] {
            assert_eq!(
                clock.presented(
                    OutputFrame {
                        observed_ns,
                        ..queued
                    },
                    now
                ),
                Presented::Unavailable
            );
        }
        let ahead = marker(71_905, 1025, 0);
        assert_eq!(clock.presented(ahead, now), Presented::Pending);
        assert_eq!(clock.presented(ahead, now + 1), Presented::Unavailable);
        assert_eq!(
            clock.presented(OutputFrame { xruns: 1, ..queued }, now),
            Presented::Unavailable
        );
        // The older anchor became stale a nanosecond ago.
        assert_eq!(
            clock.presented(queued, 1548 * MILLIS + 1),
            Presented::Unavailable
        );
        clock.miss();
        assert_eq!(clock.presented(queued, now), Presented::Unavailable);
        assert!(clock.observe(None, now));
        let no_anchor = marker(62_400, 1275, 0);
        assert_eq!(clock.presented(no_anchor, now), Presented::Pending);
        assert_eq!(clock.presented(no_anchor, now + 1), Presented::Unavailable);
    }

    #[test]
    fn both_device_timestamps_must_be_fresh_when_matching_a_marker() {
        let mut clock = PresentationClock::new(48_000);
        assert!(!clock.observe(Some(stamp(4_800, 100, 0)), 101 * MILLIS));
        assert!(!clock.observe(Some(stamp(14_400, 300, 0)), 301 * MILLIS));
        let request = marker(7_200, 340, 0);
        assert_eq!(
            clock.presented(request, 349 * MILLIS),
            Presented::At {
                time_ns: 150 * MILLIS,
                before_ns: 2 * MILLIS + 20_834,
                after_ns: 2 * MILLIS + 20_834,
            }
        );
        assert_eq!(
            clock.presented(request, 500 * MILLIS),
            Presented::Unavailable
        );
    }

    #[test]
    fn a_temporary_miss_distinguishes_unknown_and_changed_xrun_counts() {
        let poll = |previous, before, after| {
            let next = Cell::new(before);
            TimestampAccess::new().poll(
                || next.replace(after),
                || DeviceTimestamp::Miss,
                || Some(9_600),
                previous,
            )
        };
        assert_eq!(poll(4, 4, 4), Some(TimestampPoll::Miss));
        for (previous, before, after) in [(4, 4, 5), (4, 5, 5), (4, 5, -1), (4, -1, 3), (-1, 5, 4)] {
            assert_eq!(
                poll(previous, before, after),
                Some(TimestampPoll::Unavailable)
            );
        }
        for (previous, before, after) in [(4, -1, -1), (4, 4, -1), (4, -1, 4), (-1, 4, 4)] {
            assert_eq!(
                poll(previous, before, after),
                Some(TimestampPoll::MissWithUnknownXruns)
            );
        }
    }

    #[test]
    fn an_unknown_counter_does_not_erase_the_last_credible_xrun() {
        let mut access = TimestampAccess::new();
        let mut clock = PresentationClock::new(48_000);
        clock.observe(Some(stamp(4800, 100, 4)), 101 * MILLIS);
        clock.observe(Some(stamp(5760, 120, 4)), 122 * MILLIS);
        let missing = access.poll(
            || -1,
            || DeviceTimestamp::Miss,
            || Some(9600),
            clock.previous_xruns(),
        );
        assert_eq!(missing, Some(TimestampPoll::MissWithUnknownXruns));
        clock.miss();
        assert_eq!(clock.previous_xruns(), 4);
        assert_eq!(
            clock.presented(marker(5280, 122, 4), 125 * MILLIS),
            Presented::Unavailable
        );
        assert!(!clock.observe(Some(stamp(6720, 140, 4)), 141 * MILLIS));
        assert_eq!(
            clock.presented(marker(6240, 132, 4), 141 * MILLIS),
            Presented::Unavailable
        );
        assert!(clock.observe(Some(stamp(7680, 160, 5)), 161 * MILLIS));
    }

    #[test]
    fn xrun_increment_is_retained_when_it_rejects_the_presentation_poll() {
        let queries = Cell::new(0);
        let queried = || queries.set(queries.get() + 1);
        let cache = DeviceXrunCache::default();
        let mut access = TimestampAccess::new();
        let mut counter = [2, 3].into_iter();
        assert_eq!(
            access.poll(
                || {
                    queried();
                    counter.next().unwrap()
                },
                || {
                    queried();
                    DeviceTimestamp::Sample {
                        frame: 4_800,
                        time_ns: 100_000_000,
                    }
                },
                || {
                    queried();
                    Some(9_600)
                },
                2,
            ),
            Some(TimestampPoll::Unavailable),
        );
        assert_eq!(queries.get(), 4);
        cache.record(1, access.output_xruns(), 100_000_000);
        assert_eq!(cache.snapshot(100_000_000), Some((1, 3)));
        assert_eq!(
            access.poll(
                || {
                    queried();
                    3
                },
                || {
                    queried();
                    DeviceTimestamp::Unsupported
                },
                || panic!("no cursor read after unsupported result"),
                3,
            ),
            None,
        );
        assert_eq!(queries.get(), 6);
        cache.record(1, access.output_xruns(), 110_000_000);
        assert_eq!(cache.snapshot(110_000_000), None);
    }

    #[test]
    fn cached_output_xruns_keep_route_totals_and_expire_without_a_poll() {
        let cache = DeviceXrunCache::default();
        assert_eq!(cache.snapshot(100 * MILLIS), None);
        cache.record(7, Some(0), 0); // First poll has no conservative lower age bound.
        assert_eq!(cache.snapshot(100 * MILLIS), None);
        cache.record(7, Some(0), 100 * MILLIS);
        assert_eq!(cache.snapshot(99 * MILLIS), None);
        assert_eq!(cache.snapshot(100 * MILLIS), Some((7, 0)));
        cache.record(7, Some(2), 125 * MILLIS);
        assert_eq!(cache.snapshot(126 * MILLIS), Some((7, 2)));
        assert_eq!(
            cache.snapshot(125 * MILLIS + MAX_TIMESTAMP_AGE_NS + 1),
            None
        );
        cache.record(7, None, 130 * MILLIS);
        cache.record(7, Some(1), 140 * MILLIS);
        assert_eq!(cache.snapshot(145 * MILLIS), None);
        cache.record(7, Some(3), 150 * MILLIS);
        assert_eq!(cache.snapshot(150 * MILLIS), Some((7, 3)));
        cache.sequence.fetch_add(1, Ordering::AcqRel);
        assert_eq!(cache.snapshot(150 * MILLIS), None);
        cache.sequence.fetch_add(1, Ordering::Release);
        cache.clear();
        assert_eq!(cache.snapshot(160 * MILLIS), None);
        cache.record(8, Some(0), 170 * MILLIS);
        assert_eq!(cache.snapshot(170 * MILLIS), Some((8, 0)));
    }

    #[test]
    fn a_snapshot_cannot_combine_a_new_route_with_the_old_count() {
        let cache = DeviceXrunCache::default();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                for route in 1..10_000 {
                    cache.record(route, Some(route as u32), 100 * MILLIS);
                }
            });
            for _ in 0..10_000 {
                if let Some((route, count)) = cache.snapshot(100 * MILLIS) {
                    assert_eq!(route, u64::from(count));
                }
            }
        });
        assert_eq!(cache.snapshot(100 * MILLIS), Some((9_999, 9_999)));
    }

    #[test]
    fn a_failed_route_is_hidden_before_the_worker_clears_it() {
        let cache = DeviceXrunCache::default();
        cache.record(7, Some(2), 100 * MILLIS);
        cache.fail_route(7);
        assert_eq!(cache.snapshot(101 * MILLIS), None);
        cache.record(8, Some(0), 125 * MILLIS);
        cache.fail_route(7); // A late failure from a closed route cannot hide its replacement.
        assert_eq!(cache.snapshot(125 * MILLIS), Some((8, 0)));
        cache.fail_route(8);
        assert_eq!(cache.snapshot(126 * MILLIS), None);
    }

    #[test]
    fn a_miss_cannot_renew_a_reading_or_bridge_two_separate_intervals() {
        let mut clock = PresentationClock::new(48_000);
        assert!(!clock.observe(Some(stamp(4_800, 100, 0)), 101 * MILLIS));
        assert!(!clock.observe(Some(stamp(5_760, 120, 0)), 122 * MILLIS));
        assert!(
            matches!(clock.presented(marker(5_280, 120, 0), 122 * MILLIS), Presented::At { time_ns, .. } if time_ns == 110 * MILLIS)
        );

        clock.miss();
        clock.miss();
        assert!(!clock.expire_interpolation(123 * MILLIS));
        assert_eq!(
            clock.presented(marker(5_280, 120, 0), 125 * MILLIS),
            Presented::Unavailable
        );
        assert!(!clock.observe(Some(stamp(5_760, 120, 0)), 130 * MILLIS));
        assert!(!clock.observe(Some(stamp(6_720, 140, 0)), 143 * MILLIS));
        assert_eq!(
            clock.presented(marker(6_240, 130, 0), 143 * MILLIS),
            Presented::Unavailable
        );
        assert!(!clock.observe(Some(stamp(7_680, 160, 0)), 163 * MILLIS));
        assert!(
            matches!(clock.presented(marker(7_200, 154, 0), 163 * MILLIS), Presented::At { time_ns, .. } if time_ns == 150 * MILLIS)
        );

        clock.miss();
        // No new timestamp can extend the estimate's core-owned validity window.
        assert!(!clock.expire_interpolation(2_000 * MILLIS));
        assert_eq!(
            clock.presented(marker(7_200, 154, 0), 2_000 * MILLIS),
            Presented::Unavailable
        );
    }

    #[test]
    fn temporary_poll_gaps_keep_the_reading_but_wait_for_new_presentation_proof() {
        for missing_polls in [6, 15] {
            let mut clock = PresentationClock::new(48_000);
            assert!(!clock.observe(Some(stamp(4_800, 100, 0)), 100 * MILLIS));
            let last = stamp(6_000, 125, 0);
            assert!(!clock.observe(Some(last), 125 * MILLIS));
            assert!(matches!(
                clock.presented(marker(5_280, 108, 0), 125 * MILLIS),
                Presented::At { time_ns, .. } if time_ns == 110 * MILLIS
            ));

            // Consecutive query misses cover 30% or 75% of twenty 25 ms polls.
            for poll in 1..=missing_polls {
                let now = (125 + poll * 25) * MILLIS;
                clock.expire_interpolation(now);
                clock.miss();
                assert!(!clock.observe(Some(last), now));
                assert!(!matches!(
                    clock.presented(marker(5_280, 108, 0), now),
                    Presented::At { .. }
                ));
            }

            let resumed_ms = 125 + (missing_polls + 1) * 25;
            let new_frame = resumed_ms * 48;
            let new_marker = marker(new_frame, resumed_ms, 0);
            assert!(!clock.observe(Some(stamp(new_frame, resumed_ms, 0)), resumed_ms * MILLIS));
            let direct = clock.presented(new_marker, resumed_ms * MILLIS);
            if last.is_fresh(resumed_ms * MILLIS) {
                assert_eq!(
                    direct,
                    Presented::At {
                        time_ns: resumed_ms * MILLIS,
                        before_ns: 2 * MILLIS + 20_834,
                        after_ns: 2 * MILLIS + 20_834,
                    }
                );
            } else {
                assert_eq!(direct, Presented::Pending);
            }
            let next_ms = resumed_ms + 25;
            assert!(!clock.observe(Some(stamp(new_frame + 1_200, next_ms, 0)), next_ms * MILLIS));
            assert!(matches!(
                clock.presented(new_marker, next_ms * MILLIS),
                Presented::At { time_ns, .. } if time_ns == resumed_ms * MILLIS
            ));
        }
    }

    #[test]
    fn late_bracket_retirement_keeps_discontinuity_detection() {
        for failure in [
            Some(stamp(19_200, 400, 1)), // A new xrun, even at the expected time.
            Some(stamp(4_800, 400, 0)),  // A frame rollback.
            Some(stamp(19_200, 120, 0)), // A timestamp rollback.
            Some(stamp(6_000, 400, 0)),  // The device clock stopped advancing.
            Some(stamp(9_600, 400, 0)),  // An implausible sample rate.
            Some(stamp(19_248, 401, 0)), // A timestamp in the future.
            None,
        ] {
            let mut clock = PresentationClock::new(48_000);
            assert!(!clock.observe(Some(stamp(4_800, 100, 0)), 100 * MILLIS));
            assert!(!clock.observe(Some(stamp(6_000, 125, 0)), 125 * MILLIS));
            assert!(!clock.expire_interpolation(375 * MILLIS));
            assert!(clock.expire_interpolation(376 * MILLIS));
            assert!(!clock.expire_interpolation(377 * MILLIS));
            assert!(clock.observe(failure, 400 * MILLIS));
        }
    }

    #[test]
    fn a_clock_discontinuity_or_hard_failure_after_a_miss_still_invalidates() {
        let mut clock = PresentationClock::new(48_000);
        assert!(!clock.observe(Some(stamp(4_800, 100, 0)), 101 * MILLIS));
        assert!(!clock.observe(Some(stamp(5_760, 120, 0)), 122 * MILLIS));
        clock.miss();
        assert!(clock.observe(Some(stamp(4_800, 140, 0)), 141 * MILLIS));
        assert_eq!(
            clock.presented(marker(4_800, 142, 0), 143 * MILLIS),
            Presented::Pending
        );
        clock.miss();
        assert!(clock.observe(None, 145 * MILLIS));
        assert!(!clock.observe(None, 146 * MILLIS));
    }

    #[test]
    fn late_timestamp_and_steady_duplicate_never_predict_future_output() {
        let mut clock = PresentationClock::new(48_000);
        let earlier = stamp(480, 10, 0);
        assert!(!clock.observe(Some(earlier), 15 * MILLIS));
        assert!(!clock.observe(Some(earlier), 21 * MILLIS));
        assert_eq!(
            clock.presented(marker(480, 7, 0), 21 * MILLIS),
            Presented::Pending
        );
        assert_eq!(
            clock.presented(marker(1_000, 7, 0), 21 * MILLIS),
            Presented::Pending
        );
        assert!(clock.observe(Some(stamp(1_920, 40, 0)), 25 * MILLIS));
        assert_eq!(
            clock.presented(marker(1_000, 7, 0), 300 * MILLIS),
            Presented::Unavailable
        );
    }

    #[test]
    fn xrun_and_frame_clock_discontinuity_clear_pending_coverage() {
        let mut clock = PresentationClock::new(48_000);
        assert!(!clock.observe(Some(stamp(480, 10, 0)), 15 * MILLIS));
        assert!(clock.observe(Some(stamp(1_440, 30, 1)), 35 * MILLIS));
        assert_eq!(
            clock.presented(marker(960, 15, 0), 35 * MILLIS),
            Presented::Unavailable
        );
        assert!(clock.observe(Some(stamp(1_200, 50, 1)), 55 * MILLIS));
        assert!(clock.observe(Some(stamp(1_201, 70, 1)), 75 * MILLIS));
        assert!(clock.observe(None, 76 * MILLIS));
        assert!(!clock.observe(None, 77 * MILLIS));
        assert_eq!(
            clock.presented(marker(1_201, 67, 1), 76 * MILLIS),
            Presented::Pending
        );
    }

    #[test]
    fn replacement_route_has_no_old_anchor_and_older_frames_are_rejected() {
        let mut first = PresentationClock::new(48_000);
        let mut replacement = PresentationClock::new(48_000);
        assert!(!first.observe(Some(stamp(960, 30, 0)), 31 * MILLIS));
        assert!(!first.observe(Some(stamp(1_920, 50, 0)), 51 * MILLIS));
        assert_eq!(
            first.presented(marker(480, 51, 0), 51 * MILLIS),
            Presented::Unavailable
        );
        assert_eq!(
            replacement.presented(marker(480, 17, 0), 31 * MILLIS),
            Presented::Pending
        );
        assert!(!replacement.observe(Some(stamp(0, 40, 0)), 41 * MILLIS));
        assert!(!replacement.observe(Some(stamp(960, 60, 0)), 61 * MILLIS));
        assert_eq!(
            replacement.presented(marker(480, 47, 0), 61 * MILLIS),
            Presented::At {
                time_ns: 50 * MILLIS,
                before_ns: 2 * MILLIS + 20_834,
                after_ns: 2 * MILLIS + 20_834,
            }
        );
        assert!(replacement.expire_interpolation(311 * MILLIS));
    }
    #[test]
    fn one_verified_miss_encloses_early_and_late_interior_frame_crossings() {
        let mut clock = PresentationClock::new(48_000);
        assert!(!clock.observe(Some(stamp(0, 1_000, 3)), 1_000 * MILLIS));
        clock.confirmed_counter_miss();
        assert!(!clock.observe(Some(stamp(2_400, 1_050, 3)), 1_050 * MILLIS));
        let pad = 2 * MILLIS + 20_834;
        let earliest = 1_000 * MILLIS - pad;
        let latest = 1_050 * MILLIS + pad;
        // Two ordered, non-affine crossings also satisfy the same hardware endpoints.
        for (frame, nominal_ms, crossing_ms) in [(48, 1_001, 1_020), (2_352, 1_049, 1_030)] {
            let Presented::At { time_ns, before_ns, after_ns } =
                clock.presented(marker(frame, 1_025, 3), 1_050 * MILLIS)
            else { panic!("missed a hardware-enclosed frame"); };
            assert_eq!(time_ns, nominal_ms * MILLIS);
            assert_eq!((time_ns - before_ns, time_ns + after_ns), (earliest, latest));
            assert!(time_ns.abs_diff(crossing_ms * MILLIS) > pad);
            assert!((earliest..=latest).contains(&(crossing_ms * MILLIS)));
        }
        for (frame, nominal_ms) in [(0, 1_000), (2_400, 1_050)] {
            assert_eq!(
                clock.presented(marker(frame, 1_025, 3), 1_050 * MILLIS),
                Presented::At { time_ns: nominal_ms * MILLIS, before_ns: pad, after_ns: pad }
            );
        }
    }

    #[test]
    fn mixed_or_uncertified_timestamp_gaps_cannot_enclose_an_interior() {
        let mut access = TimestampAccess::new();
        assert_eq!(access.poll(|| 3, || DeviceTimestamp::Miss, || None, 3),
            Some(TimestampPoll::MissWithUnconfirmedWrite));
        assert_eq!(access.poll(|| -1, || DeviceTimestamp::Miss, || Some(2_400), 3),
            Some(TimestampPoll::MissWithUnknownXruns));
        for mode in 0..5 {
            let mut clock = PresentationClock::new(48_000);
            assert!(!clock.observe(Some(stamp(0, 1_000, 3)), 1_000 * MILLIS));
            match mode {
                0 => { clock.confirmed_counter_miss(); clock.miss(); clock.confirmed_counter_miss(); }
                1 => { clock.confirmed_counter_miss(); clock.confirmed_counter_miss(); }
                2 => { clock.expire_interpolation(1_010 * MILLIS); clock.confirmed_counter_miss(); }
                3 => { clock.confirmed_counter_miss(); clock.expire_interpolation(1_025 * MILLIS); }
                _ => { clock.miss(); clock.confirmed_counter_miss(); }
            }
            assert!(!clock.observe(Some(stamp(0, 1_000, 3)), 1_027 * MILLIS));
            assert!(!clock.observe(Some(stamp(2_400, 1_050, 3)), 1_050 * MILLIS));
            assert_eq!(clock.presented(marker(960, 1_025, 3), 1_050 * MILLIS), Presented::Unavailable);
        }
    }

}
