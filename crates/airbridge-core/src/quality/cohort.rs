use std::collections::VecDeque;
use std::time::{Duration, Instant};

const MAX_SOURCES: usize = 512;
const MAX_COHORTS: usize = 4;
const MAX_AGE: Duration = Duration::from_millis(750);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    Pending,
    Received,
    Error,
}

struct Source {
    sequence: u64,
    slots: u8,
    cohort: u64,
    outcome: Outcome,
}

struct Cohort {
    id: u64,
    opened: Instant,
    invalid: bool,
}

/// Reports each group of primary packets with its own eventual outcomes.
/// A report boundary freezes membership, not unresolved packet outcomes.
#[derive(Default)]
pub(crate) struct SourceQuality {
    sources: Vec<Source>,
    cohorts: VecDeque<Cohort>,
    open: Option<u64>,
    next_id: u64,
    highest_end: Option<u64>,
    next_slots: u8,
    published_observation: Option<Instant>,
}

impl SourceQuality {
    fn expire(&mut self, now: Instant) {
        self.cohorts
            .retain(|c| now.saturating_duration_since(c.opened) < MAX_AGE);
        self.sources
            .retain(|s| self.cohorts.iter().any(|c| c.id == s.cohort));
        if self
            .open
            .is_some_and(|id| !self.cohorts.iter().any(|c| c.id == id))
        {
            self.open = None;
        }
    }

    fn open_cohort(&mut self, now: Instant) -> u64 {
        if let Some(id) = self.open {
            return id;
        }
        if self.cohorts.len() == MAX_COHORTS {
            // Do not evict a pending denominator and later publish its loss
            // alone. The overflowing group becomes unavailable as a whole.
            let last = self.cohorts.back_mut().unwrap();
            last.invalid = true;
            self.open = Some(last.id);
            return last.id;
        }
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        self.cohorts.push_back(Cohort {
            id,
            opened: now,
            invalid: false,
        });
        self.open = Some(id);
        id
    }

    fn invalidate(&mut self, id: u64) {
        if let Some(cohort) = self.cohorts.iter_mut().find(|c| c.id == id) {
            cohort.invalid = true;
        }
    }

    fn advance(&mut self, end: u64, next_slots: u8) {
        if self.highest_end.is_none_or(|highest| end >= highest) {
            self.highest_end = Some(end);
            self.next_slots = next_slots;
        }
    }

    pub(crate) fn observe(
        &mut self,
        sequence: u64,
        slots: u8,
        next_slots: u8,
        outcome: Outcome,
        now: Instant,
    ) {
        self.expire(now);
        let Some(end) = sequence.checked_add(u64::from(slots)) else {
            let id = self.open_cohort(now);
            self.invalidate(id);
            return;
        };
        if !matches!(slots, 1 | 2) || !matches!(next_slots, 1 | 2) {
            let id = self.open_cohort(now);
            self.invalidate(id);
            self.advance(end, next_slots);
            return;
        }

        if let Some(index) = self.sources.iter().position(|s| s.sequence == sequence) {
            if self.sources[index].slots != slots {
                self.invalidate(self.sources[index].cohort);
            } else {
                Self::settle(&mut self.sources[index], outcome);
            }
            // A duplicate can settle an existing source, but its header does
            // not supersede the first observed forward duration announcement.
            return;
        }
        let mut overlap = false;
        for source in &self.sources {
            if sequence < source.sequence + u64::from(source.slots) && source.sequence < end {
                if let Some(cohort) = self.cohorts.iter_mut().find(|c| c.id == source.cohort) {
                    cohort.invalid = true;
                }
                overlap = true;
            }
        }
        if overlap {
            self.advance(end, next_slots);
            return;
        }
        if self.highest_end.is_some_and(|highest| sequence < highest) {
            // This key was already published, expired, or invalidated. A late
            // duplicate cannot become a new clean or erroneous denominator.
            return;
        }

        let cohort = self.open_cohort(now);
        let first = self.highest_end.unwrap_or(sequence);
        let gap_slots = sequence - first;
        let width = u64::from(self.next_slots.max(1));
        let gaps = gap_slots / width;
        let fits = gap_slots % width == 0
            && gaps < MAX_SOURCES as u64
            && self.sources.len() + (gaps as usize) < MAX_SOURCES;
        if !fits {
            self.invalidate(cohort);
            self.advance(end, next_slots);
            return;
        }
        for index in 0..gaps {
            self.sources.push(Source {
                sequence: first + index * width,
                slots: width as u8,
                cohort,
                outcome: Outcome::Pending,
            });
        }
        self.sources.push(Source {
            sequence,
            slots,
            cohort,
            outcome,
        });
        self.advance(end, next_slots);
    }

    /// The startup queue proved this whole original preceded its first anchor.
    /// Count its receipt without inferring transmissions in a preceding gap or
    /// changing the forward duration announcement. The queue excludes replays.
    pub(crate) fn observe_startup_original(&mut self, sequence: u64, slots: u8, now: Instant) {
        debug_assert!(matches!(slots, 1 | 2));
        debug_assert!(self.highest_end.is_some_and(|end| sequence + u64::from(slots) <= end));
        self.expire(now);
        if self.sources.iter().any(|source| source.sequence == sequence) {
            return;
        }
        let cohort = self.open_cohort(now);
        if self.sources.len() >= MAX_SOURCES {
            self.invalidate(cohort);
            return;
        }
        self.sources.push(Source {
            sequence,
            slots,
            cohort,
            outcome: Outcome::Received,
        });
    }

    /// These capture slots were deliberately omitted. Keep any pending real
    /// datagrams before the interval and exclude silence from the denominator.
    pub(crate) fn omit_silence(&mut self, first: u64, end: u64, now: Instant) {
        if self.highest_end.is_none_or(|highest| highest < first) {
            self.observe(first, 1, 1, Outcome::Pending, now);
        }
        self.sources.retain(|s| {
            s.outcome != Outcome::Pending || s.sequence < first || s.sequence >= end
        });
        self.advance(end, 1);
    }

    fn settle(source: &mut Source, outcome: Outcome) {
        if source.outcome != Outcome::Error && outcome != Outcome::Pending {
            source.outcome = outcome;
        }
    }

    pub(crate) fn resolve(&mut self, sequence: u64, outcome: Outcome) {
        if let Some(source) = self.sources.iter_mut().find(|s| s.sequence == sequence) {
            Self::settle(source, outcome);
        }
    }

    /// Resolves only already-proven sources. The caller must observe the
    /// confirming later packet before retiring its intervening gap.
    pub(crate) fn missing_range(&mut self, first: u64, end: u64, packet_slots: u8) {
        if first >= end {
            return;
        }
        for source in &mut self.sources {
            let source_end = source.sequence + u64::from(source.slots);
            if source.sequence >= end || source_end <= first {
                continue;
            }
            let valid = matches!(packet_slots, 1 | 2)
                && source.sequence >= first
                && source_end <= end
                && source.slots == packet_slots
                && (source.sequence - first) % u64::from(packet_slots) == 0;
            if !valid {
                if let Some(cohort) = self.cohorts.iter_mut().find(|c| c.id == source.cohort) {
                    cohort.invalid = true;
                }
            } else if source.outcome == Outcome::Pending {
                source.outcome = Outcome::Error;
            }
        }
    }

    pub(crate) fn sample(&mut self, now: Instant) -> Option<u16> {
        self.open = None;
        self.expire(now);
        self.cohorts.retain(|c| !c.invalid);
        self.sources
            .retain(|s| self.cohorts.iter().any(|c| c.id == s.cohort));
        let index = self.cohorts.iter().position(|cohort| {
            self.sources.iter().any(|s| s.cohort == cohort.id)
                && self
                    .sources
                    .iter()
                    .filter(|s| s.cohort == cohort.id)
                    .all(|s| s.outcome != Outcome::Pending)
        })?;
        let cohort = self.cohorts.remove(index).unwrap();
        self.published_observation = Some(cohort.opened);
        // Publishing a newer group retires older unresolved observations.
        // A later resolution must not replace a newer rate with stale history.
        self.cohorts.drain(..index);
        let mut total = 0u32;
        let mut errors = 0u32;
        self.sources.retain(|source| {
            if source.cohort != cohort.id {
                return self.cohorts.iter().any(|c| c.id == source.cohort);
            }
            total += 1;
            errors += u32::from(source.outcome == Outcome::Error);
            false
        });
        Some(((errors * 1_000 + total / 2) / total) as u16)
    }

    pub(crate) fn pending(&self) -> bool {
        self.sources.iter().any(|s| s.outcome == Outcome::Pending)
    }

    pub(crate) fn published_observation(&self) -> Option<Instant> {
        self.published_observation
    }
}
