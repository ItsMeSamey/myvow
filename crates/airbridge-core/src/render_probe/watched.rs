use super::SourceClaim;
use std::sync::atomic::{fence, AtomicU64, Ordering::*};

/// Single worker publishes before the ordinary FIFO release. The callback
/// takes one coherent snapshot or omits the optional observation.
#[derive(Default)]
pub(super) struct Watch {
    revision: AtomicU64,
    generation: AtomicU64,
    route: AtomicU64,
    device: AtomicU64,
    epoch: AtomicU64,
    source: AtomicU64,
    start: AtomicU64,
    end: AtomicU64,
    classes: AtomicU64,
}

#[derive(Clone, Copy)]
pub(crate) struct Watched {
    pub(super) source: u64,
    pub(crate) start: usize,
    end: usize,
    arrival: u8,
    decision: u8,
    hit: Option<(u16, u8)>,
}

impl Watch {
    pub(super) fn publish(&self, generation: u64, route: u64, source: u64, start: usize,
        count: usize, read: usize, arrival: u8, decision: u8, device: u64, epoch: u64) {
        let Some(end) = start.checked_add(count) else { return };
        if !matches!((arrival, decision), (1,1) | (2,2) | (4,3)) { return; }
        if generation == 0 || route == 0 || count == 0 || (start | count | read) % 2 != 0 || read > start {
            return;
        }
        if self.generation.load(Relaxed) == generation && self.route.load(Relaxed) == route
            && self.device.load(Relaxed) == device && self.epoch.load(Relaxed) == epoch
            && self.end.load(Relaxed) > read as u64 { return; }
        let revision = self.revision.load(Relaxed);
        let Some(next) = revision.checked_add(2) else { return };
        self.revision.store(revision + 1, Relaxed);
        fence(Release);
        self.generation.store(generation, Relaxed);
        self.device.store(device, Relaxed);
        self.epoch.store(epoch, Relaxed);
        self.route.store(route, Relaxed);
        self.source.store(source, Relaxed);
        self.start.store(start as u64, Relaxed);
        self.end.store(end as u64, Relaxed);
        self.classes.store(u64::from(arrival) | u64::from(decision) << 8, Relaxed);
        self.revision.store(next, Release);
    }

    pub(super) fn snapshot(&self, generation: u64, route: u64, device: u64, epoch: u64) -> Option<Watched> {
        let revision = self.revision.load(Acquire);
        if revision == 0 || revision % 2 != 0 || self.generation.load(Relaxed) != generation
            || self.device.load(Relaxed) != device || self.epoch.load(Relaxed) != epoch
            || self.route.load(Relaxed) != route { return None; }
        let classes = self.classes.load(Relaxed);
        let watched = Watched { source: self.source.load(Relaxed),
            start: usize::try_from(self.start.load(Relaxed)).ok()?,
            end: usize::try_from(self.end.load(Relaxed)).ok()?,
            arrival: classes as u8, decision: (classes >> 8) as u8, hit: None };
        fence(Acquire);
        (self.revision.load(Relaxed) == revision).then_some(watched)
    }
}

impl Watched {
    pub(crate) fn support(&mut self, cursor: usize, samples: usize, frame: usize, right: bool) {
        if self.hit.is_some() || cursor >= self.end { return; }
        let Some(end) = cursor.checked_add(samples) else { return };
        let first = cursor.max(self.start);
        if first >= end { return; }
        let Some(index) = frame.checked_add((first - cursor) / 2) else { return };
        if let Ok(index) = u16::try_from(index) {
            self.hit = Some((index, if right { 2 } else { 1 }));
        }
    }

    pub(crate) fn finish(self, qualifies: impl FnOnce(usize, usize) -> bool)
        -> Option<(u64, SourceClaim)> {
        let (frame, tap) = self.hit?;
        qualifies(self.start, usize::from(frame)).then_some((self.source, SourceClaim {
            slot: 0, arrival: self.arrival, decision: self.decision, output_frame: frame, tap,
        }))
    }
}
