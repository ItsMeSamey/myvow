//! Local evidence age, independent of active-time byte accounting and pacing.
//! Linux/Android BOOTTIME includes suspend. This fallible reader intentionally
//! differs from preroll's infallible presentation helper: missing evidence fails
//! closed. Other platforms supply no age permission here.
//!
//! Ingress starts at the first userspace BOOTTIME sample after recv returns;
//! kernel residence, on-wire age, and a pause before that first read are unknown.
//! A BOOTTIME/active/BOOTTIME bracket rejects a suspend or scheduling stall within
//! the bracket. Its <=1 ms width bounds remaining clock-pair uncertainty; a
//! shorter suspend indistinguishable inside that bound is not claimed detectable.
use std::ops::{Add, Deref};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Stamp(u64);
impl Stamp {
    pub(crate) fn from_ns(ns: u64) -> Option<Self> { (ns != u64::MAX).then_some(Self(ns)) }
    pub(crate) fn ns(self) -> u64 { self.0 }
    pub(crate) fn elapsed(self, earlier: Self) -> Option<Duration> {
        self.0.checked_sub(earlier.0).map(Duration::from_nanos)
    }
}

pub(crate) fn age_now() -> Option<Stamp> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        let t = rustix::time::clock_gettime_dynamic(
            rustix::time::DynamicClockId::Known(rustix::time::ClockId::Boottime)).ok()?;
        if !(0..1_000_000_000).contains(&t.tv_nsec) { return None; }
        let ns = u64::try_from(t.tv_sec).ok()?.checked_mul(1_000_000_000)?
            .checked_add(u64::try_from(t.tv_nsec).ok()?)?;
        Stamp::from_ns(ns)
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    { None } // A wall clock is not interchangeable with suspend-inclusive monotonic age.
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Time {
    pub(crate) active: Instant,
    pub(crate) age: Option<Stamp>,
    // Unpaired BOOTTIME sample for liveness deadlines only.
    pub(crate) deadline_age: Option<Stamp>,
    pub(crate) uncertainty: Duration,
}
impl Time {
    // The denominator keeps the caller's active-time coordinate. This sample is
    // only an age check; it cannot qualify an RTT interval.
    pub(crate) fn live(active: Instant) -> Self {
        let sampled = Self::capture();
        let ordered = sampled.active.checked_duration_since(active);
        Self {
            active,
            age: ordered.and(sampled.age),
            deadline_age: ordered.and(sampled.deadline_age),
            uncertainty: Duration::MAX,
        }
    }
    pub(crate) fn capture() -> Self {
        let before = age_now();
        let active = Instant::now();
        let after = age_now();
        Self::bracket(active, before, after)
    }
    fn bracket(active: Instant, before: Option<Stamp>, after: Option<Stamp>) -> Self {
        let width = before.zip(after).and_then(|(before, after)| after.elapsed(before));
        // A wide clock pair withholds correlated evidence. The individual
        // later BOOTTIME read can still enforce an absolute deadline.
        let deadline_age = after.filter(|after| before.is_none_or(|before| *after >= before));
        let uncertainty = width.filter(|width| *width <= Duration::from_millis(1));
        Self {
            active,
            age: uncertainty.and(before),
            deadline_age,
            uncertainty: uncertainty.unwrap_or(Duration::MAX),
        }
    }
    pub(crate) fn deadline_since(self, stamp: Stamp) -> Option<Duration> {
        self.deadline_age?.elapsed(stamp)
    }
    pub(crate) fn age_since(self, stamp: Stamp) -> Option<Duration> { self.age?.elapsed(stamp) }
    pub(crate) fn fresh(self, stamp: Stamp, ttl: Duration) -> bool {
        self.age_since(stamp).is_some_and(|age| age < ttl)
    }
    #[cfg(test)]
    pub(crate) fn model(active: Instant) -> Self {
        use std::sync::OnceLock;
        static ORIGIN: OnceLock<Instant> = OnceLock::new();
        let origin = *ORIGIN.get_or_init(Instant::now);
        let anchor = 1u64 << 62;
        let ns = if active >= origin {
            anchor.checked_add(u64::try_from(active.duration_since(origin).as_nanos()).unwrap()).unwrap()
        } else {
            anchor.checked_sub(u64::try_from(origin.duration_since(active).as_nanos()).unwrap()).unwrap()
        };
        let age = Stamp::from_ns(ns);
        Self { active, age, deadline_age: age, uncertainty: Duration::ZERO }
    }
    #[cfg(test)]
    pub(crate) fn with_age(self, age: Stamp) -> Self {
        Self { age: Some(age), deadline_age: Some(age), ..self }
    }
}
impl Deref for Time { type Target = Instant; fn deref(&self) -> &Instant { &self.active } }
impl Add<Duration> for Time { type Output = Instant; fn add(self, rhs: Duration) -> Instant { self.active + rhs } }
impl PartialEq<Instant> for Time { fn eq(&self, other: &Instant) -> bool { self.active == *other } }
impl PartialOrd<Instant> for Time { fn partial_cmp(&self, other: &Instant) -> Option<std::cmp::Ordering> { self.active.partial_cmp(other) } }
#[cfg(test)]
impl From<Instant> for Time { fn from(value: Instant) -> Self { Self::model(value) } }
#[cfg(test)]
impl From<Instant> for Stamp { fn from(value: Instant) -> Self { Time::model(value).age.unwrap() } }

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn clock_bracket_withholds_unknown_backwards_and_suspended_samples() {
        let active = Instant::now();
        let stamp = |ns| Stamp::from_ns(ns);
        for (before, after) in [(None,stamp(1)),(stamp(1),None),(stamp(2),stamp(1)),
            (stamp(1),stamp(1_000_002))] {
            assert!(Time::bracket(active,before,after).age.is_none());
        }
        let wide = Time::bracket(active, stamp(1), stamp(2_000_001));
        assert_eq!(wide.age, None);
        assert_eq!(
            wide.deadline_since(stamp(1).unwrap()),
            Some(Duration::from_millis(2))
        );
        assert_eq!(Time::bracket(active, None, stamp(1)).deadline_age, stamp(1));
        assert_eq!(Time::bracket(active, stamp(1), None).deadline_age, None);
        assert_eq!(Time::bracket(active, stamp(2), stamp(1)).deadline_age, None);

        let time = Time::bracket(active,stamp(1),stamp(1_000_001));
        assert_eq!(time.age,stamp(1));
        assert_eq!(time.uncertainty,Duration::from_millis(1));
        assert!(!time.fresh(Stamp::from_ns(2).unwrap(),Duration::from_secs(1)));
        let report = crate::quality::pack_report(1000, Some(250));
        assert_eq!(peer_report(Stamp::from_ns(1_749_000_000),report),Some(250));
        assert_eq!(peer_report(Stamp::from_ns(1_750_000_000),report),None);
        assert_eq!(peer_report(Stamp::from_ns(999_000_000),report),None);
        assert_eq!(peer_report(None,report),None);
    }
}

// Only peer quality uses the suspend-inclusive domain; local source-quality
// timing and all presentation/capture timestamps retain their existing clock.
pub(crate) fn peer_report(now: Option<Stamp>, packed: u64) -> Option<u16> {
    let now_ms = now?.ns() / 1_000_000;
    (now_ms >= packed >> 16).then(|| crate::quality::read_report(now_ms, packed)).flatten()
}
