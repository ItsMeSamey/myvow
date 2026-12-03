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

/// Compact known original grant dependencies, independent of capture coverage.
/// Zero means unknown; one means a known incompatible/retired dependency set.
/// Only an exact, originally ready, even nonzero grant can remain a single grant.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CaptureGrantSummary {
    session: [u8; 16],
    authority: u64,
}

impl CaptureGrantSummary {
    fn from_grant(grant: SendGrant) -> Self {
        if grant.ready && grant.authority != 0 && grant.authority & 1 == 0 {
            Self { session: grant.session, authority: grant.authority }
        } else {
            Self::incompatible()
        }
    }

    fn incompatible() -> Self { Self { session: [0; 16], authority: 1 } }

    pub(crate) fn merge(self, other: Self) -> Self {
        // Missing detail supplies no known dependency, not a conflicting one.
        // Complete coverage is checked separately and remains lost when an
        // unknown span participates. Existing old/conflicting grants survive.
        if self.authority == 0 { return other; }
        if other.authority == 0 { return self; }
        if self == other { self } else { Self::incompatible() }
    }

    pub(crate) fn exact_grant(self) -> Option<SendGrant> {
        (self.authority != 0 && self.authority & 1 == 0).then_some(SendGrant {
            session: self.session, authority: self.authority, ready: true,
        })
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
        CaptureProvenance { frames: native_frames, precise: self.0.producer.is_some(),
            summary: CaptureGrantSummary::from_grant(self.0.grant), retained: false,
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

/// A complete single-acquisition span with its original grant and binding.
/// This contains no heap storage and cannot be reticketed during restoration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CaptureDetailSnapshot {
    source: Contribution,
    frames: usize,
}

const MAX_CAPTURE_DETAILS: usize = 8;

#[derive(Clone, Debug, PartialEq, Eq)]
enum Sources {
    Empty,
    One(Contribution),
    // The contributors stay immutable. Sender-side slices only clone this Arc
    // and move the view; they never allocate another contributor collection.
    Mixed { contributors: Arc<[Contribution]>, first: usize, frames: usize },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CaptureProvenance {
    frames: usize,
    precise: bool,
    retained: bool,
    summary: CaptureGrantSummary,
    sources: Sources,
}

impl CaptureProvenance {
    pub fn frames(&self) -> usize { self.frames }

    pub fn grant_summary(&self) -> CaptureGrantSummary { self.summary }

    /// Detail pressure never renews the original grant or invents acquisition
    /// coverage. History restoration is retained audio even in the same binding.
    pub fn from_grant_summary(frames: usize, summary: CaptureGrantSummary) -> Self {
        Self { frames, precise: false, retained: true, summary, sources: Sources::Empty }
    }

    pub fn snapshot_single_detail(&self) -> Option<CaptureDetailSnapshot> {
        let Sources::One(source) = &self.sources else { return None; };
        (self.complete_acquisitions()
            && self.summary == CaptureGrantSummary::from_grant(source.receipt.grant))
            .then_some(CaptureDetailSnapshot { source: *source, frames: self.frames })
    }

    /// The snapshot supplies its own original grant; a newer summary cannot be
    /// substituted. This never identifies history as freshly acquired audio.
    pub fn from_single_detail(snapshot: CaptureDetailSnapshot) -> Self {
        Self { frames: snapshot.frames, precise: true, retained: true,
            summary: CaptureGrantSummary::from_grant(snapshot.source.receipt.grant),
            sources: Sources::One(snapshot.source) }
    }

    pub fn as_retained(&self) -> Self {
        Self { retained: true, ..self.clone() }
    }

    pub fn is_retained(&self) -> bool { self.retained }

    fn detailed_summary(&self) -> CaptureGrantSummary {
        self.contributions().map(|source| CaptureGrantSummary::from_grant(source.receipt.grant))
            .reduce(CaptureGrantSummary::merge).unwrap_or_default()
    }

    fn stored_contributions(&self) -> &[Contribution] {
        match &self.sources {
            Sources::Empty => &[],
            Sources::One(source) => std::slice::from_ref(source),
            Sources::Mixed { contributors, .. } => contributors,
        }
    }

    fn contributions(&self) -> impl Iterator<Item = Contribution> + '_ {
        self.stored_contributions().iter().filter_map(|source| {
            let Sources::Mixed { first, frames, .. } = &self.sources else {
                return Some(*source);
            };
            // Zero-length or unqualified contributors remain dependencies; they
            // cannot prove complete acquisition coverage. Nonempty geometry is
            // bounded at construction, and views only narrow that geometry.
            if source.output_frames == 0 { return Some(*source); }
            let begin = (*first).max(source.output_first);
            let end = (first + frames).min(source.output_first + source.output_frames);
            if begin >= end { return None; }
            let mut retained = Contribution { output_first: begin - first,
                output_frames: end - begin, ..*source };
            if source.native_frames == source.output_frames {
                retained.native_first += begin - source.output_first;
                retained.native_frames = end - begin;
            }
            Some(retained)
        })
    }

    fn sources(mut sources: Vec<Contribution>, frames: usize) -> Sources {
        match sources.len() {
            0 => Sources::Empty,
            1 => Sources::One(sources.pop().unwrap()),
            _ => Sources::Mixed { contributors: sources.into(), first: 0, frames },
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
            Sources::Mixed { contributors, first, .. } => Sources::Mixed {
                contributors: Arc::clone(contributors), first: first.checked_add(offset)?, frames,
            },
        };
        let mut result = Self { frames, precise: true, retained: self.retained,
            summary: self.summary, sources };
        // Only complete original geometry can exclude a disjoint dependency.
        // Once detail is lost, the early unqualified path retains the summary.
        if self.complete_acquisitions() { result.summary = result.detailed_summary(); }
        Some(result)
    }

    /// Lose positional precision without erasing original grant dependencies.
    pub fn unqualified_frames(&self, frames: usize) -> Self {
        let keep = |source: &Contribution| Contribution { output_first: 0, output_frames: frames, ..*source };
        let sources = match &self.sources {
            Sources::Empty => Sources::Empty,
            Sources::One(source) => Sources::One(keep(source)),
            // Keep the original view and native spans. The requested output
            // length no longer supplies positional evidence for this view.
            Sources::Mixed { .. } => self.sources.clone(),
        };
        Self { frames, precise: false, retained: self.retained, summary: self.summary, sources }
    }

    /// Desktop-worker operation; empty coverage never invents a current owner.
    pub fn mix(frames: usize, contributors: Vec<(usize, Self)>) -> Self {
        let mut precise = !contributors.is_empty();
        let mut summary: Option<CaptureGrantSummary> = None;
        let mut retained = false;
        let mut sources = Vec::with_capacity(MAX_CAPTURE_DETAILS);
        for (offset, contributor) in contributors {
            // Fold every dependency even after optional detail storage fills.
            summary = Some(summary.map_or(contributor.summary, |old| old.merge(contributor.summary)));
            retained |= contributor.retained;
            let fits = offset.checked_add(contributor.frames).is_some_and(|end| end <= frames);
            precise &= fits && contributor.complete_acquisitions();
            for source in contributor.contributions() {
                if sources.len() == MAX_CAPTURE_DETAILS {
                    precise = false;
                    continue;
                }
                sources.push(if fits && contributor.precise {
                    Contribution { output_first: offset + source.output_first, ..source }
                } else {
                    Contribution { output_first: 0, output_frames: frames, ..source }
                });
            }
        }
        let mut result = Self { frames, precise, retained, summary: summary.unwrap_or_default(),
            sources: Self::sources(sources, frames) };
        // A missing part of the mix is not a new acquisition. Once that output
        // relationship is unknown, a later slice cannot rehabilitate it.
        result.precise = result.complete_acquisitions();
        result
    }

    /// Check retained known grant dependencies independently of optional acquisition
    /// metadata. This does not establish complete coverage or timing freshness.
    pub(crate) fn grants_current(&self, authority: &Authority) -> bool {
        self.frames != 0 && self.summary.exact_grant()
            .is_some_and(|grant| authority.status(grant) == GrantStatus::Current)
    }

    /// Complete original acquisition coverage only. Callers separately verify
    /// current grants, binding scope and retained history; this grants no send
    /// authority and does not establish physical capture time.
    pub(crate) fn has_complete_acquisitions(&self) -> bool {
        self.complete_acquisitions()
    }

    fn complete_acquisitions(&self) -> bool {
        if !self.precise || self.frames == 0 || self.contributions().next().is_none()
            || self.contributions().any(|source| {
                source.receipt.producer.is_none() || source.output_frames == 0
                    || source.native_frames != source.output_frames
                    || source.output_first.checked_add(source.output_frames)
                        .is_none_or(|end| end > self.frames)
            }) { return false; }
        let mut covered = 0;
        while covered < self.frames {
            let next = self.contributions()
                .filter(|source| source.output_first <= covered)
                .map(|source| source.output_first + source.output_frames)
                .max().unwrap_or(covered);
            if next <= covered { return false; }
            covered = next;
        }
        true
    }

    /// Full acquisition coverage in this logical binding, not physical
    /// post-fence capture timing or authority to transmit anything. Retained
    /// history may satisfy this origin predicate without being current capture.
    pub(crate) fn from_binding(&self, binding: u64) -> bool {
        self.complete_acquisitions()
            && self.contributions().all(|source| source.receipt.binding == Some(binding))
    }

    #[cfg(test)]
    pub(crate) fn contains_grant(&self, grant: SendGrant) -> bool {
        self.summary.exact_grant() == Some(grant)
            || self.contributions().any(|source| source.receipt.grant == grant)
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

    /// Permanent session shutdown. No pending source turnover may reopen this
    /// authority; zero is absorbing in retire and is never a publish token.
    pub(crate) fn terminate(&self) {
        self.serial.store(0, Ordering::Release);
    }

    /// Terminal Stop or checked authority exhaustion is absorbing. Ordinary
    /// source turnover and missing acquisition/binding proof are not terminal.
    pub(crate) fn is_terminated(&self) -> bool {
        self.serial.load(Ordering::Acquire) == 0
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

#[cfg(test)]
mod tests {
    use super::*;

    fn acquired(authority: &Authority, producer: &CaptureProducer, frames: usize) -> CaptureProvenance {
        CaptureAcquisition::new(producer, authority.grant(), Some(1)).finish(frames)
    }

    fn shared_sources(provenance: &CaptureProvenance) -> &Arc<[Contribution]> {
        match &provenance.sources {
            Sources::Mixed { contributors, .. } => contributors,
            _ => panic!("fixture must retain multiple contributors"),
        }
    }

    #[test]
    fn complete_binding_requires_full_union_of_real_acquisitions() {
        let authority = Authority::new([2; 16]);
        let producer = CaptureProducer::new();
        let five = acquired(&authority, &producer, 5);
        let adjacent = CaptureProvenance::mix(10, vec![(0, five.clone()), (5, five.clone())]);
        assert!(adjacent.has_complete_acquisitions());
        assert!(adjacent.from_binding(1));
        assert!(adjacent.grants_current(&authority));
        assert!(!adjacent.from_binding(2));
        let overlapping = CaptureProvenance::mix(8, vec![(0, five.clone()), (3, five.clone())]);
        assert!(overlapping.from_binding(1));

        let tail = CaptureProvenance::mix(10, vec![(0, five.clone())]);
        let gap = CaptureProvenance::mix(11, vec![(0, five.clone()), (6, five.clone())]);
        let empty = CaptureProvenance::mix(5, vec![]);
        let empty_constituent = CaptureProvenance::mix(5, vec![
            (0, five.clone()), (0, CaptureProvenance::mix(0, vec![])),
        ]);
        let unqualified = CaptureProvenance::mix(5, vec![
            (0, five.clone()), (0, five.unqualified_frames(5)),
        ]);
        for incomplete in [&tail, &gap, &empty, &empty_constituent, &unqualified] {
            assert!(!incomplete.has_complete_acquisitions());
            assert!(!incomplete.from_binding(1));
            assert!(!incomplete.slice_frames(0, 5).unwrap().from_binding(1));
        }
        assert!(tail.contains_grant(authority.grant()));
        assert_eq!(tail.frames(), 10);
    }

    #[test]
    fn mixed_slices_reuse_storage_and_preserve_original_native_offsets() {
        let authority = Authority::new([3; 16]);
        let producer = CaptureProducer::new();
        let first = acquired(&authority, &producer, 10);
        let second = acquired(&authority, &producer, 10);
        let mixed = CaptureProvenance::mix(10, vec![(0, first), (0, second)]);
        let slice = mixed.slice_frames(3, 4).unwrap();
        let nested = slice.slice_frames(1, 2).unwrap();
        assert!(Arc::ptr_eq(shared_sources(&mixed), shared_sources(&slice)));
        assert!(Arc::ptr_eq(shared_sources(&mixed), shared_sources(&nested)));
        assert_eq!(nested.frames(), 2);
        assert!(nested.from_binding(1));
        let original: Vec<_> = mixed.contributions().map(|source| source.receipt).collect();
        for (source, receipt) in nested.contributions().zip(original) {
            assert_eq!(source.receipt, receipt);
            assert_eq!(source.output_first, 0);
            assert_eq!(source.output_frames, 2);
            assert_eq!(source.native_first, 4);
            assert_eq!(source.native_frames, 2);
        }
        assert!(mixed.slice_frames(9, 2).is_none());
        assert!(mixed.slice_frames(usize::MAX, 2).is_none());

        let unknown = nested.unqualified_frames(20);
        let unknown_slice = unknown.slice_frames(10, 5).unwrap();
        assert!(Arc::ptr_eq(shared_sources(&mixed), shared_sources(&unknown)));
        assert!(Arc::ptr_eq(shared_sources(&mixed), shared_sources(&unknown_slice)));
        assert!(!unknown_slice.from_binding(1));
        assert_eq!(unknown_slice.frames(), 5);
        assert!(unknown_slice.grants_current(&authority));
        assert!(unknown_slice.contributions().all(|source| {
            source.native_first == 4 && source.native_frames == 2
        }));
    }

    #[test]
    fn single_slice_has_exact_native_offset_without_renewing_acquisition() {
        let authority = Authority::new([4; 16]);
        let original = acquired(&authority, &CaptureProducer::new(), 10);
        let slice = original.slice_frames(3, 4).unwrap();
        let source = slice.contributions().next().unwrap();
        assert_eq!(source.receipt, original.contributions().next().unwrap().receipt);
        assert_eq!(source.native_first, 3);
        assert_eq!(source.native_frames, 4);
        assert!(slice.from_binding(1));
    }

    #[test]
    fn exhausted_producer_keeps_grant_and_frame_count_without_acquisition_proof() {
        let authority = Authority::new([5; 16]);
        let producer = CaptureProducer::new();
        producer.acquisition.store(u64::MAX, Ordering::Relaxed);
        let original = acquired(&authority, &producer, 480);
        assert_eq!(original.frames(), 480);
        assert!(original.contains_grant(authority.grant()));
        assert!(original.grants_current(&authority));
        assert!(!original.has_complete_acquisitions());
        assert!(!original.from_binding(1));
        assert!(!original.slice_frames(0, 240).unwrap().from_binding(1));
        assert!(producer.acquire().is_none());
        assert!(producer.acquire().is_none());
        assert_eq!(producer.acquisition.load(Ordering::Relaxed), u64::MAX);
        let valid = acquired(&authority, &CaptureProducer::new(), 480);
        let mixed = CaptureProvenance::mix(480, vec![(0, original), (0, valid)]);
        assert_eq!(mixed.frames(), 480);
        assert!(mixed.grants_current(&authority));
        assert!(!mixed.from_binding(1));
    }

    #[test]
    fn missing_binding_withholds_only_binding_proof() {
        let authority = Authority::new([6; 16]);
        let producer = CaptureProducer::new();
        let original = CaptureAcquisition::new(&producer, authority.grant(), Some(1))
            .withhold_binding().finish(480);
        assert_eq!(original.frames(), 480);
        assert!(original.grants_current(&authority));
        assert!(original.has_complete_acquisitions());
        assert!(!original.from_binding(1));
    }

    #[test]
    fn unqualified_or_malformed_mix_never_erases_retired_grant_dependencies() {
        let authority = Authority::new([7; 16]);
        let producer = CaptureProducer::new();
        let old_grant = authority.grant();
        let old = acquired(&authority, &producer, 5);
        let transition = authority.retire().unwrap();
        assert!(authority.publish(transition));
        let new_grant = authority.grant();
        let new = acquired(&authority, &producer, 5);
        let mixed = CaptureProvenance::mix(10, vec![(0, old.clone()), (5, new.clone())]);
        // Logical binding equality is intentionally not current permission.
        assert!(mixed.from_binding(1));
        assert!(!mixed.grants_current(&authority));
        assert!(mixed.slice_frames(5, 5).unwrap().grants_current(&authority));
        let unknown = mixed.unqualified_frames(40).slice_frames(20, 10).unwrap();
        assert!(Arc::ptr_eq(shared_sources(&mixed), shared_sources(&unknown)));
        assert!(unknown.contains_grant(old_grant));
        assert!(unknown.contains_grant(new_grant));
        assert!(!unknown.grants_current(&authority));
        assert!(!unknown.from_binding(1));
        let malformed = CaptureProvenance::mix(5, vec![(usize::MAX, old), (0, new)]);
        let retained = malformed.slice_frames(0, 1).unwrap().unqualified_frames(5);
        assert!(retained.contains_grant(old_grant));
        assert!(retained.contains_grant(new_grant));
        assert!(!retained.grants_current(&authority));
        assert!(!retained.from_binding(1));
    }

    #[test]
    fn exact_turnover_never_revives_an_older_authority() {
        let authority = Authority::new([8; 16]);
        let old = authority.grant();
        let first = authority.retire().unwrap();
        assert!(!authority.grant().ready);
        let second = authority.retire().unwrap();
        assert!(!authority.publish(first));
        assert!(!authority.grant().ready);
        assert!(authority.publish(second));
        assert!(!authority.publish(first));
        assert_eq!(authority.status(old), GrantStatus::Retired);
        assert_eq!(authority.status(authority.grant()), GrantStatus::Current);
    }

    #[test]
    fn authority_exhaustion_never_wraps_or_reopens() {
        let authority = Authority::new([9; 16]);
        authority.serial.store(u64::MAX - 1, Ordering::Release);
        let last = authority.grant();
        let transition = authority.retire().unwrap();
        assert!(!authority.publish(transition));
        assert!(!authority.grant().ready);
        assert!(authority.retire().is_none());
        assert_eq!(authority.serial.load(Ordering::Acquire), 0);
        assert!(authority.retire().is_none());
        assert!(!authority.publish(transition));
        assert_eq!(authority.status(last), GrantStatus::Retired);
    }

    #[test]
    fn termination_fences_newer_turnover_and_all_later_publish_attempts() {
        let authority = Authority::new([10; 16]);
        let original = authority.grant();
        let first = authority.retire().unwrap();
        let newer = authority.retire().unwrap();
        authority.terminate();
        assert_eq!(authority.serial.load(Ordering::Acquire), 0);
        assert_eq!(authority.status(original), GrantStatus::Retired);
        assert!(!authority.grant().ready);
        assert!(!authority.publish(first));
        assert!(!authority.publish(newer));
        assert!(authority.retire().is_none());
        assert_eq!(authority.serial.load(Ordering::Acquire), 0);
        authority.terminate();
        assert!(!authority.publish(newer));
    }

    #[test]
    fn compact_history_types_have_no_heap_storage_and_fit_declared_bounds() {
        assert_eq!(std::mem::size_of::<CaptureGrantSummary>(), 24);
        assert!(std::mem::size_of::<CaptureDetailSnapshot>() <= 112);
        assert!(std::mem::size_of::<Option<CaptureDetailSnapshot>>() <= 120);
        let authority = Authority::new([11; 16]);
        let original = acquired(&authority, &CaptureProducer::new(), 480);
        let snapshot = original.snapshot_single_detail().unwrap();
        let copied = snapshot;
        assert_eq!(snapshot, copied);
    }

    #[test]
    fn bounded_detail_folds_retired_dependency_beyond_the_storage_cap() {
        let authority = Authority::new([12; 16]);
        let producer = CaptureProducer::new();
        let old = acquired(&authority, &producer, 480);
        let transition = authority.retire().unwrap();
        assert!(authority.publish(transition));
        let mut contributors: Vec<_> = (0..MAX_CAPTURE_DETAILS)
            .map(|_| (0, acquired(&authority, &producer, 480))).collect();
        contributors.push((0, old));
        let capped = CaptureProvenance::mix(480, contributors);
        assert_eq!(capped.stored_contributions().len(), MAX_CAPTURE_DETAILS);
        // Every stored detail is new, but the omitted old dependency still
        // prevents a current grant. The summary is not rebuilt from the cap.
        assert!(capped.contributions().all(|source| {
            authority.status(source.receipt.grant) == GrantStatus::Current
        }));
        assert!(!capped.grants_current(&authority));
        assert!(!capped.has_complete_acquisitions());
        assert!(!capped.from_binding(1));
        assert!(capped.snapshot_single_detail().is_none());
        let sliced = capped.slice_frames(200, 20).unwrap();
        assert_eq!(sliced.grant_summary(), capped.grant_summary());
        assert!(!sliced.grants_current(&authority));
        assert!(!sliced.from_binding(1));
        let remixed = CaptureProvenance::mix(20, vec![
            (0, sliced), (0, acquired(&authority, &producer, 20)),
        ]);
        assert!(!remixed.grants_current(&authority));
        assert!(!remixed.from_binding(1));
    }

    #[test]
    fn repeated_unknown_shrink_grow_keeps_detail_bounded_and_summary_exact() {
        let authority = Authority::new([13; 16]);
        let producer = CaptureProducer::new();
        let mut capped = CaptureProvenance::mix(480, (0..64)
            .map(|_| (0, acquired(&authority, &producer, 480))).collect());
        let summary = capped.grant_summary();
        assert!(capped.grants_current(&authority));
        assert!(!capped.from_binding(1));
        for _ in 0..64 {
            let smaller = capped.slice_frames(100, 20).unwrap();
            let larger = smaller.unqualified_frames(480);
            capped = CaptureProvenance::mix(480, vec![
                (0, larger), (0, acquired(&authority, &producer, 480)),
            ]);
            assert!(capped.stored_contributions().len() <= MAX_CAPTURE_DETAILS);
            assert_eq!(capped.grant_summary(), summary);
            assert_eq!(capped.frames(), 480);
            assert!(capped.grants_current(&authority));
            assert!(!capped.from_binding(1));
            assert!(capped.snapshot_single_detail().is_none());
        }
    }

    #[test]
    fn history_snapshot_restores_original_span_as_retained_not_current_capture() {
        let authority = Authority::new([14; 16]);
        let producer = CaptureProducer::new();
        let original = acquired(&authority, &producer, 480).slice_frames(100, 120).unwrap();
        assert!(!original.is_retained());
        let snapshot = original.snapshot_single_detail().unwrap();
        let restored = CaptureProvenance::from_single_detail(snapshot);
        assert!(restored.is_retained());
        assert!(restored.from_binding(1)); // Origin only, never fresh capture.
        assert_eq!(restored.frames(), 120);
        assert_eq!(restored.grant_summary(), original.grant_summary());
        assert_eq!(restored.contributions().next(), original.contributions().next());
        let slice = restored.slice_frames(20, 40).unwrap();
        assert!(slice.is_retained());
        assert_eq!(slice.contributions().next().unwrap().native_first, 120);
        let mixed = CaptureProvenance::mix(40, vec![
            (0, slice), (0, acquired(&authority, &producer, 40)),
        ]);
        assert!(mixed.is_retained());
        let transition = authority.retire().unwrap();
        assert!(authority.publish(transition));
        let restored_again = CaptureProvenance::from_single_detail(snapshot);
        assert!(restored_again.is_retained());
        assert!(!restored_again.grants_current(&authority));
        assert_eq!(restored_again.grant_summary(), original.grant_summary());
    }

    #[test]
    fn summary_only_fallback_preserves_authority_without_acquisition_proof() {
        let authority = Authority::new([15; 16]);
        let original = acquired(&authority, &CaptureProducer::new(), 480);
        let fallback = CaptureProvenance::from_grant_summary(480, original.grant_summary());
        assert_eq!(fallback.frames(), 480);
        assert!(fallback.is_retained());
        assert!(fallback.grants_current(&authority));
        assert!(!fallback.from_binding(1));
        assert!(fallback.snapshot_single_detail().is_none());
        assert!(fallback.stored_contributions().is_empty());
        let transition = authority.retire().unwrap();
        assert!(authority.publish(transition));
        assert!(!fallback.grants_current(&authority));
        assert_eq!(fallback.slice_frames(100, 20).unwrap().grant_summary(), original.grant_summary());
    }

    #[test]
    fn unready_known_grant_is_not_unknown_or_revived_by_snapshot() {
        let authority = Authority::new([16; 16]);
        let producer = CaptureProducer::new();
        let unready = CaptureAcquisition::new(&producer, authority.grant().restrict(false), Some(1))
            .finish(480);
        assert_ne!(unready.grant_summary(), CaptureGrantSummary::default());
        assert!(!unready.grants_current(&authority));
        let restored = CaptureProvenance::from_single_detail(unready.snapshot_single_detail().unwrap());
        assert_eq!(restored.grant_summary(), unready.grant_summary());
        assert!(!restored.grants_current(&authority));
        let unknown = CaptureProvenance::from_grant_summary(480, CaptureGrantSummary::default());
        let mixed = CaptureProvenance::mix(480, vec![(0, restored), (0, unknown)]);
        assert_eq!(mixed.grant_summary(), unready.grant_summary());
        assert!(!mixed.grants_current(&authority));
        assert!(!mixed.from_binding(1));
    }

    #[test]
    fn missing_detail_preserves_known_grants_without_inventing_a_conflict() {
        let authority = Authority::new([17; 16]);
        let producer = CaptureProducer::new();
        let known = acquired(&authority, &producer, 480);
        let known_summary = known.grant_summary();
        let missing = || CaptureProvenance::from_grant_summary(480, CaptureGrantSummary::default());
        let mixed = CaptureProvenance::mix(480, vec![(0, missing()), (0, known.clone())]);
        assert_eq!(mixed.grant_summary(), known_summary);
        assert!(mixed.grants_current(&authority)); // Known dependencies only.
        assert!(!mixed.from_binding(1));
        assert!(mixed.snapshot_single_detail().is_none());
        let remixed = CaptureProvenance::mix(20, vec![
            (0, mixed.slice_frames(100, 20).unwrap()),
            (0, acquired(&authority, &producer, 20)),
        ]);
        assert_eq!(remixed.grant_summary(), known_summary);
        assert!(!remixed.from_binding(1));
        assert!(remixed.snapshot_single_detail().is_none());
        let transition = authority.retire().unwrap();
        assert!(authority.publish(transition));
        let old_with_missing = CaptureProvenance::mix(480, vec![(0, known), (0, missing())]);
        assert_eq!(old_with_missing.grant_summary(), known_summary);
        assert!(!old_with_missing.grants_current(&authority));
        assert!(!old_with_missing.from_binding(1));
        let old_slice = old_with_missing.slice_frames(100, 20).unwrap();
        assert_eq!(old_slice.grant_summary(), known_summary);
        assert!(!old_slice.grants_current(&authority));
        assert!(!old_slice.from_binding(1));
        let conflicting = CaptureProvenance::mix(480, vec![
            (0, old_with_missing), (0, acquired(&authority, &producer, 480)), (0, missing()),
        ]);
        assert_eq!(conflicting.grant_summary(), CaptureGrantSummary::incompatible());
        assert!(!conflicting.grants_current(&authority));
        assert!(!conflicting.from_binding(1));
        let conflict_slice = conflicting.slice_frames(100, 20).unwrap();
        assert_eq!(conflict_slice.grant_summary(), CaptureGrantSummary::incompatible());
        assert!(!conflict_slice.grants_current(&authority));
        assert!(!conflict_slice.from_binding(1));
    }
}
