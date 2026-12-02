//! Exact tagged timings from one user-started receive diagnostic.
use super::{Control, ReceiveBurstAuthorization};
use crate::latency::{join_enqueue_timing, JoinedTimingRow, LatencyBounds, LocatedTag};
use std::collections::VecDeque;
use std::sync::atomic::Ordering;
use std::time::Instant;

const TAGS: usize = 16;
type TimingScope = (u64, u64, (u64, u64));

#[derive(Clone, Copy)]
struct Qualified {
    tag: LocatedTag,
    scope: TimingScope,
    presented_ns: u64,
    timing: JoinedTimingRow,
}
struct Entry {
    tag: LocatedTag,
    output_generation: u64,
    before_ns: u64,
    after_ns: u64,
    ambiguous: bool,
    joined: Option<Qualified>,
}

pub(super) struct TagWindow {
    entries: VecDeque<Entry>,
    retained: Option<[Qualified; 2]>,
    baseline: Option<Qualified>,
    cohort: Option<(u64, u64, u64)>,
    last_source: Option<u64>,
    evidence_epoch: Option<u64>,
    last_presentation: Option<u64>,
    observed: u32,
}

impl TagWindow {
    pub(super) fn new() -> Self {
        Self {
            entries: VecDeque::with_capacity(TAGS),
            retained: None,
            baseline: None,
            cohort: None,
            last_source: None,
            evidence_epoch: None,
            last_presentation: None,
            observed: 0,
        }
    }

    fn enqueue(&mut self, tag: LocatedTag, before_ns: u64, after_ns: u64, output_generation: u64) {
        if before_ns > after_ns {
            return;
        }
        let cohort = (tag.epoch, tag.route_epoch, output_generation);
        if self.cohort != Some(cohort) {
            if self
                .cohort
                .is_some_and(|old| cohort.0 < old.0 || cohort.1 < old.1 || cohort.2 < old.2)
            {
                return;
            }
            self.cohort = Some(cohort);
            self.entries.clear();
            self.retained = None;
            self.baseline = None;
            self.last_source = None;
            self.evidence_epoch = None;
            self.last_presentation = None;
        }
        self.observed = self.observed.saturating_add(1).min(i32::MAX as u32);
        if self
            .last_source
            .is_some_and(|last| tag.timing.time_ns <= last)
        {
            // Never turn an evicted or reordered source into a fresh observation.
            for entry in self
                .entries
                .iter_mut()
                .filter(|e| e.tag.timing.time_ns == tag.timing.time_ns)
            {
                entry.ambiguous = true;
                entry.joined = None;
            }
            if self
                .baseline
                .is_some_and(|v| v.tag.timing.time_ns == tag.timing.time_ns)
            {
                self.baseline = None;
            }
            if self.retained.is_some_and(|pair| {
                pair.iter()
                    .any(|v| v.tag.timing.time_ns == tag.timing.time_ns)
            }) {
                self.retained = None;
            }
            return;
        }
        self.last_source = Some(tag.timing.time_ns);
        if self.entries.len() == TAGS {
            self.entries.pop_front();
        }
        self.entries.push_back(Entry {
            tag,
            output_generation,
            before_ns,
            after_ns,
            ambiguous: false,
            joined: None,
        });
    }

    fn present(
        &mut self,
        tag: LocatedTag,
        presented_ns: u64,
        device_uncertainty_ns: u64,
        total: LatencyBounds,
        presentation_scope: (u64, u64),
    ) {
        if self.cohort != Some((tag.epoch, tag.route_epoch, presentation_scope.1)) {
            return;
        }
        if self.evidence_epoch != Some(presentation_scope.0) {
            if let Some(prior) = self.evidence_epoch {
                if presentation_scope.0 < prior {
                    return;
                }
                // No pending pre-break bracket can enter the new clock segment.
                self.entries.clear();
                self.retained = None;
                self.baseline = None;
                self.last_presentation = None;
            }
            self.evidence_epoch = Some(presentation_scope.0);
        }
        let scope = (tag.epoch, tag.route_epoch, presentation_scope);
        let conflict = |v: Qualified| {
            if v.tag.timing.time_ns == tag.timing.time_ns {
                v.tag.cursor != tag.cursor || v.presented_ns != presented_ns
            } else {
                v.presented_ns == presented_ns
            }
        };
        let retained_conflict = self
            .retained
            .is_some_and(|pair| pair.into_iter().any(conflict));
        if retained_conflict {
            self.retained = None;
        }
        let anchor_conflict = self.baseline.is_some_and(conflict);
        if anchor_conflict {
            self.baseline = None;
        }
        let mut ambiguous = retained_conflict || anchor_conflict;
        for entry in &mut self.entries {
            if entry.joined.is_some_and(conflict) {
                entry.ambiguous = true;
                entry.joined = None;
                ambiguous = true;
            }
        }
        let Some(entry) = self.entries.iter_mut().find(|entry| {
            entry.output_generation == presentation_scope.1
                && entry.tag.cursor == tag.cursor
                && entry.tag.timing.time_ns == tag.timing.time_ns
        }) else {
            return;
        };
        if ambiguous {
            entry.ambiguous = true;
            entry.joined = None;
        }
        if entry.ambiguous
            || entry.joined.is_some()
            || self
                .last_presentation
                .is_some_and(|last| presented_ns <= last)
        {
            return;
        }
        // Mapping to an output frame may have widened the original marker.
        let Some(error) = tag
            .timing
            .uncertainty_ns
            .checked_sub(entry.tag.timing.uncertainty_ns)
            .and_then(|delta| delta.checked_add(device_uncertainty_ns))
        else {
            return;
        };
        let Some(timing) =
            join_enqueue_timing(entry.before_ns, entry.after_ns, presented_ns, error, total)
        else {
            return;
        };
        let joined = Qualified {
            tag,
            scope,
            presented_ns,
            timing,
        };
        entry.joined = Some(joined);
        self.last_presentation = Some(presented_ns);
        // A strictly positive lower bound on change survives a delay before Save.
        // A wide measurement interval alone provides no evidence of a rise.
        let mut best = self.retained.map_or(0, |[early, late]| {
            late.timing.total.lower_ns - early.timing.total.upper_ns
        });
        for prior in self
            .baseline
            .into_iter()
            .chain(self.entries.iter().filter_map(|e| e.joined))
        {
            if prior.presented_ns >= joined.presented_ns
                || prior.tag.timing.time_ns >= joined.tag.timing.time_ns
            {
                continue;
            }
            let rise = joined
                .timing
                .total
                .lower_ns
                .saturating_sub(prior.timing.total.upper_ns);
            if rise > best {
                self.retained = Some([prior, joined]);
                best = rise;
            }
        }
        // Keep the earliest lowest upper bound beyond the rolling FIFO so a
        // gradual rise has the same opportunity to qualify as a sudden step.
        if self
            .baseline
            .is_none_or(|v| joined.timing.total.upper_ns < v.timing.total.upper_ns)
        {
            self.baseline = Some(joined);
        }
    }

    fn snapshot(
        &self,
        generation: u64,
        scope: (u64, u64, (u64, u64)),
        finish: bool,
    ) -> Option<ReceiveTimingWindow> {
        let mut rows = [None; TAGS];
        let mut count = 0usize;
        if let Some(pair) = self
            .retained
            .filter(|pair| pair[0].scope == scope && pair[1].scope == scope)
        {
            for item in pair {
                rows[count] = Some(item);
                count += 1;
            }
        }
        for joined in self.entries.iter().rev().filter_map(|entry| entry.joined) {
            if count == TAGS {
                break;
            }
            if joined.scope == scope
                && !rows[..count]
                    .iter()
                    .flatten()
                    .any(|row| row.presented_ns == joined.presented_ns)
            {
                rows[count] = Some(joined);
                count += 1;
            }
        }
        rows[..count].sort_unstable_by_key(|v| v.unwrap().presented_ns);
        let mut result = ReceiveTimingWindow {
            generation,
            observed_enqueues: self.observed,
            joined_count: count as u8,
            rows: Vec::new(),
        };
        if finish {
            if count < 2 {
                return None;
            }
            let first = rows[0]?.presented_ns;
            result.rows.reserve_exact(count);
            for joined in rows[..count].iter().flatten() {
                let offset = joined.presented_ns.checked_sub(first)?;
                if offset > 600_000_000_000 {
                    return None;
                }
                let t = joined.timing;
                result.rows.push([
                    offset,
                    t.total.lower_ns,
                    t.total.upper_ns,
                    t.before_enqueue.lower_ns,
                    t.before_enqueue.upper_ns,
                    t.after_enqueue.lower_ns,
                    t.after_enqueue.upper_ns,
                ]);
            }
        }
        Some(result)
    }
}

// The generation only authorizes local retirement. Export durations, offsets and counts.
pub struct ReceiveTimingWindow {
    pub generation: u64,
    pub joined_count: u8,
    pub observed_enqueues: u32,
    pub rows: Vec<[u64; 7]>,
}

impl Control {
    /// A token alone cannot record a row. Avoid locking inside PCM publication.
    pub(crate) fn tag_window_generation(&self) -> Option<u64> {
        let generation = self.tag_generation.load(Ordering::Acquire);
        (generation != 0
            && generation == self.generation()
            && self.tag_authorization_generation.load(Ordering::Acquire)
                == self.authorization_generation.load(Ordering::Acquire)
            && crate::latency::monotonic_ns() < self.tag_deadline_ns.load(Ordering::Acquire))
        .then_some(generation)
    }

    pub(crate) fn tag_enqueued(
        &self,
        generation: u64,
        tag: LocatedTag,
        before_ns: u64,
        after_ns: u64,
        output_generation: u64,
    ) {
        let Ok(mut mailbox) = self.mailbox.try_lock() else {
            return;
        };
        if self.tag_generation.load(Ordering::Acquire) != generation
            || !self.current_at(&mailbox, generation, Instant::now())
        {
            return;
        }
        if let Some(window) = mailbox.tag_window.as_mut() {
            window.enqueue(tag, before_ns, after_ns, output_generation);
        }
    }

    pub(crate) fn record_qualified_stage(
        &self,
        generation: u64,
        tag: LocatedTag,
        presented_ns: u64,
        device_uncertainty_ns: u64,
        total: LatencyBounds,
        presentation_scope: (u64, u64),
    ) {
        let Ok(mut mailbox) = self.mailbox.try_lock() else {
            return;
        };
        if self.tag_generation.load(Ordering::Acquire) != generation
            || !self.current_at(&mailbox, generation, Instant::now())
        {
            return;
        }
        if let Some(window) = mailbox.tag_window.as_mut() {
            window.present(
                tag,
                presented_ns,
                device_uncertainty_ns,
                total,
                presentation_scope,
            );
        }
    }

    pub(crate) fn timing_window(
        &self,
        authorization: ReceiveBurstAuthorization,
        scope: (u64, u64, (u64, u64)),
        finish: bool,
    ) -> Option<ReceiveTimingWindow> {
        let mailbox = self.mailbox.try_lock().ok()?;
        let generation = self.tag_window_generation()?;
        if mailbox.arm?.authorization != authorization
            || !self.current_at(&mailbox, generation, Instant::now())
            || (finish
                && mailbox
                    .ready
                    .as_ref()
                    .is_some_and(|ready| ready.generation == generation))
        {
            return None;
        }
        let result = mailbox
            .tag_window
            .as_ref()?
            .snapshot(generation, scope, finish)?;
        self.current_at(&mailbox, generation, Instant::now())
            .then_some(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::latency::CaptureTiming;
    fn tag(i: usize) -> LocatedTag {
        LocatedTag {
            cursor: 100 + i * 1920,
            commitment: Some(crate::latency::PresentationCommitment::for_test()),
            epoch: 5,
            route_epoch: 18,
            timing: CaptureTiming {
                time_ns: 17_000 + i as u64 * 1_000_000,
                uncertainty_ns: 7,
            },
        }
    }
    fn total() -> LatencyBounds {
        LatencyBounds {
            lower_ns: 70_000,
            upper_ns: 90_000,
        }
    }
    fn enqueue(w: &mut TagWindow, i: usize, output: u64) {
        let t = 7_000_000 + i as u64 * 1_000_000;
        w.enqueue(tag(i), t, t + 410, output);
    }
    fn present(w: &mut TagWindow, i: usize, scope: (u64, u64)) {
        w.present(
            tag(i),
            7_065_000 + i as u64 * 1_000_000,
            200,
            total(),
            scope,
        );
    }
    #[test]
    fn bounded_snapshot_has_only_distinct_joined_tags_and_relative_offsets() {
        let mut w = TagWindow::new();
        let scope = (5, 18, (3, 7));
        for i in 0..20 {
            enqueue(&mut w, i, 7);
            present(&mut w, i, (3, 7));
            present(&mut w, i, (3, 7));
        }
        let status = w.snapshot(39, scope, false).unwrap();
        assert_eq!(
            (
                status.joined_count,
                status.observed_enqueues,
                status.rows.len()
            ),
            (16, 20, 0)
        );
        let first = w.snapshot(39, scope, true).unwrap();
        assert_eq!(first.rows.len(), 16);
        assert_eq!(first.rows[0][0], 0);
        assert_eq!(first.rows[15][0], 15_000_000);
        assert_eq!(first.rows[0][5..7], [64_390, 65_200]);
        w.enqueue(
            LocatedTag {
                cursor: 48,
                ..tag(5)
            },
            9,
            10,
            7,
        );
        assert_eq!(w.snapshot(39, scope, true).unwrap().joined_count, 15);
    }
    #[test]
    fn output_clock_move_rejects_old_pending_and_already_presented_rows_on_same_route() {
        let mut w = TagWindow::new();
        enqueue(&mut w, 0, 7);
        enqueue(&mut w, 1, 7);
        present(&mut w, 0, (3, 7));
        present(&mut w, 1, (3, 8));
        assert_eq!(
            w.snapshot(1, (5, 18, (3, 8)), false).unwrap().joined_count,
            0
        );
        enqueue(&mut w, 2, 8);
        present(&mut w, 2, (3, 8));
        assert!(w.snapshot(1, (5, 18, (3, 8)), true).is_none());
        assert_eq!(
            w.snapshot(1, (5, 18, (4, 8)), false).unwrap().joined_count,
            0
        );
        enqueue(&mut w, 3, 8);
        present(&mut w, 3, (3, 8));
        assert_eq!(w.snapshot(1, (5, 18, (3, 8)), true).unwrap().rows.len(), 2);
    }
    #[test]
    fn ambiguous_frame_mismatched_cursor_and_reversed_arrival_cannot_make_a_window() {
        let mut w = TagWindow::new();
        let scope = (5, 18, (3, 7));
        present(&mut w, 0, (3, 7));
        enqueue(&mut w, 0, 7);
        w.present(
            LocatedTag {
                cursor: 99,
                ..tag(0)
            },
            7_065_000,
            200,
            total(),
            (3, 7),
        );
        assert_eq!(w.snapshot(1, scope, false).unwrap().joined_count, 0);
        present(&mut w, 0, (3, 7));
        w.present(tag(0), 7_065_001, 200, total(), (3, 7));
        assert_eq!(w.snapshot(1, scope, false).unwrap().joined_count, 0);
        for i in 1..=2 {
            w.enqueue(tag(i), 7_000_000, 7_000_001, 7);
            w.present(tag(i), 7_065_000, 200, total(), (3, 7));
        }
        assert_eq!(w.snapshot(1, scope, false).unwrap().joined_count, 0);
        assert!(w.snapshot(1, scope, true).is_none());
    }
    fn retained_rise() -> TagWindow {
        let mut w = TagWindow::new();
        for i in 0..26 {
            enqueue(&mut w, i, 7);
            let bounds = if i == 1 {
                LatencyBounds {
                    lower_ns: 169_000,
                    upper_ns: 191_000,
                }
            } else {
                total()
            };
            w.present(
                tag(i),
                7_065_000 + i as u64 * 1_000_000,
                200,
                bounds,
                (3, 7),
            );
        }
        w
    }

    #[test]
    fn delayed_save_preserves_supported_rise_and_latest_ordinary_presentations() {
        let scope = (5, 18, (3, 7));
        let mut w = retained_rise();
        let report = w.snapshot(1, scope, true).unwrap();
        assert_eq!((report.joined_count, report.observed_enqueues), (16, 26));
        assert_eq!(report.rows[0][0], 0);
        assert_eq!(report.rows[1][0], 1_000_000);
        assert!(report.rows[1][1] > report.rows[0][2]);
        assert_eq!(report.rows[2][0], 12_000_000);
        assert_eq!(report.rows[15][0], 25_000_000);
        enqueue(&mut w, 26, 7);
        w.present(
            tag(26),
            33_065_000,
            200,
            LatencyBounds {
                lower_ns: 230_000,
                upper_ns: 260_000,
            },
            (3, 7),
        );
        let [early, late] = w.retained.unwrap();
        assert_eq!(early.tag.cursor, tag(0).cursor);
        assert_eq!(late.tag.cursor, tag(26).cursor);
    }

    #[test]
    fn gradual_rise_keeps_first_baseline_when_recent_intervals_still_overlap() {
        let mut w = TagWindow::new();
        for i in 0..48 {
            enqueue(&mut w, i, 7);
            let bounds = LatencyBounds {
                lower_ns: 65_000 + i as u64 * 1000,
                upper_ns: 90_000 + i as u64 * 1000,
            };
            w.present(
                tag(i),
                7_065_000 + i as u64 * 1_000_000,
                200,
                bounds,
                (3, 7),
            );
            if i < 20 {
                assert!(w.retained.is_none());
            }
        }
        let [early, late] = w.retained.unwrap();
        assert_eq!(early.tag.cursor, tag(0).cursor);
        assert_eq!(late.tag.cursor, tag(47).cursor);
        let report = w.snapshot(1, (5, 18, (3, 7)), true).unwrap();
        assert_eq!(report.rows[0][0], 0);
        assert_eq!(report.rows[15][0], 47_000_000);
        assert!(report.rows[15][1] > report.rows[0][2]);
    }

    #[test]
    fn evicted_peak_duplicate_conflict_or_clock_break_revokes_both_witnesses() {
        let scope = (5, 18, (3, 7));
        for conflict in 0..4 {
            let mut w = retained_rise();
            match conflict {
                0 => w.enqueue(
                    LocatedTag {
                        cursor: 99,
                        ..tag(0)
                    },
                    100,
                    101,
                    7,
                ),
                1 => w.present(tag(1), 8_065_001, 200, total(), (3, 7)),
                2 => w.present(tag(99), 8_065_000, 200, total(), (3, 7)),
                _ => w.present(
                    LocatedTag {
                        cursor: 99,
                        ..tag(0)
                    },
                    7_065_400,
                    200,
                    total(),
                    (3, 7),
                ),
            }
            assert!(w.retained.is_none());
            w.enqueue(tag(1), 100, 101, 7);
            w.present(
                tag(1),
                8_065_000,
                200,
                LatencyBounds {
                    lower_ns: 169_000,
                    upper_ns: 191_000,
                },
                (3, 7),
            );
            assert!(w
                .snapshot(1, scope, true)
                .unwrap()
                .rows
                .iter()
                .all(|r| r[1] < 100_000));
        }
        let mut w = retained_rise();
        assert!(w.snapshot(1, (5, 18, (4, 7)), true).is_none());
        present(&mut w, 25, (4, 7));
        assert!(w.retained.is_none());
        assert!(w.snapshot(1, scope, true).is_none());
        assert!(w.snapshot(1, (5, 18, (4, 7)), true).is_none());
    }
}
