//! Capture ownership is independent of transport renewal and physical timing.
//! Acquisition tickets never claim when buffered native audio was recorded.

use std::num::NonZeroU64;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_PRODUCER: AtomicU64 = AtomicU64::new(1);

fn issue(counter: &AtomicU64) -> Option<NonZeroU64> {
    counter.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
        (value != 0).then(|| value.checked_add(1)).flatten()
    }).ok().and_then(NonZeroU64::new)
}

/// One actual native recorder activation, created outside the callback.
pub struct CaptureProducer {
    owner: Option<NonZeroU64>,
    acquisition: AtomicU64,
}

impl CaptureProducer {
    pub fn new() -> Self {
        Self { owner: issue(&NEXT_PRODUCER), acquisition: AtomicU64::new(1) }
    }

    /// Acquire before a new native buffer, never when draining retained PCM.
    /// Each recorder has one acquisition writer. A mistaken concurrent attempt
    /// withholds provenance rather than retrying or issuing a duplicate serial.
    /// This performs no allocation, waiting, or clock query.
    pub(crate) fn acquire(&self) -> Option<ProducerTicket> {
        let owner = self.owner?;
        let current = self.acquisition.load(Ordering::Relaxed);
        let next = current.checked_add(1)?;
        let acquisition = NonZeroU64::new(current)?;
        self.acquisition.compare_exchange(current, next, Ordering::Relaxed, Ordering::Relaxed).ok()?;
        Some(ProducerTicket { owner, acquisition })
    }
}

impl Default for CaptureProducer {
    fn default() -> Self { Self::new() }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProducerTicket {
    owner: NonZeroU64,
    acquisition: NonZeroU64,
}

/// Original destination authority. Transport generation is intentionally absent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SendGrant {
    session: [u8; 16],
    authority: u64,
    ready: bool,
}

impl SendGrant {
    pub(crate) fn restrict(self, ready: bool) -> Self {
        Self { ready: self.ready && ready, ..self }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GrantStatus { Current, Retired }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct AcquisitionReceipt {
    producer: Option<ProducerTicket>,
    grant: SendGrant,
    binding: Option<u64>,
}

pub struct CaptureAcquisition(AcquisitionReceipt);

impl CaptureAcquisition {
    pub(crate) fn new(producer: &CaptureProducer, grant: SendGrant, binding: Option<u64>) -> Self {
        Self(AcquisitionReceipt { producer: producer.acquire(), grant, binding })
    }
    pub(crate) fn withhold_binding(mut self) -> Self { self.0.binding = None; self }
    pub fn finish(self, native_frames: usize) -> CaptureProvenance {
        CaptureProvenance { frames: native_frames, precise: true,
            sources: Sources::One(Contribution { receipt: self.0, output_first: 0,
                output_frames: native_frames, native_first: 0, native_frames }) }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Contribution {
    receipt: AcquisitionReceipt,
    output_first: usize,
    output_frames: usize,
    native_first: usize,
    native_frames: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Sources { Empty, One(Contribution), Mixed(Arc<[Contribution]>) }

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CaptureProvenance {
    frames: usize,
    precise: bool,
    sources: Sources,
}

impl CaptureProvenance {
    pub fn frames(&self) -> usize { self.frames }

    fn contributions(&self) -> &[Contribution] {
        match &self.sources {
            Sources::Empty => &[],
            Sources::One(source) => std::slice::from_ref(source),
            Sources::Mixed(sources) => sources,
        }
    }

    fn sources(mut sources: Vec<Contribution>) -> Sources {
        match sources.len() {
            0 => Sources::Empty,
            1 => Sources::One(sources.pop().unwrap()),
            _ => Sources::Mixed(sources.into()),
        }
    }

    /// Native-frame slicing never renews an owner, binding or acquisition.
    pub fn slice_frames(&self, offset: usize, frames: usize) -> Option<Self> {
        let end = offset.checked_add(frames)?;
        if end > self.frames { return None; }
        if offset == 0 && frames == self.frames { return Some(self.clone()); }
        if !self.precise { return Some(self.unqualified_frames(frames)); }
        let slice = |source: &Contribution| {
            let source_end = source.output_first.checked_add(source.output_frames)?;
            let first = offset.max(source.output_first);
            let last = end.min(source_end);
            (first < last).then(|| Contribution { receipt: source.receipt,
                output_first: first - offset, output_frames: last - first,
                native_first: source.native_first + (first - source.output_first),
                native_frames: last - first })
        };
        let sources = match &self.sources {
            Sources::Empty => Sources::Empty,
            Sources::One(source) => slice(source).map_or(Sources::Empty, Sources::One),
            Sources::Mixed(sources) => Self::sources(sources.iter().filter_map(slice).collect()),
        };
        Some(Self { frames, precise: true, sources })
    }

    /// Lose positional precision without erasing original grant dependencies.
    pub fn unqualified_frames(&self, frames: usize) -> Self {
        let keep = |source: &Contribution| Contribution { output_first: 0, output_frames: frames, ..*source };
        let sources = match &self.sources {
            Sources::Empty => Sources::Empty,
            Sources::One(source) => Sources::One(keep(source)),
            Sources::Mixed(sources) => Self::sources(sources.iter().map(keep).collect()),
        };
        Self { frames, precise: false, sources }
    }

    /// Desktop-worker operation; empty coverage never invents a current owner.
    pub fn mix(frames: usize, contributors: Vec<(usize, Self)>) -> Self {
        let mut precise = !contributors.is_empty();
        let mut sources = Vec::new();
        for (offset, contributor) in contributors {
            let fits = offset.checked_add(contributor.frames).is_some_and(|end| end <= frames);
            precise &= fits && contributor.precise;
            for source in contributor.contributions() {
                sources.push(if fits {
                    Contribution { output_first: offset + source.output_first, ..*source }
                } else {
                    Contribution { output_first: 0, output_frames: frames, ..*source }
                });
            }
        }
        Self { frames, precise, sources: Self::sources(sources) }
    }

    pub(crate) fn grants_current(&self, authority: &Authority) -> bool {
        self.frames != 0 && !self.contributions().is_empty()
            && self.contributions().iter().all(|source| authority.status(source.receipt.grant) == GrantStatus::Current)
    }

    pub(crate) fn from_binding(&self, binding: u64) -> bool {
        self.precise && self.frames != 0 && !self.contributions().is_empty()
            && self.contributions().iter().all(|source| source.receipt.binding == Some(binding))
    }

    #[cfg(test)]
    pub(crate) fn contains_grant(&self, grant: SendGrant) -> bool {
        self.contributions().iter().any(|source| source.receipt.grant == grant)
    }
}

#[cfg(test)]
pub(crate) fn fixture_provenance(frames: usize) -> CaptureProvenance {
    let authority = Authority::new([1; 16]);
    CaptureAcquisition::new(&CaptureProducer::new(), authority.grant(), Some(1)).finish(frames)
}

/// A specific unpublished transition. An older completion cannot reopen a
/// source retired by a later transition.
#[derive(Clone, Copy)]
pub(crate) struct Turnover(NonZeroU64);

pub(crate) struct Authority {
    session: [u8; 16],
    // Even values are published owners; odd values are retired/in transition.
    // Zero is terminal exhaustion. The serial never wraps or gets reused.
    serial: AtomicU64,
}

impl Authority {
    pub(crate) fn new(session: [u8; 16]) -> Self {
        Self { session, serial: AtomicU64::new(2) }
    }

    pub(crate) fn grant(&self) -> SendGrant {
        let serial = self.serial.load(Ordering::Acquire);
        SendGrant { session: self.session, authority: serial, ready: serial != 0 && serial & 1 == 0 }
    }

    /// Explicit source/consent retirement only, not natural completion or renewal.
    pub(crate) fn retire(&self) -> Option<Turnover> {
        let previous = self.serial.fetch_update(Ordering::AcqRel, Ordering::Acquire,
            |value| Some(if value == 0 { 0 } else {
                value.checked_add(if value & 1 == 0 { 1 } else { 2 }).unwrap_or(0)
            })).ok()?;
        let next = previous.checked_add(if previous & 1 == 0 { 1 } else { 2 })?;
        NonZeroU64::new(next).filter(|_| previous != 0).map(Turnover)
    }

    /// Call only after the selected source/peer and existing capture readiness
    /// have been published under their existing ownership locks.
    pub(crate) fn publish(&self, transition: Turnover) -> bool {
        let Some(next) = transition.0.get().checked_add(1) else { return false; };
        self.serial.compare_exchange(transition.0.get(), next, Ordering::Release, Ordering::Relaxed).is_ok()
    }

    pub(crate) fn status(&self, grant: SendGrant) -> GrantStatus {
        if grant.ready && grant.session == self.session && grant.authority != 0
            && grant.authority & 1 == 0
            && grant.authority == self.serial.load(Ordering::Acquire) {
            GrantStatus::Current
        } else { GrantStatus::Retired }
    }
}
