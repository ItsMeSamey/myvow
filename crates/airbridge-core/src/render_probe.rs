//! Optional scalar observations for one already-authorized receive burst.
use std::sync::atomic::{fence, AtomicU64, Ordering::*};
use std::sync::OnceLock;
mod watched;
use std::time::Instant;

const CAPACITY: usize = 256;
pub(crate) const MAX_ROWS: usize = 64;
pub(crate) const PRE_US: u64 = 20_000;
pub(crate) const POST_US: u64 = 60_000;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RenderScalars {
    pub claim: Option<SourceClaim>,
    pub read_before: u64,
    pub write_before: u64,
    pub floor: u64,
    pub read_after: u64,
    pub write_after: u64,
    pub recovery_frames: u64,
    pub delivered_frames: u64,
    pub trimmed_frames: u64,
    pub initial_prime: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SourceClaim {
    pub slot: u16,
    pub arrival: u8,
    pub decision: u8,
    pub output_frame: u16,
    pub tap: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PollScalars {
    pub observed_us: u64,
    pub read_before: u64,
    pub write: u64,
    pub read_after: u64,
    pub floor: u64,
    pub consuming: bool,
    pub recovery_frames: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PollObservation {
    pub at_us: u64,
    pub scalars: PollScalars,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RenderObservation {
    pub ordinal: u64,
    pub entered_us: u64,
    pub completed_us: u64,
    pub requested_frames: u64,
    pub scalars: RenderScalars,
}

#[derive(Debug, PartialEq, Eq)]
pub struct RenderEvidence {
    pub trigger_us: u64,
    pub retained_us: Option<(u64, u64)>,
    pub rows: Vec<RenderObservation>,
    pub polls: Vec<PollObservation>,
    pub overwritten: u64,
    pub missing: u64,
    pub truncated: u64,
    pub poll_missing: u64,
    pub poll_truncated: u64,
}

#[derive(Default)]
struct Slot {
    sequence: AtomicU64,
    generation: AtomicU64,
    data: [AtomicU64; 12],
    source: AtomicU64,
    claim: AtomicU64,
}

impl Slot {
    #[cfg(test)]
    fn store(&self, generation: u64, row: RenderObservation) {
        self.store_with_claim(generation, row, None)
    }

    fn store_with_claim(&self, generation: u64, row: RenderObservation, hit: Option<(u64, SourceClaim)>) {
        self.sequence.store(row.ordinal * 2 + 1, Relaxed);
        fence(Release);
        self.generation.store(generation, Relaxed);
        let s = row.scalars;
        let fields = [
            row.entered_us,
            row.completed_us,
            row.requested_frames,
            s.read_before,
            s.write_before,
            s.floor,
            s.read_after,
            s.write_after,
            s.recovery_frames,
            s.delivered_frames,
            s.trimmed_frames,
            u64::from(s.initial_prime),
        ];
        for (target, value) in self.data.iter().zip(fields) {
            target.store(value, Relaxed);
        }
        let encoded = hit.map_or(0, |(source, claim)| {
            self.source.store(source, Relaxed);
            u64::from(claim.tap) | u64::from(claim.arrival) << 8 |
                u64::from(claim.decision) << 16 | u64::from(claim.output_frame) << 24
        });
        self.claim.store(encoded, Relaxed);
        self.sequence.store(row.ordinal * 2, Release);
    }

    fn load(&self, generation: u64, ordinal: u64) -> Option<RenderObservation> {
        self.load_with_source(generation, ordinal, None)
    }

    fn load_with_source(&self, generation: u64, ordinal: u64, origin: Option<u64>) -> Option<RenderObservation> {
        let sequence = self.sequence.load(Acquire);
        if sequence != ordinal * 2 || self.generation.load(Relaxed) != generation {
            return None;
        }
        let [entered_us, completed_us, requested_frames, read_before, write_before, floor, read_after, write_after, recovery_frames, delivered_frames, trimmed_frames, initial_prime] =
            self.data.each_ref().map(|value| value.load(Relaxed));
        let claim = origin.and_then(|origin| {
            let bits = self.claim.load(Relaxed);
            let slot = self.source.load(Relaxed).checked_sub(origin)?;
            (bits != 0 && slot <= 512).then_some(SourceClaim {
                slot: slot as u16, arrival: (bits >> 8) as u8, decision: (bits >> 16) as u8,
                output_frame: (bits >> 24) as u16, tap: bits as u8,
            })
        });
        fence(Acquire);
        (self.sequence.load(Relaxed) == sequence).then_some(RenderObservation {
            ordinal,
            entered_us,
            completed_us,
            requested_frames,
            scalars: RenderScalars {
                claim,
                read_before,
                write_before,
                floor,
                read_after,
                write_after,
                recovery_frames,
                delivered_frames,
                trimmed_frames,
                initial_prime: initial_prime != 0,
            },
        })
    }
}

pub(crate) struct Probe {
    epoch: Instant,
    watch: watched::Watch,
    ring: OnceLock<Box<[Slot]>>,
    active: AtomicU64,
    route: AtomicU64,
    until_us: AtomicU64,
    first: AtomicU64,
    issued: AtomicU64,
    writing: AtomicU64,
    pending_shortfall: AtomicU64,
}

#[derive(Clone, Copy)]
pub(crate) struct Frozen {
    generation: u64,
    first: u64,
    last: u64,
    in_flight: u64,
}

pub(crate) struct Open<'a> {
    pub(crate) hit: Option<(u64, SourceClaim)>,
    probe: &'a Probe,
    generation: u64,
    ordinal: u64,
    entered_us: u64,
    requested_frames: u64,
}

impl Probe {
    pub fn new(epoch: Instant) -> Self {
        Self {
            epoch,
            watch: watched::Watch::default(),
            ring: OnceLock::new(),
            active: AtomicU64::new(0),
            route: AtomicU64::new(0),
            until_us: AtomicU64::new(0),
            first: AtomicU64::new(0),
            issued: AtomicU64::new(0),
            writing: AtomicU64::new(0),
            pending_shortfall: AtomicU64::new(0),
        }
    }

    fn elapsed_us(&self, now: Instant) -> Option<u64> {
        now.checked_duration_since(self.epoch)?
            .as_micros()
            .try_into()
            .ok()
    }

    pub fn arm(&self, generation: u64, route: u64, until: Instant) {
        let Some(until_us) = self.elapsed_us(until) else {
            return;
        };
        self.ring
            .get_or_init(|| (0..CAPACITY).map(|_| Slot::default()).collect());
        self.route.store(route, Relaxed);
        self.until_us.store(until_us, Relaxed);
        self.first.store(self.issued.load(Acquire) + 1, Relaxed);
        self.pending_shortfall.store(0, Relaxed);
        self.active.store(generation, Release);
    }

    pub fn retire(&self, generation: u64) {
        let _ = self.active.compare_exchange(generation, 0, AcqRel, Relaxed);
    }

    fn live(&self, generation: u64, route: u64) -> bool {
        generation != 0
            && self.active.load(Acquire) == generation
            && self.route.load(Relaxed) == route
    }

    pub fn is_sampling(&self, generation: u64, route: u64) -> bool {
        self.live(generation, route)
    }

    pub(crate) fn publish_source(&self, generation: u64, route: u64, source: u64,
        start: usize, count: usize, read: usize, arrival: u8, decision: u8, device: u64, epoch: u64) {
        if self.live(generation, route) {
            self.watch.publish(generation, route, source, start, count, read, arrival, decision, device, epoch);
        }
    }

    pub fn writing(&self) -> bool {
        self.writing.load(Acquire) != 0
    }

    pub fn begin(&self, generation: u64, route: u64, frames: u64) -> Option<Open<'_>> {
        self.begin_with(generation, route, frames, Instant::now)
    }

    fn begin_with(
        &self,
        generation: u64,
        route: u64,
        frames: u64,
        clock: impl FnOnce() -> Instant,
    ) -> Option<Open<'_>> {
        // No clock, allocation or lock on the disarmed path.
        if !self.live(generation, route) || frames == 0 {
            return None;
        }
        let entered_us = self.elapsed_us(clock())?;
        if entered_us >= self.until_us.load(Relaxed) {
            self.retire(generation);
            return None;
        }
        // A failed old device close can leave an old callback in flight briefly.
        // Reserve/omit a ticket without ever waiting for a replacement writer.
        let ordinal = self.issued.fetch_add(1, AcqRel) + 1;
        self.writing
            .compare_exchange(0, ordinal, AcqRel, Relaxed)
            .ok()?;
        let open = Open {
            hit: None,
            probe: self,
            generation,
            ordinal,
            entered_us,
            requested_frames: frames,
        };
        self.live(generation, route).then_some(open)
    }

    pub fn freeze(&self, generation: u64) -> Option<Frozen> {
        self.active
            .compare_exchange(generation, 0, AcqRel, Relaxed)
            .ok()?;
        Some(self.bookmark(generation))
    }

    // A supplemental callback incident must leave the network recorder running.
    pub fn bookmark(&self, generation: u64) -> Frozen {
        Frozen {
            generation,
            first: self.first.load(Relaxed),
            last: self.issued.load(Acquire),
            in_flight: self.writing.load(Acquire),
        }
    }

    pub fn take_shortfall(&self, generation: u64, route: u64) -> Option<RenderObservation> {
        if !self.live(generation, route) || self.pending_shortfall.load(Relaxed) == 0 {
            return None;
        }
        let ordinal = self.pending_shortfall.swap(0, AcqRel);
        if ordinal == 0 || ordinal < self.first.load(Acquire) {
            return None;
        }
        self.ring.get()?[ordinal as usize % CAPACITY].load(generation, ordinal)
    }

    #[cfg(test)]
    pub fn snapshot(&self, frozen: Frozen, trigger_us: u64) -> Option<RenderEvidence> {
        self.snapshot_with_source(frozen, trigger_us, None)
    }

    pub fn snapshot_with_source(&self, frozen: Frozen, trigger_us: u64, origin: Option<u64>) -> Option<RenderEvidence> {
        let ring = self.ring.get()?;
        let first = frozen
            .first
            .max(frozen.last.saturating_sub(CAPACITY as u64 - 1));
        let mut evidence = RenderEvidence {
            trigger_us,
            retained_us: None,
            rows: Vec::new(),
            polls: Vec::new(),
            overwritten: first.saturating_sub(frozen.first),
            missing: 0,
            truncated: 0,
            poll_missing: 0,
            poll_truncated: 0,
        };
        let window = trigger_us.saturating_sub(PRE_US)..=trigger_us.saturating_add(POST_US);
        for ordinal in first..=frozen.last {
            let slot = &ring[ordinal as usize % CAPACITY];
            let Some(row) = (ordinal != frozen.in_flight)
                .then(|| slot.load_with_source(frozen.generation, ordinal, origin))
                .flatten()
            else {
                evidence.missing += 1;
                continue;
            };
            let first = evidence.retained_us.map_or(row.entered_us, |(at, _)| at);
            evidence.retained_us = Some((first, row.completed_us));
            if !window.contains(&row.entered_us) {
                continue;
            }
            if evidence.rows.len() == MAX_ROWS {
                evidence.truncated += 1;
            } else {
                evidence.rows.push(row);
            }
        }
        Some(evidence)
    }
}

impl Open<'_> {
    pub(crate) fn watched(&self, route: u64, device: u64, epoch: u64) -> Option<watched::Watched> {
        self.probe.watch.snapshot(self.generation, route, device, epoch)
    }

    pub fn finish(self, generation: u64, route: u64, scalars: RenderScalars, shortfall: bool) {
        self.finish_with(generation, route, scalars, shortfall, Instant::now);
    }

    fn finish_with(
        self,
        generation: u64,
        route: u64,
        scalars: RenderScalars,
        shortfall: bool,
        clock: impl FnOnce() -> Instant,
    ) {
        if generation != self.generation || !self.probe.live(generation, route) {
            return;
        }
        let Some(completed_us) = self.probe.elapsed_us(clock()) else {
            return;
        };
        if completed_us >= self.probe.until_us.load(Relaxed) {
            self.probe.retire(generation);
            return;
        }
        if completed_us < self.entered_us {
            return;
        }
        if let Some(ring) = self.probe.ring.get() {
            ring[self.ordinal as usize % CAPACITY].store_with_claim(
                generation,
                RenderObservation {
                    ordinal: self.ordinal,
                    entered_us: self.entered_us,
                    completed_us,
                    requested_frames: self.requested_frames,
                    scalars,
                },
                self.hit,
            );
            if shortfall {
                // A stalled diagnostic worker can miss later incidents, but
                // cannot delay the audio callback.
                let _ = self.probe.pending_shortfall.compare_exchange(
                    0, self.ordinal, Release, Relaxed,
                );
            }
        }
    }
}

impl Drop for Open<'_> {
    fn drop(&mut self) {
        self.probe.writing.store(0, Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn at(epoch: Instant, us: u64) -> Instant {
        epoch + Duration::from_micros(us)
    }

    fn add(probe: &Probe, generation: u64, route: u64, at_us: u64, frames: u64) {
        let open = probe
            .begin_with(generation, route, frames, || at(probe.epoch, at_us))
            .unwrap();
        open.finish_with(
            generation,
            route,
            RenderScalars {
                delivered_frames: frames,
                ..RenderScalars::default()
            },
            false,
            || at(probe.epoch, at_us + 10),
        );
    }

    #[test]
    fn unarmed_and_replaced_routes_take_no_clock_or_allocation() {
        let epoch = Instant::now();
        let probe = Probe::new(epoch);
        assert!(probe
            .begin_with(1, 7, 192, || panic!("clock on disarmed path"))
            .is_none());
        assert!(probe.ring.get().is_none());
        probe.arm(3, 7, at(epoch, 500_000));
        assert!(probe
            .begin_with(3, 8, 192, || panic!("clock on unrelated route"))
            .is_none());
        probe.retire(3);
        assert!(probe
            .begin_with(3, 7, 192, || panic!("clock on disarmed route"))
            .is_none());
    }

    #[test]
    fn expiry_and_inflight_replacement_do_not_publish_old_data() {
        let epoch = Instant::now();
        let probe = Probe::new(epoch);
        probe.arm(3, 7, at(epoch, 500_000));
        let old = probe.begin_with(3, 7, 192, || at(epoch, 450_000)).unwrap();
        assert!(probe.begin_with(3, 7, 192, || at(epoch, 500_000)).is_none());
        assert!(probe
            .begin_with(3, 7, 192, || panic!("clock after expiry was observed"))
            .is_none());
        probe.retire(3);
        probe.arm(5, 9, at(epoch, 900_000));
        assert!(probe.begin_with(5, 9, 384, || at(epoch, 451_000)).is_none());
        old.finish_with(5, 7, RenderScalars::default(), false, || {
            panic!("late read from expired route")
        });
        add(&probe, 5, 9, 452_000, 384);
        let evidence = probe.snapshot(probe.freeze(5).unwrap(), 451_000).unwrap();
        assert_eq!(evidence.missing, 1);
        assert_eq!(evidence.rows.len(), 1);
        assert_eq!(evidence.rows[0].requested_frames, 384);
        assert!(probe.freeze(5).is_none());
    }

    #[test]
    fn freeze_omits_inflight_even_if_matching_slot_is_later_published() {
        let epoch = Instant::now();
        let probe = Probe::new(epoch);
        probe.arm(3, 7, at(epoch, 500_000));
        add(&probe, 3, 7, 200_000, 192);
        let pending = probe.begin_with(3, 7, 192, || at(epoch, 204_000)).unwrap();
        let frozen = probe.freeze(3).unwrap();
        assert_eq!(frozen.in_flight, 2);
        // Model the last publication after the callback's guard raced the freeze.
        probe.ring.get().unwrap()[2].store(
            3,
            RenderObservation {
                ordinal: 2,
                entered_us: 204_000,
                completed_us: 204_010,
                requested_frames: 192,
                scalars: RenderScalars::default(),
            },
        );
        drop(pending);
        let evidence = probe.snapshot(frozen, 200_000).unwrap();
        assert_eq!(evidence.missing, 1);
        assert_eq!(evidence.rows.len(), 1);
        assert_eq!(evidence.rows[0].ordinal, 1);
    }

    #[test]
    fn frozen_coverage_accounts_for_overwrite_and_rejects_a_torn_slot() {
        let epoch = Instant::now();
        let probe = Probe::new(epoch);
        probe.arm(3, 7, at(epoch, 2_000_000));
        for index in 1..=300 {
            add(&probe, 3, 7, index * 1_000, 48);
        }
        let frozen = probe.freeze(3).unwrap();
        let ring = probe.ring.get().unwrap();
        ring[255].sequence.store(255 * 2 + 1, Release);
        let evidence = probe.snapshot(frozen, 250_000).unwrap();
        assert_eq!(evidence.overwritten, 44);
        assert_eq!(evidence.missing, 1);
        assert_eq!(evidence.retained_us, Some((45_000, 300_010)));
        assert_eq!(evidence.rows.len(), 64);
        assert_eq!(evidence.truncated, 6);
        assert!(evidence.rows.iter().all(|row| row.ordinal != 255));
    }
}

#[cfg(all(test, feature = "audio-latency"))]
#[path = "receive_burst_output_tests.rs"]
mod output_incident_tests;
