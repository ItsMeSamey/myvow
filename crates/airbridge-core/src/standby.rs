//! Late-original overlays for immutable, physically queued concealment audio.
//!
//! A single receive worker arms and supplies these blocks. Only one source can
//! be undecided. Original winners remain available until the SPSC consumer's
//! released read cursor has passed them. The consumer first acquires the ring's
//! visible write limit, then uses a scope for that range; it releases its read
//! cursor after all accesses, including resampler support and history capture.
use std::cell::Cell;
use std::sync::atomic::{AtomicI16, AtomicU64, AtomicUsize, Ordering};

use crate::codec::FRAME_SAMPLES;

pub(crate) const BANKS: usize = 4;
const STATE_BITS: u64 = 7;
const PENDING: u64 = 1;
const FALLBACK: u64 = 2;
const ORIGINAL: u64 = 3;
const DRAINED_ORIGINAL: u64 = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Ticket {
    pub(crate) bank: usize,
    pub(crate) generation: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Winner {
    Fallback,
    Original,
}

struct Bank {
    state: AtomicU64,
    start: AtomicUsize,
    length: AtomicUsize,
    samples: [AtomicI16; 2 * FRAME_SAMPLES],
}

impl Bank {
    fn new() -> Self {
        Self {
            state: AtomicU64::new(0),
            start: AtomicUsize::new(0),
            length: AtomicUsize::new(FRAME_SAMPLES),
            samples: [const { AtomicI16::new(0) }; 2 * FRAME_SAMPLES],
        }
    }

    fn seal(&self, generation: u64) -> Option<Winner> {
        match self.state.compare_exchange(
            generation | PENDING,
            generation | FALLBACK,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => Some(Winner::Fallback),
            Err(state) => decision(generation, state),
        }
    }
}

fn decision(generation: u64, state: u64) -> Option<Winner> {
    if state & !STATE_BITS != generation {
        return None;
    }
    match state & STATE_BITS {
        FALLBACK => Some(Winner::Fallback),
        ORIGINAL | DRAINED_ORIGINAL => Some(Winner::Original),
        _ => None,
    }
}

fn overlaps(start: usize, count: usize, slot: usize, length: usize) -> bool {
    count != 0 && (start.wrapping_sub(slot) < length || slot.wrapping_sub(start) < count)
}

fn passed(read: usize, slot: usize, length: usize) -> bool {
    // All live distances in the bounded SPSC ring are smaller than half a cycle.
    read.wrapping_sub(slot.wrapping_add(length)) <= usize::MAX / 2
}

struct ReadBank<'a> {
    bank: &'a Bank,
    start: usize,
    generation: u64,
    winner: Cell<Option<Winner>>,
    length: usize,
}

impl ReadBank<'_> {
    fn resolve(&self) -> Winner {
        if let Some(winner) = self.winner.get() {
            return winner;
        }
        // An already recycled pending ticket could only have become physical
        // fallback: original winners cannot be recycled before this read ends.
        let winner = self.bank.seal(self.generation).unwrap_or(Winner::Fallback);
        self.winner.set(Some(winner));
        winner
    }
}

pub(crate) struct ReadScope<'a> {
    banks: [Option<ReadBank<'a>>; BANKS],
}

pub(crate) type OriginalWindow<'a> = ReadScope<'a>;

impl ReadScope<'_> {
    pub(crate) fn sample(&self, cursor: usize) -> Option<i16> {
        for entry in self.banks.iter().flatten() {
            if let Some(sample) = entry.bank.samples[..entry.length].get(cursor.wrapping_sub(entry.start)) {
                return match entry.resolve() {
                    Winner::Original => Some(sample.load(Ordering::Relaxed)),
                    Winner::Fallback => None,
                };
            }
        }
        None
    }
}

pub(crate) struct Standby {
    banks: [Bank; BANKS],
}

impl Standby {
    pub(crate) fn new() -> Self {
        Self {
            banks: std::array::from_fn(|_| Bank::new()),
        }
    }

    fn available(&self, read: usize) -> Option<(usize, u64)> {
        let mut available = None;
        for (index, bank) in self.banks.iter().enumerate() {
            let state = bank.state.load(Ordering::Acquire);
            if state & STATE_BITS == PENDING {
                return None;
            }
            // Ring sampling can complete just before its associated timeline
            // bookkeeping. Use the worker's completed-callback watermark
            // for reuse even after this bank disappears from the audio path.
            if matches!(state & STATE_BITS, ORIGINAL | DRAINED_ORIGINAL)
                && !passed(read, bank.start.load(Ordering::Relaxed), bank.length.load(Ordering::Relaxed))
            {
                continue;
            }
            if available.is_none() {
                if let Some(generation) = (state & !STATE_BITS).checked_add(STATE_BITS + 1) {
                    available = Some((index, generation));
                }
            }
        }
        available
    }

    pub(crate) fn can_arm(&self, read_cursor: usize) -> bool {
        self.available(read_cursor).is_some()
    }

    /// Called by the sole worker during a *complete* physical fallback write,
    /// before the ring's release-store makes that source visible. The caller
    /// binds this opaque ticket to its source ordinal, session and route epoch.
    pub(crate) fn arm(&self, start: usize, read_cursor: usize) -> Option<Ticket> {
        self.arm_slots(start, read_cursor, 1)
    }

    pub(crate) fn arm_slots(&self, start: usize, read_cursor: usize, slots: usize) -> Option<Ticket> {
        if !(1..=2).contains(&slots) {
            return None;
        }
        let (index, generation) = self.available(read_cursor)?;
        let bank = &self.banks[index];
        bank.start.store(start, Ordering::Relaxed);
        bank.length.store(slots * FRAME_SAMPLES, Ordering::Relaxed);
        bank.state.store(generation | PENDING, Ordering::Release);
        Some(Ticket { bank: index, generation })
    }

    /// Offer *fully decoded* original audio on the same worker that owns arm.
    /// Throughout the copy, the consumer can still claim the physical fallback.
    pub(crate) fn offer_original(&self, ticket: Ticket, pcm: &[i16]) -> bool {
        let bank = &self.banks[ticket.bank];
        let pending = ticket.generation | PENDING;
        if pcm.len() != bank.length.load(Ordering::Relaxed) || bank.state.load(Ordering::Acquire) != pending {
            return false;
        }
        for (destination, value) in bank.samples.iter().zip(pcm) {
            destination.store(*value, Ordering::Relaxed);
        }
        bank.state
            .compare_exchange(
                pending,
                ticket.generation | ORIGINAL,
                Ordering::Release,
                Ordering::Relaxed,
            )
            .is_ok()
    }

    /// Expiry and audible demand use the same immutable winner.
    pub(crate) fn seal_fallback(&self, ticket: Ticket) -> Option<Winner> {
        self.banks[ticket.bank].seal(ticket.generation)
    }

    pub(crate) fn winner(&self, ticket: Ticket) -> Option<Winner> {
        decision(ticket.generation, self.banks[ticket.bank].state.load(Ordering::Acquire))
    }

    pub(crate) fn pending(&self, ticket: Ticket) -> bool {
        self.banks[ticket.bank].state.load(Ordering::Acquire) == (ticket.generation | PENDING)
    }

    /// Called from ordinary ring publication with its acquired consumer cursor.
    /// Even if no new provisional source is ever armed, a drained original
    /// must disappear before these wrapping cursor values recur in new audio.
    pub(crate) fn retire_before(&self, read: usize) {
        for bank in &self.banks {
            let state = bank.state.load(Ordering::Acquire);
            let kind = state & STATE_BITS;
            if !matches!(kind, PENDING | ORIGINAL)
                || !passed(read, bank.start.load(Ordering::Relaxed), bank.length.load(Ordering::Relaxed))
            {
                continue;
            }
            let generation = state & !STATE_BITS;
            if kind == PENDING && bank.seal(generation) != Some(Winner::Original) {
                // A discard may have crossed the block without reading it.
                continue;
            }
            let _ = bank.state.compare_exchange(
                generation | ORIGINAL,
                generation | DRAINED_ORIGINAL,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
        }
    }

    /// The route owner serializes reset with publication. Keep previously
    /// selected originals valid for any read already in progress.
    pub(crate) fn reset(&self) {
        for bank in &self.banks {
            let state = bank.state.load(Ordering::Acquire);
            if state & STATE_BITS == PENDING {
                bank.seal(state & !STATE_BITS);
            }
        }
    }

    /// Advisory only. A potential recovery splice can skip this range instead
    /// of deciding the source before the renderer has chosen its actual read.
    pub(crate) fn intersects(&self, start: usize, count: usize) -> bool {
        self.banks.iter().any(|bank| {
            matches!(bank.state.load(Ordering::Acquire) & STATE_BITS, PENDING | ORIGINAL)
                && overlaps(start, count, bank.start.load(Ordering::Relaxed), bank.length.load(Ordering::Relaxed))
        })
    }

    /// Snapshot after acquiring the ring's visible write cursor. Merely
    /// creating this scope does not decide the original. The first actual
    /// sample access in a candidate bank resolves the entire stereo block.
    pub(crate) fn read_scope(&self, start: usize, count: usize) -> Option<ReadScope<'_>> {
        let mut any = false;
        let banks = std::array::from_fn(|index| {
            let bank = &self.banks[index];
            let state = bank.state.load(Ordering::Acquire);
            if !matches!(state & STATE_BITS, PENDING | ORIGINAL) {
                return None;
            }
            let origin = bank.start.load(Ordering::Relaxed);
            let length = bank.length.load(Ordering::Relaxed);
            if !overlaps(start, count, origin, length) {
                return None;
            }
            any = true;
            Some(ReadBank {
                bank,
                start: origin,
                length,
                generation: state & !STATE_BITS,
                winner: Cell::new(decision(state & !STATE_BITS, state)),
            })
        });
        any.then_some(ReadScope { banks })
    }

    /// Resolve every intersection when the renderer knows the exact samples
    /// it will inspect, including any interpolator lookahead.
    pub(crate) fn read_window(&self, start: usize, count: usize) -> Option<OriginalWindow<'_>> {
        let scope = self.read_scope(start, count)?;
        let mut original = false;
        for entry in scope.banks.iter().flatten() {
            original |= entry.resolve() == Winner::Original;
        }
        original.then_some(scope)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn program() -> [i16; FRAME_SAMPLES] {
        std::array::from_fn(|i| if i % 2 == 0 { 4000 + i as i16 } else { -8000 + i as i16 })
    }

    #[test]
    fn probing_the_future_does_not_choose_concealment() {
        let slot = Standby::new();
        let start = 508;
        let ticket = slot.arm(start, 0).unwrap();
        assert!(!slot.can_arm(0));
        assert!(!slot.intersects(0, start));
        assert!(slot.intersects(12, start));
        let scope = slot.read_scope(0, start + FRAME_SAMPLES).unwrap();
        assert_eq!(scope.sample(start - 1), None);
        assert!(slot.pending(ticket));
        let original = program();
        assert!(!slot.offer_original(ticket, &original[..FRAME_SAMPLES - 2]));
        assert!(slot.offer_original(ticket, &original));
        for (i, expected) in original.into_iter().enumerate() {
            assert_eq!(scope.sample(start + i), Some(expected));
        }
        assert_eq!(scope.sample(start + FRAME_SAMPLES), None);
        assert_eq!(slot.seal_fallback(ticket), Some(Winner::Original));
    }

    #[test]
    fn first_source_access_fixes_both_channels_and_the_rest_of_the_block() {
        let slot = Standby::new();
        let start = 960;
        let ticket = slot.arm(start, 0).unwrap();
        let first = slot.read_scope(0, start + 2).unwrap();
        assert_eq!(first.sample(start), None);
        assert_eq!(slot.winner(ticket), Some(Winner::Fallback));
        assert!(!slot.offer_original(ticket, &program()));
        assert_eq!(first.sample(start + 1), None);
        assert!(slot.read_window(start + 2, FRAME_SAMPLES - 2).is_none());
    }

    #[test]
    fn adjacent_originals_remain_pinned_until_the_ring_consumer_releases_them() {
        let slot = Standby::new();
        let start = usize::MAX - 599;
        let mut tickets = Vec::new();
        for bank in 0..BANKS {
            let position = start.wrapping_add(bank * FRAME_SAMPLES);
            let ticket = slot.arm(position, start).unwrap();
            assert!(slot.offer_original(ticket, &[100 + bank as i16; FRAME_SAMPLES]));
            tickets.push(ticket);
        }
        let fifth = start.wrapping_add(BANKS * FRAME_SAMPLES);
        assert!(slot.arm(fifth, start.wrapping_add(FRAME_SAMPLES - 2)).is_none());
        {
            let all = slot.read_window(start, BANKS * FRAME_SAMPLES).unwrap();
            for i in 0..(BANKS * FRAME_SAMPLES) {
                assert_eq!(all.sample(start.wrapping_add(i)), Some(100 + (i / FRAME_SAMPLES) as i16));
            }
        }
        let reuse = slot.arm(fifth, start.wrapping_add(FRAME_SAMPLES)).unwrap();
        assert_eq!(slot.seal_fallback(tickets[0]), None);
        assert!(!slot.offer_original(tickets[0], &program()));
        assert!(slot.pending(reuse));
        for old in tickets.into_iter().skip(1) {
            assert_eq!(slot.winner(old), Some(Winner::Original));
        }
    }

    #[test]
    fn reset_during_lookahead_cannot_select_or_contaminate_a_new_source() {
        let slot = Standby::new();
        let ticket = slot.arm(8, 0).unwrap();
        let stale = slot.read_scope(0, 8 + FRAME_SAMPLES).unwrap();
        slot.reset();
        assert_eq!(slot.winner(ticket), Some(Winner::Fallback));
        let next = slot.arm(8 + FRAME_SAMPLES, 0).unwrap();
        assert_eq!(stale.sample(8), None);
        assert!(slot.pending(next));
        assert_eq!(slot.seal_fallback(ticket), None);
        let original = program();
        assert!(slot.offer_original(next, &original));
        // A route invalidation does not withdraw a winner under an in-flight read.
        let current = slot.read_scope(8 + FRAME_SAMPLES, 2).unwrap();
        slot.reset();
        assert_eq!(current.sample(8 + FRAME_SAMPLES), Some(original[0]));
        assert_eq!(current.sample(9 + FRAME_SAMPLES), Some(original[1]));
    }

    #[test]
    fn drained_original_keeps_its_choice_and_does_not_reappear_on_cursor_lap() {
        let slot = Standby::new();
        let start = usize::MAX - 455;
        let ticket = slot.arm(start, start).unwrap();
        assert!(slot.offer_original(ticket, &program()));
        slot.retire_before(start.wrapping_add(FRAME_SAMPLES - 2));
        assert!(slot.intersects(start, FRAME_SAMPLES));
        slot.retire_before(start.wrapping_add(FRAME_SAMPLES));
        assert_eq!(slot.winner(ticket), Some(Winner::Original));
        assert_eq!(slot.seal_fallback(ticket), Some(Winner::Original));
        // At these positions one full cursor cycle later the physical ring
        // can hold unrelated audio, with no intervening arm.
        assert!(!slot.intersects(start, FRAME_SAMPLES));
        assert!(slot.read_scope(start, FRAME_SAMPLES).is_none());
        let discarded = slot.arm(72, 72).unwrap();
        slot.retire_before(72 + FRAME_SAMPLES);
        assert_eq!(slot.winner(discarded), Some(Winner::Fallback));
        assert!(!slot.offer_original(discarded, &program()));
    }

    #[test]
    fn physical_retirement_keeps_the_ticket_until_callback_bookkeeping_finishes() {
        let slot = Standby::new();
        let mut tickets = Vec::new();
        for index in 0..BANKS {
            let origin = index * FRAME_SAMPLES;
            let ticket = slot.arm(origin, 0).unwrap();
            assert!(slot.offer_original(ticket, &[501; FRAME_SAMPLES]));
            slot.retire_before(origin + FRAME_SAMPLES);
            tickets.push(ticket);
        }
        assert!(slot.read_scope(0, BANKS * FRAME_SAMPLES).is_none());
        assert!(slot.arm(BANKS * FRAME_SAMPLES, 0).is_none());
        assert!(tickets.iter().all(|ticket| slot.winner(*ticket) == Some(Winner::Original)));
        let new = slot.arm(BANKS * FRAME_SAMPLES, FRAME_SAMPLES).unwrap();
        assert_eq!(new.bank, tickets[0].bank);
        assert_eq!(slot.winner(tickets[0]), None);
        assert!(slot.pending(new));
    }

    #[test]
    fn callback_and_ready_original_race_has_one_whole_stereo_winner() {
        use std::sync::Barrier;
        use std::thread;

        let slot = Standby::new();
        let pcm = program();
        for i in 0..32 {
            let position = i * FRAME_SAMPLES;
            let ticket = slot.arm(position, position).unwrap();
            let start = Barrier::new(2);
            let offered = thread::scope(|threads| {
                let reader = threads.spawn(|| {
                    let scope = slot.read_scope(position, FRAME_SAMPLES).unwrap();
                    start.wait();
                    let first = scope.sample(position);
                    for (offset, sample) in pcm.iter().enumerate() {
                        assert_eq!(scope.sample(position + offset), first.map(|_| *sample));
                    }
                    first.is_some()
                });
                start.wait();
                let won = slot.offer_original(ticket, &pcm);
                assert_eq!(reader.join().unwrap(), won);
                won
            });
            assert_eq!(
                slot.seal_fallback(ticket),
                Some(if offered { Winner::Original } else { Winner::Fallback })
            );
        }
    }
}
