//! Worker-only timing observations. Counters are scoped to one stream route and
//! connected core (link generation, output revision); they are not receipt TTLs.
//! Counts v1: confirmed/miss/in-flight/unavailable poll attempts; expired-age,
//! invalid-age and evicted markers; interpolation-expiry transitions; unavailable
//! device markers; core-no-immediate-result; qualified; confirmed-invalidated;
//! unsupported timestamp access; stream-ended; unavailable-invalidated.
//! Transition IDs are indices + 1. CoreUnresolved includes waiting for clock and
//! deferred handoff. DeviceUnavailable is opaque; identified unresolved expiry is counted separately.
//! Ages use this process provider monotonic_ns(), expressed in microseconds.
use std::sync::atomic::{fence, AtomicU64, Ordering};

#[derive(Clone, Copy)]
#[repr(usize)]
pub(super) enum Event {
    Confirmed,
    Miss,
    InFlight,
    Unavailable,
    MarkerExpired,
    MarkerInvalidAge,
    MarkerEvicted,
    InterpolationExpired,
    DeviceUnavailable,
    CoreUnresolved,
    Qualified,
    ConfirmedInvalidated,
    Unsupported,
    StreamEnded,
    UnavailableInvalidated,
}
const EVENTS: usize = 15;

#[derive(Clone, Copy, Default)]
pub(super) struct TimingDiagnostics {
    route: u64,
    unsupported: bool,
    ended: bool,
    scope: Option<(u64, u64)>,
    observed_ns: u64,
    counts: [u64; EVENTS],
    transition: u64,
    transition_ns: u64,
}
impl TimingDiagnostics {
    pub(super) fn scope(&mut self, route: u64, scope: Option<(u64, u64)>) {
        if self.route != route || self.scope != scope {
            let unsupported = self.route == route && self.unsupported;
            *self = Self {
                route,
                scope,
                unsupported,
                ..Self::default()
            };
        }
    }
    // Called only for markers removed by the existing early-return age gate.
    pub(super) fn pruned_marker(&mut self, observed_ns: u64, now_ns: u64, max_wait: u64) {
        let expired = observed_ns != 0
            && now_ns
                .checked_sub(observed_ns)
                .is_some_and(|age| age > max_wait);
        self.record(
            if expired {
                Event::MarkerExpired
            } else {
                Event::MarkerInvalidAge
            },
            now_ns,
        );
    }
    pub(super) fn record(&mut self, event: Event, now_ns: u64) {
        let index = event as usize;
        if index == Event::Unsupported as usize {
            self.unsupported = true;
        }
        if index == Event::StreamEnded as usize {
            self.ended = true;
        }
        self.counts[index] = self.counts[index].saturating_add(1);
        self.observed_ns = now_ns;
        // Poll attempts do not replace meaningful marker/invalidation transitions.
        if index >= Event::MarkerExpired as usize && self.transition != index as u64 + 1 {
            self.transition = index as u64 + 1;
            self.transition_ns = now_ns;
        }
    }
    fn append(self, scope: Option<(u64, u64)>, now_ns: u64, out: &mut String) {
        use std::fmt::Write;
        let _ = write!(
            out,
            " aaudio_timing_worker_route={} aaudio_timing_unsupported={} aaudio_timing_ended={}",
            self.route,
            u8::from(self.unsupported),
            u8::from(self.ended)
        );
        let Some((link, revision)) = scope.filter(|scope| Some(*scope) == self.scope) else {
            out.push_str(" aaudio_timing_state=unscoped");
            return;
        };
        let Some(age) = now_ns
            .checked_sub(self.observed_ns)
            .filter(|_| self.observed_ns != 0)
        else {
            out.push_str(" aaudio_timing_state=unobserved");
            return;
        };
        let transition_age = now_ns
            .checked_sub(self.transition_ns)
            .filter(|_| self.transition_ns != 0)
            .map(|ns| ns / 1000);
        let _ = write!(out, " aaudio_timing_state=observed aaudio_timing_route={} aaudio_timing_link={} aaudio_timing_revision={} aaudio_timing_age_us={} aaudio_timing_transition={} aaudio_timing_transition_age_us={}", self.route, link, revision, age / 1000, self.transition, transition_age.map_or(-1, |n| n.min(i64::MAX as u64) as i64));
        // Fixed order, schema v1. First four are poll attempts; remaining fields
        // count actual branch events (or individual markers), never inferred causes.
        out.push_str(" aaudio_timing_counts_v1=");
        for (i, count) in self.counts.into_iter().enumerate() {
            let _ = write!(out, "{}{count}", if i == 0 { "" } else { "," });
        }
    }
}

/// One supervisor worker owns all publications, including sequential stream
/// reopen and terminal paths. Callbacks never publish; diagnostics only read.
/// This is the DeviceXrunCache sequence/atomic-field protocol: no writer waits,
/// and readers make one bounded attempt then report unavailable on interference.
#[derive(Default)]
pub(super) struct TimingDiagnosticCache {
    sequence: AtomicU64,
    route: AtomicU64,
    flags: AtomicU64,
    link: AtomicU64,
    revision: AtomicU64,
    observed_ns: AtomicU64,
    counts: [AtomicU64; EVENTS],
    transition: AtomicU64,
    transition_ns: AtomicU64,
}
impl TimingDiagnosticCache {
    pub(super) fn publish(&self, value: TimingDiagnostics) {
        self.sequence.fetch_add(1, Ordering::Relaxed);
        // Seeing any new field must also reveal that this publication began.
        fence(Ordering::Release);
        self.route.store(value.route, Ordering::Relaxed);
        self.flags.store(
            u64::from(value.unsupported)
                | (u64::from(value.ended) << 1)
                | (u64::from(value.scope.is_some()) << 2),
            Ordering::Relaxed,
        );
        let (link, revision) = value.scope.unwrap_or_default();
        self.link.store(link, Ordering::Relaxed);
        self.revision.store(revision, Ordering::Relaxed);
        self.observed_ns.store(value.observed_ns, Ordering::Relaxed);
        for (slot, count) in self.counts.iter().zip(value.counts) {
            slot.store(count, Ordering::Relaxed);
        }
        self.transition.store(value.transition, Ordering::Relaxed);
        self.transition_ns
            .store(value.transition_ns, Ordering::Relaxed);
        self.sequence.fetch_add(1, Ordering::Release);
    }
    fn load(&self) -> TimingDiagnostics {
        let flags = self.flags.load(Ordering::Relaxed);
        TimingDiagnostics {
            route: self.route.load(Ordering::Relaxed),
            unsupported: flags & 1 != 0,
            ended: flags & 2 != 0,
            scope: (flags & 4 != 0).then(|| {
                (
                    self.link.load(Ordering::Relaxed),
                    self.revision.load(Ordering::Relaxed),
                )
            }),
            observed_ns: self.observed_ns.load(Ordering::Relaxed),
            counts: std::array::from_fn(|index| self.counts[index].load(Ordering::Relaxed)),
            transition: self.transition.load(Ordering::Relaxed),
            transition_ns: self.transition_ns.load(Ordering::Relaxed),
        }
    }
    fn finish_snapshot(
        &self,
        sequence: u64,
        value: TimingDiagnostics,
    ) -> Option<TimingDiagnostics> {
        fence(Ordering::Acquire);
        (sequence == self.sequence.load(Ordering::Relaxed)).then_some(value)
    }
    fn snapshot(&self) -> Option<TimingDiagnostics> {
        let sequence = self.sequence.load(Ordering::Acquire);
        if sequence == 0 || !sequence.is_multiple_of(2) {
            return None;
        }
        self.finish_snapshot(sequence, self.load())
    }
    pub(super) fn append(&self, scope: Option<(u64, u64)>, now_ns: u64, out: &mut String) {
        if let Some(snapshot) = self.snapshot() {
            snapshot.append(scope, now_ns, out);
        } else {
            out.push_str(" aaudio_timing_state=unobserved");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn overlapping_reader_cannot_block_or_hide_terminal_publication() {
        let cache = TimingDiagnosticCache::default();
        assert!(cache.snapshot().is_none());
        let mut before = TimingDiagnostics::default();
        before.scope(7, Some((2, 3)));
        before.record(Event::Qualified, 1000);
        cache.publish(before);
        let read_sequence = cache.sequence.load(Ordering::Acquire);
        let read_fields = cache.load();
        let mut ended = before;
        ended.record(Event::StreamEnded, 2000);
        cache.publish(ended);
        assert!(cache.finish_snapshot(read_sequence, read_fields).is_none());
        let terminal = cache.snapshot().unwrap();
        assert!(terminal.ended);
        assert_eq!(terminal.transition_ns, 2000);
        // A reader during publication refuses a partial row without spinning.
        cache.sequence.fetch_add(1, Ordering::Relaxed);
        assert!(cache.snapshot().is_none());
        cache.sequence.fetch_add(1, Ordering::Release);
        let mut replacement = TimingDiagnostics::default();
        replacement.scope(8, Some((4, 5)));
        replacement.record(Event::Miss, 3000);
        cache.publish(replacement);
        let current = cache.snapshot().unwrap();
        assert_eq!(current.route, 8);
        assert_eq!(current.scope, Some((4, 5)));
        assert!(!current.ended);
        assert_eq!(current.counts[Event::StreamEnded as usize], 0);
    }
    #[test]
    fn concurrent_snapshots_never_mix_route_scope_counters_or_flags() {
        use std::sync::Arc;
        let cache = Arc::new(TimingDiagnosticCache::default());
        let writer = Arc::clone(&cache);
        let thread = std::thread::spawn(move || {
            for serial in 1..=10_000u64 {
                writer.publish(TimingDiagnostics {
                    route: serial,
                    scope: Some((serial + 1, serial + 2)),
                    unsupported: serial % 2 == 0,
                    ended: serial % 3 == 0,
                    observed_ns: serial + 3,
                    counts: [serial; EVENTS],
                    transition: serial + 4,
                    transition_ns: serial + 5,
                });
            }
        });
        let check = |value: TimingDiagnostics| {
            let serial = value.route;
            assert_eq!(value.scope, Some((serial + 1, serial + 2)));
            assert_eq!(value.observed_ns, serial + 3);
            assert_eq!(value.counts, [serial; EVENTS]);
            assert_eq!(value.transition, serial + 4);
            assert_eq!(value.transition_ns, serial + 5);
            assert_eq!(value.unsupported, serial % 2 == 0);
            assert_eq!(value.ended, serial % 3 == 0);
        };
        for _ in 0..10_000 {
            if let Some(value) = cache.snapshot() {
                check(value);
            }
        }
        thread.join().unwrap();
        let last = cache.snapshot().unwrap();
        check(last);
        assert_eq!(last.route, 10_000);
    }

    #[test]
    fn poll_misses_do_not_invalidate_or_replace_transition() {
        let mut d = TimingDiagnostics::default();
        d.scope(7, Some((2, 3)));
        d.record(Event::Qualified, 1000);
        d.record(Event::Miss, 2000);
        d.record(Event::InFlight, 3000);
        assert_eq!(d.counts[Event::ConfirmedInvalidated as usize], 0);
        assert_eq!(d.transition_ns, 1000);
        assert_eq!(d.transition, Event::Qualified as u64 + 1);
        let cache = TimingDiagnosticCache::default();
        cache.publish(d);
        let mut first = String::new();
        cache.append(Some((2, 3)), 4000, &mut first);
        let mut again = String::new();
        cache.append(Some((2, 3)), 4000, &mut again);
        assert_eq!(first, again);
        assert!(first.contains("transition_age_us=3"));
    }
    #[test]
    fn cohort_change_resets_and_stale_snapshot_is_not_current() {
        let mut d = TimingDiagnostics::default();
        d.scope(7, Some((2, 3)));
        d.record(Event::CoreUnresolved, 1000);
        let mut row = String::new();
        d.append(Some((4, 3)), 2000, &mut row);
        assert!(row.ends_with(" aaudio_timing_state=unscoped"));
        d.scope(8, Some((2, 3)));
        assert_eq!(d.counts, [0; EVENTS]);
        assert_eq!(d.transition_ns, 0);
        d.record(Event::StreamEnded, 3000);
        let mut row = String::new();
        d.append(Some((2, 3)), 4000, &mut row);
        assert!(row.contains("aaudio_timing_route=8"));
    }
    #[test]
    fn unsupported_before_connection_remains_route_local() {
        let mut d = TimingDiagnostics::default();
        d.scope(7, None);
        d.record(Event::Unsupported, 1000);
        let mut row = String::new();
        d.append(Some((2, 3)), 2000, &mut row);
        assert!(row.contains("aaudio_timing_unsupported=1"));
        assert!(row.ends_with("aaudio_timing_state=unscoped"));
        d.scope(7, Some((2, 3)));
        assert!(d.unsupported);
        assert_eq!(d.counts, [0; EVENTS]);
        d.scope(8, Some((2, 3)));
        assert!(!d.unsupported);
    }
    #[test]
    fn pruned_age_distinguishes_expiry_from_invalid_coordinates() {
        let mut d = TimingDiagnostics::default();
        d.pruned_marker(100, 601, 500);
        d.pruned_marker(0, 601, 500);
        d.pruned_marker(602, 601, 500);
        assert_eq!(d.counts[Event::MarkerExpired as usize], 1);
        assert_eq!(d.counts[Event::MarkerInvalidAge as usize], 2);
        assert_eq!(d.counts[Event::UnavailableInvalidated as usize], 0);
    }
    #[test]
    fn row_budget_includes_final_jni_suffix() {
        let suffix = " output_buffer_frames=123";
        let baseline = "b".repeat(4096 - suffix.len());
        let row = finish_row(format!("{baseline} extra"), baseline.len(), suffix);
        assert_eq!(row.len(), 4096);
        assert_eq!(row, format!("{baseline}{suffix}"));
        let baseline = "b".repeat(4000);
        let row = finish_row(
            format!("{baseline}{}", "x".repeat(100)),
            baseline.len(),
            suffix,
        );
        assert!(row.contains("aaudio_timing_state=row_budget"));
        assert!(row.len() <= 4096);
        assert_eq!(
            finish_row("base timing".into(), 4, suffix),
            format!("base timing{suffix}")
        );
    }
    #[test]
    fn fixed_snapshot_is_bounded_even_at_counter_saturation() {
        let mut d = TimingDiagnostics::default();
        d.scope(u64::MAX, Some((u64::MAX, u64::MAX)));
        d.counts = [u64::MAX; EVENTS];
        d.record(Event::MarkerExpired, 1);
        let mut row = String::new();
        d.append(d.scope, u64::MAX, &mut row);
        assert!(row.len() < 1024);
        assert_eq!(d.counts[4], u64::MAX);
    }
}

// Preserve baseline acceptance at the Android native-event 4096-byte ceiling.
pub(super) fn finish_row(mut row: String, baseline_len: usize, suffix: &str) -> String {
    if row.len().saturating_add(suffix.len()) > 4096 {
        row.truncate(baseline_len);
        const OMITTED: &str = " aaudio_timing_state=row_budget";
        if row
            .len()
            .saturating_add(OMITTED.len())
            .saturating_add(suffix.len())
            <= 4096
        {
            row.push_str(OMITTED);
        }
    }
    row.push_str(suffix);
    row
}
