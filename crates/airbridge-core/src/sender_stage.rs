//! PC-only, opt-in local stage receipts. This never changes packet contents,
//! source accounting, scheduling, or the lifetime of peer latency evidence.
use crate::{CaptureTiming, LatencyBounds, LatencySnapshot, Shared};
use std::sync::atomic::{fence, AtomicU64, Ordering::*};

const SLOTS: usize = 32;
const MAX_AGE_NS: u64 = 2_000_000_000;
const WORDS: usize = 13;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Scope {
    pub(crate) session: u64,
    pub(crate) binding: u64,
    pub(crate) source: u64,
    pub(crate) cutoff: u64,
    pub(crate) epoch: u64,
    pub(crate) native_route: u64,
}
impl Scope {
    pub(crate) fn current(s: &Shared) -> Self {
        Self {
            session: s.timing_session,
            binding: s.audio_evidence.link_generation.load(Acquire),
            source: s.capture_source.load(Acquire),
            cutoff: s.latency.capture_after.load(Acquire),
            epoch: s.latency.epoch.load(Acquire),
            native_route: s.latency.native_capture_route.load(Acquire),
        }
    }
    fn words(self) -> [u64; 6] {
        [
            self.session,
            self.binding,
            self.source,
            self.cutoff,
            self.epoch,
            self.native_route,
        ]
    }
    fn from_words(w: &[u64]) -> Self {
        Self {
            session: w[0],
            binding: w[1],
            source: w[2],
            cutoff: w[3],
            epoch: w[4],
            native_route: w[5],
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CaptureStage {
    pub(crate) scope: Scope,
    pub(crate) staged: u64,
}
impl CaptureStage {
    pub(crate) fn words(self) -> [u64; 7] {
        let mut w = [0; 7];
        w[..6].copy_from_slice(&self.scope.words());
        w[6] = self.staged;
        w
    }
    pub(crate) fn from_words(w: [u64; 7]) -> Option<Self> {
        (w[6] != 0).then_some(Self {
            scope: Scope::from_words(&w),
            staged: w[6],
        })
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct EncodeStage {
    pub(crate) capture: CaptureStage,
    pub(crate) encode: u64,
}
impl EncodeStage {
    pub(crate) fn at(capture: CaptureStage, scope: Scope, encode: u64) -> Option<Self> {
        (capture.scope == scope && capture.staged <= encode).then_some(Self { capture, encode })
    }
}

/// Single-writer, one bounded read attempt. Payload loads/stores are atomic;
/// fences keep mixed publications from passing the sequence check on ARM too.
pub(crate) struct AtomicWords<const N: usize> {
    sequence: AtomicU64,
    words: [AtomicU64; N],
}
impl<const N: usize> Default for AtomicWords<N> {
    fn default() -> Self {
        Self {
            sequence: AtomicU64::new(0),
            words: [const { AtomicU64::new(0) }; N],
        }
    }
}
impl<const N: usize> AtomicWords<N> {
    pub(crate) fn store(&self, w: [u64; N]) -> bool {
        let seq = self.sequence.load(Relaxed);
        if seq > u64::MAX - 2 {
            return false;
        }
        self.sequence.store(seq + 1, Relaxed);
        fence(Release);
        for (slot, value) in self.words.iter().zip(w) {
            slot.store(value, Relaxed);
        }
        self.sequence.store(seq + 2, Release);
        true
    }
    pub(crate) fn load(&self) -> Option<[u64; N]> {
        let seq = self.sequence.load(Acquire);
        if seq == 0 || seq % 2 != 0 {
            return None;
        }
        let w = std::array::from_fn(|i| self.words[i].load(Relaxed));
        fence(Acquire);
        (self.sequence.load(Relaxed) == seq).then_some(w)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Record {
    stage: EncodeStage,
    timing: CaptureTiming,
    lower: u64,
    upper: u64,
    ambiguous: bool,
}
impl Record {
    fn words(self) -> [u64; WORDS] {
        let mut w = [0; WORDS];
        w[..6].copy_from_slice(&self.stage.capture.scope.words());
        w[6..].copy_from_slice(&[
            self.timing.time_ns,
            self.timing.uncertainty_ns,
            self.stage.capture.staged,
            self.stage.encode,
            self.lower,
            self.upper,
            u64::from(self.ambiguous),
        ]);
        w
    }
    fn from_words(w: [u64; WORDS]) -> Self {
        Self {
            stage: EncodeStage {
                capture: CaptureStage {
                    scope: Scope::from_words(&w),
                    staged: w[8],
                },
                encode: w[9],
            },
            timing: CaptureTiming {
                time_ns: w[6],
                uncertainty_ns: w[7],
            },
            lower: w[10],
            upper: w[11],
            ambiguous: w[12] != 0,
        }
    }
    fn key(self, other: Self) -> bool {
        self.stage.capture.scope == other.stage.capture.scope
            && self.timing.time_ns == other.timing.time_ns
    }
}

#[derive(Default)]
pub(crate) struct Receipts {
    next: AtomicU64,
    slots: [AtomicWords<WORDS>; SLOTS],
}
impl Receipts {
    /// Called only by the ordinary TX worker after a whole tagged primary was
    /// accepted. Copies/retries cannot overwrite the first accepted bracket.
    pub(crate) fn record(
        &self,
        stage: EncodeStage,
        timing: CaptureTiming,
        lower: u64,
        upper: u64,
        scope: Scope,
    ) -> bool {
        let Some(capture_lo) = timing.time_ns.checked_sub(timing.uncertainty_ns) else {
            return false;
        };
        if stage.capture.scope != scope
            || !timing.supports_capture_after(scope.cutoff)
            || stage.capture.staged < capture_lo
            || stage.capture.staged > stage.encode
            || stage.encode > lower
            || lower > upper
            || timing.time_ns > upper
        {
            return false;
        }
        let mut record = Record {
            stage,
            timing,
            lower,
            upper,
            ambiguous: false,
        };
        for slot in &self.slots {
            if let Some(old) = slot
                .load()
                .map(Record::from_words)
                .filter(|old| old.key(record))
            {
                if old.stage == stage && old.timing == timing && !old.ambiguous {
                    return true;
                }
                record.ambiguous = true;
            }
        }
        let next = self.next.load(Relaxed);
        if next == u64::MAX {
            return false;
        }
        if !self.slots[next as usize % SLOTS].store(record.words()) {
            return false;
        }
        self.next.store(next + 1, Release);
        true
    }
    pub(crate) fn join(
        &self,
        peer: LatencySnapshot,
        scope: Scope,
        now: u64,
        origin: u64,
    ) -> Option<SenderStageObservation> {
        let observation = peer.observation?;
        if peer.scope.session != scope.session
            || peer.scope.route != scope.cutoff
            || origin.checked_add(now)? >= observation.reading.expires_at_ns
        {
            return None;
        }
        let mut found = None;
        for slot in &self.slots {
            let Some(record) = slot.load().map(Record::from_words) else {
                continue;
            };
            if record.stage.capture.scope == scope
                && record.timing.time_ns == observation.event.source_time
            {
                if record.ambiguous || found.replace(record).is_some() {
                    return None;
                }
            }
        }
        let record = found?;
        let own_expiry = record.upper.checked_add(MAX_AGE_NS)?;
        if record.upper > now || now >= own_expiry {
            return None;
        }
        let capture_lo = record
            .timing
            .time_ns
            .checked_sub(record.timing.uncertainty_ns)?;
        let capture_hi = record
            .timing
            .time_ns
            .checked_add(record.timing.uncertainty_ns)?;
        let local = LatencyBounds {
            lower_ns: record.lower.saturating_sub(capture_hi),
            upper_ns: record.upper.checked_sub(capture_lo)?,
        };
        let total = observation.reading.bounds;
        if total.lower_ns > total.upper_ns
            || local.lower_ns > local.upper_ns
            || local.lower_ns > total.upper_ns
        {
            return None;
        }
        let remainder = LatencyBounds {
            lower_ns: total.lower_ns.saturating_sub(local.upper_ns),
            upper_ns: total.upper_ns.checked_sub(local.lower_ns)?,
        };
        Some(SenderStageObservation {
            peer,
            source_time_ns: record.timing.time_ns,
            staged_ns: record.stage.capture.staged,
            encode_entry_ns: record.stage.encode,
            handoff_lower_ns: record.lower,
            handoff_upper_ns: record.upper,
            capture_to_stage: LatencyBounds {
                lower_ns: record.stage.capture.staged.saturating_sub(capture_hi),
                upper_ns: record.stage.capture.staged.checked_sub(capture_lo)?,
            },
            stage_to_encode_ns: record
                .stage
                .encode
                .checked_sub(record.stage.capture.staged)?,
            encode_to_handoff: LatencyBounds {
                lower_ns: record.lower.checked_sub(record.stage.encode)?,
                upper_ns: record.upper.checked_sub(record.stage.encode)?,
            },
            capture_to_handoff: local,
            remainder,
            expires_at_ns: observation
                .reading
                .expires_at_ns
                .min(origin.checked_add(own_expiry)?),
        })
    }
}

/// Local stages of the first accepted tagged-primary UDP handoff. The peer
/// report does not identify which copy arrived, so `remainder` is only an
/// interval relative to that first handoff, never a network-path measurement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SenderStageObservation {
    pub peer: LatencySnapshot,
    pub source_time_ns: u64,
    pub staged_ns: u64,
    /// Encode entry of the marked source, preserved through codec lookahead.
    pub encode_entry_ns: u64,
    pub handoff_lower_ns: u64,
    pub handoff_upper_ns: u64,
    pub capture_to_stage: LatencyBounds,
    pub stage_to_encode_ns: u64,
    pub encode_to_handoff: LatencyBounds,
    pub capture_to_handoff: LatencyBounds,
    pub remainder: LatencyBounds,
    pub expires_at_ns: u64,
}
impl std::fmt::Display for SenderStageObservation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f,"sender_stage=first_tagged_primary_handoff source_time_ns={} staged_ns={} encode_entry_ns={} handoff_lower_ns={} handoff_upper_ns={} capture_stage_lower_ns={} capture_stage_upper_ns={} stage_encode_ns={} encode_handoff_lower_ns={} encode_handoff_upper_ns={} capture_handoff_lower_ns={} capture_handoff_upper_ns={} remainder_lower_ns={} remainder_upper_ns={} expires_at_ns={}",
            self.source_time_ns,self.staged_ns,self.encode_entry_ns,self.handoff_lower_ns,self.handoff_upper_ns,
            self.capture_to_stage.lower_ns,self.capture_to_stage.upper_ns,self.stage_to_encode_ns,
            self.encode_to_handoff.lower_ns,self.encode_to_handoff.upper_ns,self.capture_to_handoff.lower_ns,self.capture_to_handoff.upper_ns,
            self.remainder.lower_ns,self.remainder.upper_ns,self.expires_at_ns)
    }
}

#[cfg(test)]
thread_local! {static TEST_NOW:std::cell::Cell<Option<u64>>=const {std::cell::Cell::new(None)};}
#[cfg(test)]
pub(crate) fn test_now() -> Option<u64> {
    TEST_NOW.with(|c| c.get())
}
#[cfg(test)]
pub(crate) struct TestClock(Option<u64>);
#[cfg(test)]
impl TestClock {
    pub(crate) fn new(now: u64) -> Self {
        Self(TEST_NOW.with(|c| c.replace(Some(now))))
    }
    pub(crate) fn set(&self, now: u64) {
        TEST_NOW.with(|c| c.set(Some(now)));
    }
}
#[cfg(test)]
impl Drop for TestClock {
    fn drop(&mut self) {
        TEST_NOW.with(|c| c.set(self.0));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{LatencyEvent, LatencyObservation, LatencyOrigin, LatencyReading, LatencyScope};
    fn scope() -> Scope {
        Scope {
            session: 1,
            binding: 2,
            source: 3,
            cutoff: 0,
            epoch: 4,
            native_route: 5,
        }
    }
    fn peer(source: u64) -> LatencySnapshot {
        LatencySnapshot {
            scope: LatencyScope {
                session: 1,
                epoch: 77,
                route: 0,
            },
            observation: Some(LatencyObservation {
                reading: LatencyReading {
                    bounds: LatencyBounds {
                        lower_ns: 800,
                        upper_ns: 900,
                    },
                    expires_at_ns: 100_000,
                },
                event: LatencyEvent {
                    id: 8000,
                    source_time: source,
                    origin: LatencyOrigin::MappedEarliest(8000),
                },
            }),
        }
    }
    fn stage() -> EncodeStage {
        EncodeStage {
            capture: CaptureStage {
                scope: scope(),
                staged: 200,
            },
            encode: 300,
        }
    }
    #[test]
    fn bounded_eviction_ambiguity_future_and_inconsistent_total_fail_closed() {
        let receipts = Receipts::default();
        let timing = CaptureTiming {
            time_ns: 100,
            uncertainty_ns: 10,
        };
        assert!(receipts.record(stage(), timing, 400, 500, scope()));
        let first = receipts.join(peer(100), scope(), 1000, 0).unwrap();
        assert_eq!(
            first.peer.scope.epoch, 77,
            "remote evidence epoch is not local capture epoch4"
        );
        assert_eq!(
            first.capture_to_handoff,
            LatencyBounds {
                lower_ns: 290,
                upper_ns: 410
            }
        );
        assert!(receipts.record(stage(), timing, 600, 700, scope()));
        assert_eq!(
            receipts.join(peer(100), scope(), 1000, 0),
            Some(first),
            "second accepted primary cannot refresh first handoff"
        );
        assert!(receipts.join(peer(100), scope(), 499, 0).is_none());
        let mut impossible = peer(100);
        impossible.observation.as_mut().unwrap().reading.bounds = LatencyBounds {
            lower_ns: 0,
            upper_ns: 1,
        };
        assert!(receipts.join(impossible, scope(), 1000, 0).is_none());
        assert!(receipts.record(
            stage(),
            CaptureTiming {
                uncertainty_ns: 11,
                ..timing
            },
            400,
            500,
            scope()
        ));
        assert!(receipts.join(peer(100), scope(), 1000, 0).is_none());
        let receipts = Receipts::default();
        for n in 0..=32 {
            assert!(receipts.record(
                stage(),
                CaptureTiming {
                    time_ns: 100 + n,
                    uncertainty_ns: 10
                },
                400,
                500,
                scope()
            ));
        }
        assert!(
            receipts.join(peer(100), scope(), 1000, 0).is_none(),
            "evicted exact source stays missing"
        );
        assert!(receipts.join(peer(132), scope(), 1000, 0).is_some());
        assert!(receipts
            .join(
                peer(132),
                Scope {
                    binding: 3,
                    ..scope()
                },
                1000,
                0
            )
            .is_none());
        assert!(receipts.join(peer(132), scope(), 100_000, 0).is_none());
    }
    #[test]
    fn two_lookahead_marks_keep_selected_stage_identity() {
        use crate::latency::{PacketTag, PendingTag};
        let mut pending = Some(PendingTag {
            decoded_frame: 520,
            timing: CaptureTiming {
                time_ns: 100,
                uncertainty_ns: 1,
            },
            epoch: 4,
            native_route: None,
            stage: Some(stage()),
        });
        assert!(PendingTag::for_packet(&mut pending, 0, 480, 4).is_none());
        let carried = PendingTag::for_packet(&mut pending, 480, 480, 4);
        let newer = EncodeStage {
            capture: CaptureStage {
                staged: 250,
                ..stage().capture
            },
            encode: 350,
        };
        pending = Some(PendingTag {
            decoded_frame: 1000,
            timing: CaptureTiming {
                time_ns: 150,
                uncertainty_ns: 1,
            },
            epoch: 4,
            native_route: None,
            stage: Some(newer),
        });
        let selected: PacketTag = PendingTag::for_packet(&mut pending, 480, 480, 4)
            .or(carried)
            .unwrap();
        assert_eq!(selected.timing().time_ns, 100);
        assert_eq!(selected.stage, Some(stage()));
        let selected = PendingTag::for_packet(&mut pending, 960, 480, 4).unwrap();
        assert_eq!(selected.timing().time_ns, 150);
        assert_eq!(selected.stage, Some(newer));
    }
    #[test]
    fn clock_override_restores_after_unwind() {
        let outer = TestClock::new(123);
        let _ = std::panic::catch_unwind(|| {
            let _inner = TestClock::new(456);
            panic!("fixture");
        });
        assert_eq!(test_now(), Some(123));
        drop(outer);
        assert_eq!(test_now(), None);
    }
}
