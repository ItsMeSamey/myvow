//! Opt-in timing from identifiable PCM ingress to a presented device frame.

use std::num::NonZeroU64;
use std::sync::atomic::{fence, AtomicBool, AtomicU64, AtomicUsize, Ordering::*};
use std::sync::{Mutex, TryLockError};

use crate::feedback_wire::{Timing, RECEIPT_BYTES};

// Only short probes relay a calibrated offset beyond the raw anchor window.
const SHORT_EXCHANGE_NS: u64 = 100_000_000;
// A fresh broad probe can intersect with other fresh raw bounds.
const MAX_PROBE_SPAN_NS: u64 = 350_000_000;
const MAX_ANCHOR_AGE_NS: u64 = 1_500_000_000;
const MAX_SAMPLE_AGE_NS: u64 = 2_000_000_000;
const MAX_INTERVAL_NS: i128 = 100_000_000;
const TIMESTAMP_ERROR_NS: i128 = 1_000;
const RELATIVE_DRIFT_PPM: i128 = 1_000;
// The remote clock may run faster than the local one.
const fn minimum_local_span(remote_ns: u64) -> u64 {
    (remote_ns as i128 * 1_000_000 / (1_000_000 + RELATIVE_DRIFT_PPM)) as u64
}
const MIRRORED_LIFETIME_NS: u64 = minimum_local_span(MAX_ANCHOR_AGE_NS);
const EXCHANGES: usize = 8;
// Marks normally begin at least 200 ms apart. Eight span the existing
// 1.5-second lifetime without allocating on either audio worker.
const PENDING_PRESENTATIONS: usize = 8;
pub(crate) const MAX_CAPTURE_UNCERTAINTY_NS: u64 = 100_000_000;
pub(crate) const TAG_BYTES: usize = 14;
static NEXT_SESSION: AtomicU64 = AtomicU64::new(1);

pub(crate) fn session_id() -> u64 {
    NEXT_SESSION.fetch_add(1, Relaxed)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// Monotonic time at which the supplied first PCM frame reached the app.
pub struct CaptureTiming {
    pub time_ns: u64,
    pub uncertainty_ns: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// Backend-observed presentation time for one identified output frame.
pub struct DeviceFrameTime {
    pub frame_offset: usize,
    pub time_ns: u64,
    /// Distance from the nominal coordinate to the earliest supported device time.
    pub before_ns: u64,
    /// Distance from the nominal coordinate to the latest supported device time.
    pub after_ns: u64,
}

impl DeviceFrameTime {
    fn earliest(self) -> Option<u64> { self.time_ns.checked_sub(self.before_ns) }
    fn latest(self) -> Option<u64> { self.time_ns.checked_add(self.after_ns) }

    fn is_fresh(self, now: u64) -> bool {
        self.time_ns <= now && self.earliest().is_some_and(|earliest| now - earliest < MAX_ANCHOR_AGE_NS)
    }
}

impl CaptureTiming {
    pub(crate) fn supports_capture_after(self, cutoff: u64) -> bool {
        self.time_ns.saturating_sub(self.uncertainty_ns) >= cutoff
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
/// Conservative interval from app capture ingress to device presentation.
pub struct LatencyBounds {
    pub lower_ns: u64,
    pub upper_ns: u64,
}

#[cfg(feature = "receive-burst-diagnostics")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct JoinedTimingRow {
    pub(crate) total: LatencyBounds,
    pub(crate) before_enqueue: LatencyBounds,
    pub(crate) after_enqueue: LatencyBounds,
}

// All three returned durations use the receiver clock. Clock::qualify bounds
// elapsed time in the sender clock at presentation; its relative frequency may
// differ by the same limit used to qualify the clock exchange.
#[cfg(feature = "receive-burst-diagnostics")]
pub(crate) fn join_enqueue_timing(
    enqueue_before_ns: u64,
    enqueue_after_ns: u64,
    presentation_ns: u64,
    presentation_errors: [u64; 2],
    total: LatencyBounds,
) -> Option<JoinedTimingRow> {
    if enqueue_before_ns > enqueue_after_ns
        || total.lower_ns > total.upper_ns
        || total.upper_ns > MAX_SAMPLE_AGE_NS
    {
        return None;
    }
    const SCALE: u128 = 1_000_000;
    let drift = RELATIVE_DRIFT_PPM as u128;
    let lower = (u128::from(total.lower_ns) * SCALE / (SCALE + drift)) as u64;
    let upper = (u128::from(total.upper_ns) * SCALE).div_ceil(SCALE - drift) as u64;
    let earliest = presentation_ns.checked_sub(presentation_errors[0])?;
    let latest = presentation_ns.checked_add(presentation_errors[1])?;
    let after_enqueue = LatencyBounds {
        lower_ns: earliest.saturating_sub(enqueue_after_ns),
        upper_ns: latest.checked_sub(enqueue_before_ns)?.min(upper),
    };
    if after_enqueue.lower_ns > after_enqueue.upper_ns {
        return None;
    }
    Some(JoinedTimingRow {
        total: LatencyBounds {
            lower_ns: lower.max(after_enqueue.lower_ns),
            upper_ns: upper,
        },
        before_enqueue: LatencyBounds {
            lower_ns: lower.saturating_sub(after_enqueue.upper_ns),
            upper_ns: upper - after_enqueue.lower_ns,
        },
        after_enqueue,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
/// A directional interval and its absolute local monotonic expiry.
pub struct LatencyReading {
    pub bounds: LatencyBounds,
    pub expires_at_ns: u64,
}

/// Local identity of one direction, even when no event qualifies for display.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct LatencyScope {
    /// Process-local native session identifier.
    pub session: u64,
    /// Directional timing-evidence generation within the session.
    pub epoch: u64,
    /// Local output identity on receive or capture reset cutoff on send.
    pub route: u64,
}

/// Presentation time in this device's absolute monotonic clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum LatencyOrigin {
    /// Nominal device timestamp of the receiver's tagged output frame.
    PresentedAt(u64),
    /// Earliest supported local presentation time. Its age is an upper bound.
    MappedEarliest(u64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct LatencyEvent {
    /// Session-relative presentation timestamp in the receiver's clock.
    pub id: u64,
    /// Session-relative capture timestamp in the sender's clock.
    pub source_time: u64,
    pub origin: LatencyOrigin,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct LatencyObservation {
    pub reading: LatencyReading,
    pub event: LatencyEvent,
}

/// The scope and the two original event timestamps identify a presentation
/// independently of its current bounds, mapped origin, or the time of a poll.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct LatencySnapshot {
    pub scope: LatencyScope,
    pub observation: Option<LatencyObservation>,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct PlaybackTiming {
    pub samples: usize,
    pub(crate) marker: Option<(usize, LocatedTag)>,
    pub(crate) route_epoch: u64,
    pub(crate) session: u64,
    // Only an observed source-free initial-prime read can arm native startup.
    pub(crate) startup_eligible: bool,
}

impl PlaybackTiming {
    pub fn marker_frame(&self) -> Option<usize> {
        self.marker.map(|(frame, _)| frame)
    }
}

pub fn monotonic_ns() -> u64 {
    let now = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
    (now.tv_sec as u64) * 1_000_000_000 + now.tv_nsec as u64
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct AudioTag {
    pub(crate) frame: usize,
    pub(crate) timing: CaptureTiming,
}

impl AudioTag {
    pub(crate) fn encode(self) -> Option<[u8; TAG_BYTES]> {
        let mut bytes = [0; TAG_BYTES];
        bytes[..2].copy_from_slice(&u16::try_from(self.frame).ok()?.to_le_bytes());
        bytes[2..10].copy_from_slice(&self.timing.time_ns.to_le_bytes());
        bytes[10..].copy_from_slice(
            &u32::try_from(self.timing.uncertainty_ns)
                .ok()?
                .to_le_bytes(),
        );
        Some(bytes)
    }

    pub(crate) fn decode(bytes: &[u8]) -> Option<Self> {
        Some(Self {
            frame: u16::from_le_bytes(bytes.get(..2)?.try_into().ok()?) as usize,
            timing: CaptureTiming {
                time_ns: u64::from_le_bytes(bytes.get(2..10)?.try_into().ok()?),
                uncertainty_ns: u32::from_le_bytes(bytes.get(10..14)?.try_into().ok()?) as u64,
            },
        })
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct LocatedTag {
    pub(crate) cursor: usize,
    pub(crate) timing: CaptureTiming,
    pub(crate) epoch: u64,
    pub(crate) route_epoch: u64,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct PendingTag {
    #[cfg(all(feature = "sender-stage-diagnostics", not(target_os = "android")))]
    pub(crate) stage: Option<crate::sender_stage::EncodeStage>,
    pub(crate) decoded_frame: u64,
    pub(crate) timing: CaptureTiming,
    pub(crate) epoch: u64,
    pub(crate) native_route: Option<NonZeroU64>,
}

#[derive(Clone, Copy)]
pub(crate) struct PacketTag {
    #[cfg(all(feature = "sender-stage-diagnostics", not(target_os = "android")))]
    pub(crate) stage: Option<crate::sender_stage::EncodeStage>,
    audio: AudioTag,
    native_route: Option<NonZeroU64>,
}

impl PacketTag {
    #[cfg(all(feature = "sender-stage-diagnostics", not(target_os = "android")))]
    pub(crate) fn timing(self) -> CaptureTiming { self.audio.timing }
    pub(crate) fn encode_current(self, active_route: u64, cutoff: u64) -> Option<[u8; TAG_BYTES]> {
        if self
            .native_route
            .is_none_or(|route| route.get() == active_route)
            && self.audio.timing.supports_capture_after(cutoff)
        {
            self.audio.encode()
        } else {
            None
        }
    }
}

impl PendingTag {
    pub(crate) fn for_packet(
        pending: &mut Option<Self>,
        first: u64,
        frames: usize,
        epoch: u64,
    ) -> Option<PacketTag> {
        let mark = pending.as_ref()?;
        if mark.epoch != epoch {
            *pending = None;
            return None;
        }
        if mark.decoded_frame >= first + frames as u64 {
            return None;
        }
        let mark = pending.take()?;
        Some(PacketTag {
            #[cfg(all(feature = "sender-stage-diagnostics", not(target_os = "android")))]
            stage: mark.stage,
            audio: AudioTag {
                frame: mark.decoded_frame.checked_sub(first)? as usize,
                timing: mark.timing,
            },
            native_route: mark.native_route,
        })
    }
}

/// One writer per PCM producer. Readers make one nonblocking attempt.
#[derive(Default)]
pub(crate) struct TagSlot {
    sequence: AtomicU64,
    cursor: AtomicUsize,
    timestamp: AtomicU64,
    uncertainty: AtomicU64,
    epoch: AtomicU64,
    route_epoch: AtomicU64,
}

impl TagSlot {
    pub(crate) fn store(&self, tag: LocatedTag) {
        self.sequence.fetch_add(1, Relaxed);
        fence(Release);
        self.cursor.store(tag.cursor, Relaxed);
        self.timestamp.store(tag.timing.time_ns, Relaxed);
        self.uncertainty.store(tag.timing.uncertainty_ns, Relaxed);
        self.epoch.store(tag.epoch, Relaxed);
        self.route_epoch.store(tag.route_epoch, Relaxed);
        self.sequence.fetch_add(1, Release);
    }

    pub(crate) fn load(&self) -> Option<LocatedTag> {
        let sequence = self.sequence.load(Acquire);
        if sequence == 0 || !sequence.is_multiple_of(2) {
            return None;
        }
        let tag = LocatedTag {
            cursor: self.cursor.load(Relaxed),
            timing: CaptureTiming {
                time_ns: self.timestamp.load(Relaxed),
                uncertainty_ns: self.uncertainty.load(Relaxed),
            },
            epoch: self.epoch.load(Relaxed),
            route_epoch: self.route_epoch.load(Relaxed),
        };
        fence(Acquire);
        (self.sequence.load(Relaxed) == sequence).then_some(tag)
    }
}

// One tag per decoded block, plus room for a partial block and a publication
// in progress. If this metadata queue fills, preserve its existing tags.
const PLAYBACK_TAG_SLOTS: usize =
    crate::playout::BUFFER_SAMPLES.div_ceil(crate::codec::FRAME_SAMPLES) + 3;

#[derive(Default)]
pub(crate) struct PlaybackTags {
    slots: [TagSlot; PLAYBACK_TAG_SLOTS],
    read: AtomicUsize,
    write: AtomicUsize,
}

impl PlaybackTags {
    /// The PCM producer stages a tag before releasing the corresponding write cursor.
    pub(crate) fn store(&self, tag: LocatedTag) -> bool {
        let write = self.write.load(Relaxed);
        let next = (write + 1) % PLAYBACK_TAG_SLOTS;
        if next == self.read.load(Acquire) {
            return false;
        }
        self.slots[write].store(tag);
        self.write.store(next, Release);
        true
    }

    /// Preserve presentation timing for any published prefix. Only a full
    /// decoded block with an accepted marker can also witness its enqueue.
    pub(crate) fn store_decoded(
        &self,
        cursor: usize,
        written: usize,
        block_samples: usize,
        tag: Option<AudioTag>,
        epoch: u64,
        route_epoch: u64,
    ) -> Option<LocatedTag> {
        let tag = tag.filter(|tag| tag.frame < written / crate::CHANNELS)?;
        let located = LocatedTag {
            cursor: cursor.wrapping_add(tag.frame * crate::CHANNELS),
            timing: tag.timing,
            epoch,
            route_epoch,
        };
        (self.store(located) && written == block_samples).then_some(located)
    }

    /// The guarded PCM consumer matches against the committed render mapping
    /// and releases only tags whose samples are already behind the read cursor.
    pub(crate) fn latest_match<T>(
        &self,
        pcm_read: usize,
        mut matches: impl FnMut(LocatedTag) -> Option<T>,
    ) -> Option<T> {
        let read = self.read.load(Relaxed);
        let write = self.write.load(Acquire);
        let mut index = read;
        let mut retired = read;
        let mut result = None;
        while index != write {
            let Some(tag) = self.slots[index].load() else {
                break;
            };
            index = (index + 1) % PLAYBACK_TAG_SLOTS;
            if let Some(found) = matches(tag) {
                result = Some(found);
            }
            // PCM cursors are wrapping ordinals. This queue never retains
            // anything farther back than half the cursor's address space.
            if tag.cursor.wrapping_sub(pcm_read) > isize::MAX as usize {
                retired = index;
            }
        }
        if retired != read {
            self.read.store(retired, Release);
        }
        result
    }

    pub(crate) fn discard_before(&self, pcm_read: usize) {
        let _ = self.latest_match(pcm_read, |_| None::<()>);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct CaptureMark {
    pub(crate) cursor: usize,
    pub(crate) epoch: u64,
    pub(crate) origin: CaptureOrigin,
}

impl CaptureMark {
    pub(crate) fn can_replace(self, previous: Self, cutoff: u64) -> bool {
        self.epoch != previous.epoch
            || !previous.origin.fits_capture_slot(cutoff)
            || self
                .origin
                .origin_ns()
                .saturating_sub(previous.origin.origin_ns())
                >= 200_000_000
    }

    pub(crate) fn packet_offset(
        self,
        first: usize,
        samples: usize,
        epoch: u64,
        cutoff: u64,
    ) -> Option<usize> {
        let offset = self.cursor.wrapping_sub(first);
        (self.epoch == epoch
            && self.origin.origin_ns() >= cutoff
            && offset < samples
            && offset.is_multiple_of(crate::CHANNELS))
        .then_some(offset)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CaptureOrigin {
    Timed(CaptureTiming),
    Since { before_ns: u64, route: NonZeroU64 },
}

impl CaptureOrigin {
    pub(crate) fn fits_capture_slot(self, cutoff: u64) -> bool {
        match self {
            Self::Timed(timing) => {
                // The complete presentation interval must accommodate both
                // sides of the capture uncertainty, even with perfect clocks.
                2 * i128::from(timing.uncertainty_ns) <= MAX_INTERVAL_NS
                    && timing.supports_capture_after(cutoff)
            }
            Self::Since { before_ns, .. } => before_ns >= cutoff,
        }
    }

    pub(crate) fn native_route(self) -> Option<NonZeroU64> {
        match self {
            Self::Timed(_) => None,
            Self::Since { route, .. } => Some(route),
        }
    }

    pub(crate) fn origin_ns(self) -> u64 {
        match self {
            Self::Timed(timing) => timing.time_ns,
            Self::Since { before_ns, .. } => before_ns,
        }
    }

    pub(crate) fn resolve(self, active_route: u64, after_ns: u64) -> Option<CaptureTiming> {
        match self {
            Self::Timed(timing) => Some(timing),
            Self::Since { before_ns, route } if route.get() == active_route => {
                let width = after_ns.checked_sub(before_ns)?;
                // Leave at least half the final presentation interval for the
                // peer clock and output device observations.
                if before_ns == 0 || i128::from(width) > MAX_INTERVAL_NS / 2 {
                    return None;
                }
                Some(CaptureTiming {
                    time_ns: before_ns + width / 2,
                    uncertainty_ns: width.div_ceil(2),
                })
            }
            Self::Since { .. } => None,
        }
    }
}

#[derive(Default)]
pub(crate) struct CaptureSlot(
    TagSlot,
    #[cfg(all(feature = "sender-stage-diagnostics", not(target_os = "android")))] AtomicU64,
    #[cfg(all(feature = "sender-stage-diagnostics", not(target_os = "android")))] crate::sender_stage::AtomicWords<7>,
);

impl CaptureSlot {
    pub(crate) fn store(&self, mark: CaptureMark) {
        #[cfg(all(feature = "sender-stage-diagnostics", not(target_os = "android")))]
        { self.store_staged(mark, None); }
        #[cfg(not(all(feature = "sender-stage-diagnostics", not(target_os = "android"))))]
        self.store_mark(mark);
    }
    fn store_mark(&self, mark: CaptureMark) {
        let (timing, route) = match mark.origin {
            CaptureOrigin::Timed(timing) => (timing, 0),
            CaptureOrigin::Since { before_ns, route } => (
                CaptureTiming {
                    time_ns: before_ns,
                    uncertainty_ns: 0,
                },
                route.get(),
            ),
        };
        // Only this wrapper interprets the route word as a provisional input.
        self.0.store(LocatedTag {
            cursor: mark.cursor,
            timing,
            epoch: mark.epoch,
            route_epoch: route,
        });
    }

    #[cfg(all(feature = "sender-stage-diagnostics", not(target_os = "android")))]
    pub(crate) fn store_staged(&self, mark: CaptureMark, stage: Option<crate::sender_stage::CaptureStage>) {
        let sequence=self.1.load(Relaxed);
        if sequence>u64::MAX-2 {
            self.1.store(u64::MAX,Release);
            self.store_mark(mark);
            return;
        }
        self.1.store(sequence+1,Relaxed); fence(Release);
        self.store_mark(mark);
        if !self.2.store(stage.filter(|_|matches!(mark.origin,CaptureOrigin::Timed(_))).map_or([0;7],|stage|stage.words())) {
            self.1.store(u64::MAX,Release);
            return;
        }
        self.1.store(sequence+2,Release);
    }
    #[cfg(all(feature = "sender-stage-diagnostics", not(target_os = "android")))]
    pub(crate) fn load_staged(&self) -> Option<(CaptureMark,Option<crate::sender_stage::CaptureStage>)> {
        let sequence=self.1.load(Acquire);
        if sequence==0 || sequence%2!=0 {return None;}
        let mark=self.load()?;
        let stage=self.2.load().and_then(crate::sender_stage::CaptureStage::from_words);
        fence(Acquire);
        (self.1.load(Relaxed)==sequence).then_some((mark,stage))
    }
    pub(crate) fn load(&self) -> Option<CaptureMark> {
        let tag = self.0.load()?;
        Some(CaptureMark {
            cursor: tag.cursor,
            epoch: tag.epoch,
            origin: match NonZeroU64::new(tag.route_epoch) {
                Some(route) => CaptureOrigin::Since {
                    before_ns: tag.timing.time_ns,
                    route,
                },
                None => CaptureOrigin::Timed(tag.timing),
            },
        })
    }
}

#[derive(Clone, Copy, Debug)]
#[cfg_attr(test, derive(PartialEq, Eq))]
struct Exchange {
    local_send: u64,
    local_receive: u64,
    remote_receive: u64,
    remote_send: u64,
}

impl Exchange {
    fn is_short(self) -> bool {
        self.local_receive.saturating_sub(self.local_send) <= SHORT_EXCHANGE_NS
    }

    fn offset_at(self, earliest: u64, latest: u64) -> Option<(i128, i128)> {
        let duration = self.local_receive.checked_sub(self.local_send)?;
        let remote_duration = self.remote_send.checked_sub(self.remote_receive)?;
        let age = self.local_receive.abs_diff(earliest).max(self.local_send.abs_diff(latest));
        if duration == 0 || duration > MAX_PROBE_SPAN_NS || age > MAX_ANCHOR_AGE_NS {
            return None;
        }
        let (lower, upper) = self.offset_bounds(age);
        (lower <= upper && remote_duration <= SHORT_EXCHANGE_NS).then_some((lower, upper))
    }

    fn offset_bounds(self, age: u64) -> (i128, i128) {
        let allowance = drift_allowance(age) + TIMESTAMP_ERROR_NS;
        (
            i128::from(self.remote_send) - i128::from(self.local_receive) - allowance,
            i128::from(self.remote_receive) - i128::from(self.local_send) + allowance,
        )
    }
}

fn drift_allowance(age: u64) -> i128 {
    (i128::from(age) * RELATIVE_DRIFT_PPM + 999_999) / 1_000_000
}

#[derive(Clone, Copy)]
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
struct OffsetHistory {
    // Avoid projecting backward across the start of this continuous chain.
    since: u64,
    probe: Exchange,
    // Offset at the latest probe's local receive time and the raw exchange
    // supporting each end. A broad intermediate exchange may span two clocks.
    bounds: (i128, i128),
    witnesses: [Exchange; 2],
}

impl OffsetHistory {
    fn project(self, earliest: u64, latest: u64) -> Option<(i128, i128)> {
        let at = self.probe.local_receive;
        let age = at.abs_diff(earliest).max(at.abs_diff(latest));
        if earliest < self.since || age > MAX_ANCHOR_AGE_NS {
            return None;
        }
        let drift = drift_allowance(age);
        Some((self.bounds.0 - drift, self.bounds.1 + drift))
    }

    fn offset_at(self, earliest: u64, latest: u64) -> Option<(i128, i128)> {
        // The exchange itself still gates freshness. Retaining each recent
        // exchange also exposes disagreements when a propagated bound breaks.
        let (lower, upper) = self.probe.offset_at(earliest, latest)?;
        Some(match self.project(earliest, latest) {
            Some((lo, hi)) => (lower.max(lo), upper.min(hi)),
            None => (lower, upper),
        })
    }

    fn advance(previous: Option<Self>, probe: Exchange, bounds: (i128, i128)) -> Self {
        let mut next = Self {
            since: probe.local_send,
            probe,
            bounds,
            witnesses: [probe; 2],
        };
        // Carry clock evidence only between ordered, nearby exchanges on both clocks.
        let Some(old) = previous.filter(|old| {
            probe.local_send >= old.probe.local_receive
                && probe.remote_receive >= old.probe.remote_send
                && probe.remote_send - old.probe.remote_send <= MAX_ANCHOR_AGE_NS
        }) else {
            return next;
        };
        let Some((lower, upper)) = old.project(probe.local_receive, probe.local_receive) else {
            return next;
        };
        let intersection = (lower.max(bounds.0), upper.min(bounds.1));
        if intersection.0 <= intersection.1 {
            next.bounds = intersection;
            next.since = old.since;
            if lower > bounds.0 {
                next.witnesses[0] = old.witnesses[0];
            }
            if upper < bounds.1 {
                next.witnesses[1] = old.witnesses[1];
            }
        }
        next
    }
}

#[derive(Clone, Copy)]
struct Presented {
    #[cfg(feature = "receive-burst-diagnostics")]
    stage: Option<QualifiedStage>,
    route: u64,
    evidence_epoch: u64,
    output_witness: Option<u64>,
    local_time: u64,
    earliest_device_time: u64,
    latest_device_time: u64,
    proof_probe_send: u64,
    source_time: u64,
    bounds: LatencyBounds,
}

impl Presented {
    fn receipt(self, route: u64, now: u64) -> Option<[u8; RECEIPT_BYTES]> {
        if self.route != route || now < self.local_time || now.checked_sub(self.earliest_device_time)? >= MAX_ANCHOR_AGE_NS {
            return None;
        }
        let mut bytes = [0; RECEIPT_BYTES];
        bytes[..8].copy_from_slice(&self.local_time.to_le_bytes());
        bytes[8..16].copy_from_slice(&self.source_time.to_le_bytes());
        bytes[16..20].copy_from_slice(&u32::try_from(self.bounds.lower_ns).ok()?.to_le_bytes());
        bytes[20..24].copy_from_slice(&u32::try_from(self.bounds.upper_ns).ok()?.to_le_bytes());
        bytes[24..28].copy_from_slice(&u32::try_from(self.local_time - self.earliest_device_time).ok()?.to_le_bytes());
        bytes[28..32].copy_from_slice(&u32::try_from(self.latest_device_time - self.local_time).ok()?.to_le_bytes());
        Some(bytes)
    }
}

#[derive(Clone, Copy)]
struct ObservedPresentation {
    #[cfg(feature = "receive-burst-diagnostics")]
    stage: Option<(u64, u64, LocatedTag)>,
    route: u64,
    source: CaptureTiming,
    device: DeviceFrameTime,
    observed_at: u64,
    offsets: Option<(i128, i128)>,
}

#[cfg(feature = "receive-burst-diagnostics")]
#[derive(Clone, Copy)]
pub(crate) struct QualifiedStage {
    pub(crate) generation: u64,
    pub(crate) handoff_generation: u64,
    pub(crate) tag: LocatedTag,
    pub(crate) evidence_epoch: u64,
    pub(crate) device: DeviceFrameTime,
    pub(crate) bounds: LatencyBounds,
}

enum Qualification {
    Published(LatencyBounds),
    WaitingForClock,
    Rejected,
}

#[derive(Clone, Copy)]
struct PeerPresented {
    capture_scope: u64,
    evidence_epoch: u64,
    observed: u64,
    source_time: u64,
    received_at: u64,
    earliest_local: i128,
    proof_probe_send: u64,
    reading: LatencyReading,
}

#[derive(Default)]
struct ClockBoundary {
    local: u64,
    remote: u64,
}

#[derive(Default)]
struct Clock {
    epoch: u64,
    evidence_epoch: u64,
    latest_probe_send: u64,
    sent: Option<u64>,
    exchanges: [Option<OffsetHistory>; EXCHANGES],
    cursor: usize,
    latest: Option<Presented>,
    pending: [Option<ObservedPresentation>; PENDING_PRESENTATIONS],
    playback_route: Option<u64>,
    // Explicit changes to the identity of output presentation evidence on this stream.
    output_scope_revision: u64,
    applied_output_change: u64,
    applied_output_moves: u64,
    invalidated_at: Option<u64>,
    // Post-conflict evidence must belong to the new segment on both clocks.
    clock_boundary: Option<ClockBoundary>,
    peer_latest: Option<PeerPresented>,
    // Local send-direction scope used by snapshot consumers, independent
    // of the remote output's wire generation and the local receive scope.
    peer_evidence_epoch: u64,
    feedback_link: u64,
    reauthenticated_at: Option<u64>,
    feedback_route_ready: bool,
    // Zero has never advertised a presentation. A nonzero closed witness
    // remains withdrawn until a qualified presentation opens its successor.
    output_witness: u64,
    output_witness_live: bool,
    peer_witness: u64,
    peer_witness_withdrawn: bool,
    // A withdrawal clears the displayable reading, but cannot admit old timestamps.
    last_presentation_time: Option<u64>,
    last_peer_presentation_time: Option<u64>,
}

impl Clock {
    fn retire_peer_receipt(&mut self) {
        self.peer_latest = None;
        self.peer_evidence_epoch = self.peer_evidence_epoch.wrapping_add(1);
    }

    fn last_incompatible_probe(&self, new: Exchange, bounds: (i128, i128)) -> Option<Exchange> {
        self.exchanges
            .iter()
            .flatten()
            .flat_map(|old| [old.probe, old.witnesses[0], old.witnesses[1]])
            .filter(|old| {
                if old.local_receive > new.local_send {
                    return false;
                }
                let (lo, hi) = old.offset_bounds(new.local_receive - old.local_send);
                lo > bounds.1 || hi < bounds.0
            })
            .max_by_key(|old| old.local_send)
    }

    fn retire_clock_segment(&mut self, witness: Option<Exchange>, local_receive: u64) {
        self.output_witness_live = false;
        let (old_until, proof_until, remote_ceiling) = witness.map_or((0, 0, u64::MAX), |old| {
            let (_, hi) = old.offset_bounds(local_receive - old.local_send);
            (
                old.local_send.saturating_sub(TIMESTAMP_ERROR_NS as u64),
                old.local_send,
                u64::try_from(i128::from(local_receive) + hi + 2 * TIMESTAMP_ERROR_NS)
                    .unwrap_or(u64::MAX),
            )
        });
        self.evidence_epoch = self.evidence_epoch.wrapping_add(1);
        self.peer_evidence_epoch = self.peer_evidence_epoch.wrapping_add(1);
        let cut = self.clock_boundary.get_or_insert_with(Default::default);
        cut.remote = cut.remote.max(remote_ceiling);
        // An earlier event remains useful only when it was certainly over by
        // the last known old request. Local receipt arrival provides that proof
        // without relying on a disputed remote presentation clock.
        self.latest = self
            .latest
            .filter(|r| r.latest_device_time < old_until && r.proof_probe_send <= proof_until);
        self.peer_latest = self
            .peer_latest
            .filter(|r| r.received_at < old_until && r.proof_probe_send <= proof_until);
    }

    fn submit(&mut self, mut frame: ObservedPresentation, now: u64) -> Option<LatencyBounds> {
        match self.qualify(&mut frame, now) {
            Qualification::Published(bounds) => Some(bounds),
            Qualification::WaitingForClock => {
                self.remember(frame);
                None
            }
            Qualification::Rejected => None,
        }
    }

    fn qualify(&mut self, frame: &mut ObservedPresentation, now: u64) -> Qualification {
        let device = frame.device;
        let (Some(earliest), Some(latest)) = (device.earliest(), device.latest()) else {
            return Qualification::Rejected;
        };
        if self.clock_boundary.as_ref().is_some_and(|cut| {
            earliest <= cut.local
                || frame
                    .source
                    .time_ns
                    .saturating_sub(frame.source.uncertainty_ns)
                    <= cut.remote
        }) {
            return Qualification::Rejected;
        }
        if self
            .invalidated_at
            .is_some_and(|cutoff| earliest <= cutoff)
        {
            return Qualification::Rejected;
        }
        if !device.is_fresh(now)
            || self
                .last_presentation_time
                .is_some_and(|last| last >= device.time_ns)
        {
            return Qualification::Rejected;
        }
        let before = i128::from(frame.source.uncertainty_ns) + i128::from(device.before_ns);
        let after = i128::from(frame.source.uncertainty_ns) + i128::from(device.after_ns);
        if before + after > MAX_INTERVAL_NS {
            return Qualification::Rejected;
        }
        let Some((mut lower, mut upper)) = self.offset_at(earliest, latest)
        else {
            return Qualification::WaitingForClock;
        };
        // New clock evidence may narrow, but cannot erase, an earlier
        // constraint on the same physical presentation.
        if let Some((old_lower, old_upper)) = frame.offsets {
            lower = lower.max(old_lower);
            upper = upper.min(old_upper);
        }
        let difference = i128::from(device.time_ns) - i128::from(frame.source.time_ns);
        let min = difference + lower - before;
        let max = difference + upper + after;
        if lower > upper || max < 0 || min > i128::from(MAX_SAMPLE_AGE_NS) {
            return Qualification::Rejected;
        }
        frame.offsets = Some((lower, upper));
        if upper - lower + before + after > MAX_INTERVAL_NS || max > i128::from(MAX_SAMPLE_AGE_NS) {
            return Qualification::WaitingForClock;
        }
        let bounds = LatencyBounds {
            lower_ns: min.max(0) as u64,
            upper_ns: max as u64,
        };
        let feedback_route = self.feedback_link != 0 && self.feedback_route_ready
            && self.playback_route == Some(frame.route);
        if feedback_route && !self.output_witness_live {
            if let Some(next) = self.output_witness.checked_add(1) {
                self.output_witness = next;
                self.output_witness_live = true;
            }
        }
        self.latest = Some(Presented {
            #[cfg(feature = "receive-burst-diagnostics")]
            stage: frame
                .stage
                .map(|(generation, handoff_generation, tag)| QualifiedStage {
                    generation,
                    handoff_generation,
                    tag,
                    evidence_epoch: self.evidence_epoch,
                    device,
                    bounds,
                }),
            route: frame.route,
            evidence_epoch: self.evidence_epoch,
            output_witness: (feedback_route && self.output_witness_live)
                .then_some(self.output_witness),
            local_time: device.time_ns,
            earliest_device_time: earliest,
            latest_device_time: latest,
            proof_probe_send: self.latest_probe_send,
            source_time: frame.source.time_ns,
            bounds,
        });
        self.last_presentation_time = Some(device.time_ns);
        Qualification::Published(bounds)
    }

    fn remember(&mut self, frame: ObservedPresentation) {
        if self
            .pending
            .iter()
            .flatten()
            .any(|old| old.device.time_ns == frame.device.time_ns)
        {
            return;
        }
        if let Some(empty) = self.pending.iter_mut().find(|entry| entry.is_none()) {
            *empty = Some(frame);
        } else if let Some(oldest) = self
            .pending
            .iter_mut()
            .flatten()
            .min_by_key(|old| old.device.time_ns)
        {
            if frame.device.time_ns > oldest.device.time_ns {
                *oldest = frame;
            }
        }
    }

    fn qualify_pending(&mut self, now: u64) {
        for i in 0..self.pending.len() {
            if let Some(mut frame) = self.pending[i].take() {
                // A clock reply may have been stamped before this real device event.
                let as_of = now.max(frame.observed_at);
                if matches!(
                    self.qualify(&mut frame, as_of),
                    Qualification::WaitingForClock
                ) {
                    self.pending[i] = Some(frame);
                }
            }
        }
    }

    fn offset_at(&self, earliest: u64, latest: u64) -> Option<(i128, i128)> {
        let mut offsets = self
            .exchanges
            .iter()
            .flatten()
            .filter_map(|probe| probe.offset_at(earliest, latest));
        let (mut lower, mut upper) = offsets.next()?;
        for (next_lower, next_upper) in offsets {
            lower = lower.max(next_lower);
            upper = upper.min(next_upper);
        }
        Some((lower, upper))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct OutputTimingToken {
    generation: u64,
    output_change: u64,
}

impl OutputTimingToken {
    #[cfg(feature = "receive-burst-diagnostics")]
    fn diagnostic_generation(self) -> u64 {
        // Each stable component advances the existing scalar identity.
        self.generation.wrapping_add(self.output_change)
    }
}

#[derive(Default)]
struct PresentationHandoff {
    generation: AtomicU64,
    deferred_output: DeferredOutputChange,
    available: AtomicBool,
    clock_conflict: AtomicBool,
    slots: [Mutex<Option<HeldPresentation>>; PENDING_PRESENTATIONS],
}

#[derive(Clone, Copy)]
struct HeldPresentation {
    token: OutputTimingToken,
    epoch: u64,
    frame: ObservedPresentation,
}

impl PresentationHandoff {
    fn token(&self) -> OutputTimingToken {
        OutputTimingToken {
            generation: self.generation.load(Acquire),
            output_change: self.deferred_output.serial.load(Acquire),
        }
    }

    fn is_current(&self, token: OutputTimingToken) -> bool {
        self.generation.load(Acquire) == token.generation
            && self.deferred_output.serial.load(Acquire) == token.output_change
            && self.deferred_output.started.load(Acquire) == token.output_change
    }

    fn retire(&self) {
        self.generation.fetch_add(1, AcqRel);
    }

    fn store(&self, held: HeldPresentation) {
        if self.clock_conflict.load(Acquire) {
            return;
        }
        for slot in &self.slots {
            let Ok(mut slot) = slot.try_lock() else {
                continue;
            };
            if !self.is_current(held.token) {
                break;
            }
            if slot.is_some_and(|old| {
                old.token == held.token
                    && old.epoch == held.epoch
                    && old.frame.route == held.frame.route
                    && old.frame.device.time_ns == held.frame.device.time_ns
            }) {
                return;
            }
            if slot.is_none_or(|old| {
                old.token != held.token
                    || (held.frame.observed_at >= old.frame.device.time_ns
                        && !old.frame.device.is_fresh(held.frame.observed_at))
            }) {
                *slot = Some(held);
                self.available.store(true, Release);
                break;
            }
        }
    }

    fn drain(&self, clock: &mut Clock, route: u64, now: u64, token: OutputTimingToken) {
        if !self.available.swap(false, AcqRel) {
            return;
        }
        for slot in &self.slots {
            let Ok(mut slot) = slot.try_lock() else {
                self.available.store(true, Release);
                continue;
            };
            let Some(held) = *slot else {
                continue;
            };
            if !self.is_current(token) {
                // A newer token may already hold a post-change marker.
                // Leave it for a reader that has applied its boundary.
                self.available.store(true, Release);
                break;
            }
            if held.token != token
                || held.epoch != clock.epoch
                || clock
                    .playback_route
                    .is_some_and(|current| current != held.frame.route)
                || (now >= held.frame.device.time_ns && !held.frame.device.is_fresh(now))
            {
                *slot = None;
            } else if held.frame.observed_at > now || held.frame.route != route {
                // A reader may have sampled its time or route before the
                // producer arrived. Leave it for a matching observation.
                self.available.store(true, Release);
            } else {
                *slot = None;
                drop(slot);
                clock.submit(held.frame, now);
            }
        }
    }
}

#[derive(Default)]
struct DeferredOutputChange {
    started: AtomicU64,
    serial: AtomicU64,
    cutoff: AtomicU64,
    moves: AtomicU64,
}

impl DeferredOutputChange {
    fn begin(&self) {
        self.started.fetch_add(1, AcqRel);
    }

    fn record(&self, cutoff: u64, moved: bool) {
        self.cutoff.fetch_max(cutoff, Release);
        if moved {
            self.moves.fetch_add(1, Release);
        }
    }

    fn finish(&self) {
        self.serial.fetch_add(1, AcqRel);
    }
}

#[derive(Default)]
pub(crate) struct Measurement {
    pub(crate) epoch: AtomicU64,
    pub(crate) peer_support: AtomicBool,
    pub(crate) capture: CaptureSlot,
    pub(crate) native_capture_route: AtomicU64,
    pub(crate) native_sender_tick: AtomicU64,
    pub(crate) playback: PlaybackTags,
    pub(crate) last_rendered: AtomicU64,
    pub(crate) capture_after: AtomicU64,
    handoff: PresentationHandoff,
    clock: Mutex<Clock>,
}

impl Measurement {
    #[cfg(test)]
    pub(crate) fn rebind(&self) {
        self.bind_feedback_link(0, 0, true);
    }

    pub(crate) fn bind_feedback_link(&self, binding: u64, cutoff: u64, different_peer: bool) {
        let mut clock = self.clock.lock().unwrap();
        let _ = self.reconcile_output(&mut clock);
        self.handoff.retire();
        if different_peer {
            self.handoff.clock_conflict.store(false, Release);
            self.peer_support.store(false, Release);
            self.last_rendered.store(0, Relaxed);
            *clock = Clock {
                epoch: self.epoch.fetch_add(1, AcqRel).wrapping_add(1),
                evidence_epoch: clock.evidence_epoch.wrapping_add(1),
                peer_evidence_epoch: clock.peer_evidence_epoch,
                output_witness: clock.output_witness,
                applied_output_change: clock.applied_output_change,
                // A move already declared belongs to the prior peer even
                // if an overlapping notification still withholds timing.
                applied_output_moves: self.handoff.deferred_output.moves.load(Acquire),
                ..Clock::default()
            };
        }
        clock.feedback_link = binding;
        clock.reauthenticated_at = (!different_peer).then_some(cutoff);
        clock.feedback_route_ready = false;
        clock.output_witness_live = false;
        clock.peer_witness = 0;
        clock.peer_witness_withdrawn = false;
        clock.retire_peer_receipt();
    }

    pub(crate) fn begin_exchange(&self, epoch: u64, at: u64) -> bool {
        let mut clock = match self.clock.try_lock() {
            Err(TryLockError::WouldBlock) => return false,
            result => result.unwrap(),
        };
        if clock.epoch != epoch {
            return false;
        }
        clock.sent = Some(at);
        true
    }

    // One missed reply restores independent clock and liveness probes on the
    // next heartbeat. Cold links also prove support through the normal exchange.
    pub(crate) fn begin_quiet_exchange(&self, epoch: u64, at: u64) -> bool {
        let mut clock = match self.clock.try_lock() {
            Err(TryLockError::WouldBlock) => return false,
            result => result.unwrap(),
        };
        if clock.epoch != epoch
            || clock.sent.is_some()
            || !self.peer_support.load(Acquire)
            || at.checked_sub(clock.latest_probe_send)
                .is_none_or(|age| age > MAX_ANCHOR_AGE_NS)
        {
            return false;
        }
        clock.sent = Some(at);
        true
    }

    pub(crate) fn record_exchange(&self, stamps: [u64; 4]) {
        let [local_send, remote_receive, remote_send, local_receive] = stamps;
        let mut clock = self.clock.lock().unwrap();
        if clock.sent != Some(local_send) {
            return;
        }
        clock.sent = None;
        let exchange = Exchange {
            local_send,
            local_receive,
            remote_receive,
            remote_send,
        };
        if let Some(bounds) = exchange.offset_at(local_receive, local_receive) {
            let index = clock.cursor;
            let last = (index + EXCHANGES - 1) % EXCHANGES;
            let previous = clock.exchanges[last];
            let conflict = self.handoff.clock_conflict.load(Relaxed);
            // Only short exchanges can reconfirm the new clock segment. Keep
            // its last short probe until the next one can validate it.
            if conflict && !exchange.is_short() {
                return;
            }
            if conflict {
                // Only the most recent segment can establish recovery. Its
                // propagated bounds retain any compatible prior constraints.
                clock.exchanges.fill(None);
                clock.exchanges[last] = previous;
            }
            let old_bounds = previous.map(|old| {
                // A stale probe cannot qualify a frame. Its drift-expanded
                // range can still disprove continuity across a long gap.
                let drift = drift_allowance(local_receive.abs_diff(old.probe.local_receive));
                let linked = (old.bounds.0 - drift, old.bounds.1 + drift);
                clock
                    .offset_at(local_receive, local_receive)
                    .map_or(linked, |(lo, hi)| (lo.max(linked.0), hi.min(linked.1)))
            });
            let rollback = previous.is_some_and(|old| {
                local_send >= old.probe.local_receive && remote_receive < old.probe.remote_send
            });
            let offset_break =
                old_bounds.is_some_and(|(lo, hi)| lo > hi || lo > bounds.1 || hi < bounds.0);
            if rollback || offset_break {
                // A raw witness must individually exclude the new clock. A
                // broad exchange may have arrived after the undetected step.
                let witness = if rollback {
                    previous.map(|old| old.probe)
                } else {
                    clock.last_incompatible_probe(exchange, bounds)
                };
                clock.retire_clock_segment(witness, local_receive);
            }
            // Broad probes contribute their fresh raw bounds, but cannot
            // relay a calibration or interrupt the existing short-probe chain.
            // During conflict recovery the ring holds only the previous probe.
            let calibration = if rollback || offset_break || !exchange.is_short() {
                None
            } else {
                clock.exchanges.iter().flatten()
                    .filter(|history| history.probe.is_short())
                    .max_by_key(|history| history.probe.local_receive)
                    .copied()
            };
            let next = OffsetHistory::advance(calibration, exchange, bounds);
            clock.exchanges[index] = Some(next);
            clock.latest_probe_send = clock.latest_probe_send.max(local_send);
            clock.cursor = (index + 1) % EXCHANGES;
            self.peer_support.store(true, Release);
            if rollback
                || offset_break
                || clock
                    .offset_at(local_receive, local_receive)
                    .is_some_and(|(lo, hi)| lo > hi)
                || (conflict && next.since == local_send)
            {
                // Reopen only after a fresh ordered probe has intersected
                // post-break evidence. Retain original published observations.
                clock.output_witness_live = false;
                if !conflict && !rollback && !offset_break {
                    clock.retire_peer_receipt();
                }
                self.handoff.clock_conflict.store(true, Release);
                self.handoff.retire();
                clock.pending.fill(None);
            } else {
                if conflict {
                    let cut = clock.clock_boundary.get_or_insert_with(Default::default);
                    cut.local = cut
                        .local
                        .max(local_receive.saturating_add(TIMESTAMP_ERROR_NS as u64));
                    cut.remote = cut
                        .remote
                        .max(remote_send.saturating_add(TIMESTAMP_ERROR_NS as u64));
                    self.handoff.retire();
                    self.handoff.clock_conflict.store(false, Release);
                }
                if let Some(token) = self.reconcile_output(&mut clock) {
                    if let Some(route) = clock.playback_route {
                        self.handoff.drain(&mut clock, route, local_receive, token);
                    }
                    if self.handoff.is_current(token) {
                        clock.qualify_pending(local_receive);
                    }
                }
            }
        }
    }

    pub(crate) fn present(
        &self,
        tag: LocatedTag,
        device: DeviceFrameTime,
        now: u64,
    ) -> Option<LatencyBounds> {
        self.present_for_diagnostic(
            tag,
            device,
            now,
            #[cfg(feature = "receive-burst-diagnostics")]
            None,
        )
    }

    // The consent stamp travels with the exact frame through a contended clock
    // handoff or pending calibration. A newer untracked frame cannot inherit it.
    pub(crate) fn present_for_diagnostic(
        &self,
        tag: LocatedTag,
        device: DeviceFrameTime,
        now: u64,
        #[cfg(feature = "receive-burst-diagnostics")] consent_generation: Option<u64>,
    ) -> Option<LatencyBounds> {
        if !device.is_fresh(now)
        {
            return None;
        }
        let token = self.handoff.token();
        let frame = ObservedPresentation {
            #[cfg(feature = "receive-burst-diagnostics")]
            stage: consent_generation.map(|grant| (grant, token.diagnostic_generation(), tag)),
            route: tag.route_epoch,
            source: tag.timing,
            device,
            observed_at: now,
            offsets: None,
        };
        let Ok(mut clock) = self.clock.try_lock() else {
            let width = 2 * i128::from(tag.timing.uncertainty_ns)
                + i128::from(device.before_ns) + i128::from(device.after_ns);
            if self.epoch.load(Acquire) != tag.epoch || width > MAX_INTERVAL_NS {
                return None;
            }
            self.handoff.store(HeldPresentation {
                token,
                epoch: tag.epoch,
                frame,
            });
            return None;
        };
        if !self.apply_deferred_output_change(&mut clock, token)
            || self.handoff.clock_conflict.load(Relaxed)
            || clock.epoch != tag.epoch
            || clock
                .playback_route
                .is_some_and(|route| route != tag.route_epoch)
            || !self.handoff.is_current(token)
        {
            return None;
        }
        let bounds = clock.submit(frame, now);
        bounds.filter(|_| self.handoff.is_current(token))
    }

    #[cfg(feature = "receive-burst-diagnostics")]
    pub(crate) fn output_timing_generation(&self) -> Option<u64> {
        let token = self.handoff.token();
        self.handoff.is_current(token).then(|| token.diagnostic_generation())
    }

    #[cfg(feature = "receive-burst-diagnostics")]
    pub(crate) fn stage_scope_if_available(&self) -> Option<(u64, u64)> {
        let mut clock = self.clock.try_lock().ok()?;
        let token = self.reconcile_output(&mut clock)?;
        (!self.handoff.clock_conflict.load(Acquire) && self.handoff.is_current(token))
            .then_some((clock.evidence_epoch, token.diagnostic_generation()))
    }

    #[cfg(feature = "receive-burst-diagnostics")]
    pub(crate) fn qualified_stage(
        &self,
        generation: u64,
        route: u64,
        now: u64,
    ) -> Option<QualifiedStage> {
        let mut clock = self.clock.try_lock().ok()?;
        let output = self.reconcile_output(&mut clock)?;
        let stage = clock.latest?.stage?;
        (stage.generation == generation
            && stage.evidence_epoch == clock.evidence_epoch
            && stage.handoff_generation == output.diagnostic_generation()
            && !self.handoff.clock_conflict.load(Acquire)
            && stage.tag.epoch == clock.epoch
            && stage.tag.route_epoch == route
            && stage.device.is_fresh(now)
            && self.handoff.is_current(output))
            .then_some(stage)
    }

    pub(crate) fn presentation_snapshot(
        &self,
        route_epoch: impl FnOnce() -> u64,
        now: impl FnOnce() -> u64,
        session: u64,
        timing_origin: u64,
    ) -> LatencySnapshot {
        let mut clock = self.clock.lock().unwrap();
        let token = self.reconcile_output(&mut clock);
        let route = route_epoch();
        let mut scope = LatencyScope {
            session,
            epoch: clock.evidence_epoch,
            // Both counters advance monotonically within this session epoch.
            // Either kind of output change advances the public identity.
            route: route.wrapping_add(clock.output_scope_revision),
        };
        let Some(token) = token else {
            return LatencySnapshot { scope, observation: None };
        };
        let now = now();
        self.handoff.drain(&mut clock, route, now, token);
        let observation = clock.latest.and_then(|frame| {
            if frame.route != route || now < frame.local_time || now.checked_sub(frame.earliest_device_time)? >= MAX_ANCHOR_AGE_NS {
                return None;
            }
            let origin = timing_origin.checked_add(frame.local_time)?;
            // A provably old event can survive a clock break. Keep the
            // evidence identity it had when it was qualified.
            scope.epoch = frame.evidence_epoch;
            Some(LatencyObservation {
                reading: LatencyReading {
                    bounds: frame.bounds,
                    expires_at_ns: timing_origin.checked_add(frame.earliest_device_time)?.checked_add(MAX_ANCHOR_AGE_NS)?,
                },
                event: LatencyEvent {
                    id: frame.local_time,
                    source_time: frame.source_time,
                    origin: LatencyOrigin::PresentedAt(origin),
                },
            })
        });
        if !self.handoff.is_current(token) {
            let _ = self.reconcile_output(&mut clock);
            scope.epoch = clock.evidence_epoch;
            scope.route = route.wrapping_add(clock.output_scope_revision);
            return LatencySnapshot { scope, observation: None };
        }
        LatencySnapshot { scope, observation }
    }

    pub(crate) fn reset_playback_route(&self, route: u64) {
        let mut clock = self.clock.lock().unwrap();
        let _ = self.reconcile_output(&mut clock);
        self.handoff.retire();
        clock.playback_route = Some(route);
        clock.feedback_route_ready = true;
        clock.output_witness_live = false;
        clock.invalidated_at = None;
        clock.latest = None;
        clock.pending.fill(None);
        // A new device may report the same monotonic stamp. Its route identity
        // separates it from any old submission still in flight.
        clock.last_presentation_time = None;
    }

    pub(crate) fn invalidate_at(&self, session_now: impl FnOnce() -> u64) {
        let mut clock = self.clock.lock().unwrap();
        let _ = self.reconcile_output(&mut clock);
        self.handoff.retire();
        Self::withdraw_output(&mut clock, session_now());
    }

    pub(crate) fn output_moved_at(&self, session_now: impl FnOnce() -> u64) {
        let mut clock = self.clock.lock().unwrap();
        let _ = self.reconcile_output(&mut clock);
        clock.output_scope_revision = clock.output_scope_revision.wrapping_add(1);
        self.handoff.retire();
        Self::withdraw_output(&mut clock, session_now());
    }

    /// Publish a local output withdrawal without waiting on the clock.
    pub(crate) fn defer_output_change(&self, cutoff: u64, moved: bool) {
        let pending = &self.handoff.deferred_output;
        pending.begin();
        pending.record(cutoff, moved);
        pending.finish();
    }

    pub(crate) fn output_change_serial(&self) -> u64 {
        self.handoff.deferred_output.started.load(Acquire)
    }

    fn apply_deferred_output_change(&self, clock: &mut Clock, token: OutputTimingToken) -> bool {
        self.apply_output_change_with(clock, token, || {})
    }

    fn apply_output_change_with(
        &self,
        clock: &mut Clock,
        token: OutputTimingToken,
        before_payload: impl FnOnce(),
    ) -> bool {
        if !self.handoff.is_current(token) {
            return false;
        }
        if clock.applied_output_change == token.output_change {
            return true;
        }
        before_payload();
        let pending = &self.handoff.deferred_output;
        let moves = pending.moves.load(Acquire);
        let cutoff = pending.cutoff.load(Acquire);
        // A read of a newer payload synchronizes with that publisher's begin.
        // Recheck after both reads so a partial batch cannot affect this Clock.
        if !self.handoff.is_current(token) {
            return false;
        }
        clock.output_scope_revision = clock.output_scope_revision
            .wrapping_add(moves.wrapping_sub(clock.applied_output_moves));
        clock.applied_output_change = token.output_change;
        clock.applied_output_moves = moves;
        Self::withdraw_output(clock, cutoff);
        true
    }

    fn reconcile_output(&self, clock: &mut Clock) -> Option<OutputTimingToken> {
        let token = self.handoff.token();
        self.apply_deferred_output_change(clock, token).then_some(token)
    }

    fn withdraw_output(clock: &mut Clock, cutoff: u64) {
        clock.output_witness_live = false;
        clock.invalidated_at = Some(clock.invalidated_at.map_or(cutoff, |old| old.max(cutoff)));
        clock.latest = None;
        // A duplicate callback for a withdrawn event cannot re-admit it.
        if let Some(last) = clock
            .pending
            .iter()
            .flatten()
            .map(|frame| frame.device.time_ns)
            .max()
        {
            clock.last_presentation_time =
                Some(clock.last_presentation_time.unwrap_or(0).max(last));
        }
        clock.pending.fill(None);
    }

    // Called under Shared's playback publication lock, as on route reset.
    pub(crate) fn feedback_timing(
        &self,
        binding: u64,
        route: u64,
        now: impl FnOnce() -> u64,
    ) -> (Timing, OutputTimingToken) {
        let mut clock = self.clock.lock().unwrap();
        let Some(token) = self.reconcile_output(&mut clock) else {
            return (Timing::Unavailable, self.handoff.token());
        };
        if clock.feedback_link != binding
            || !clock.feedback_route_ready
            || clock.playback_route != Some(route)
        {
            return (Timing::Unavailable, token);
        }
        let now = now();
        self.handoff.drain(&mut clock, route, now, token);
        let generation = clock.output_witness;
        let timing = if generation == 0 {
            Timing::Unavailable
        } else if !clock.output_witness_live {
            Timing::Withdraw(generation)
        } else {
            clock.latest
                .filter(|p| p.output_witness == Some(generation))
                .and_then(|p| p.receipt(route, now))
                .map_or(Timing::Keep(generation), |receipt| Timing::Sample(generation, receipt))
        };
        if !self.feedback_token_is_current(token) {
            return (Timing::Unavailable, token);
        }
        (timing, token)
    }

    pub(crate) fn feedback_token_is_current(&self, token: OutputTimingToken) -> bool {
        self.handoff.is_current(token)
    }

    #[cfg(test)]
    fn receipt(&self, route: u64, now: u64) -> Option<[u8; RECEIPT_BYTES]> {
        let mut clock = self.clock.lock().unwrap();
        let token = self.reconcile_output(&mut clock)?;
        self.handoff.drain(&mut clock, route, now, token);
        if !self.handoff.is_current(token) {
            return None;
        }
        clock.latest?.receipt(route, now)
    }

    pub(crate) fn record_feedback_timing(&self, binding: u64, timing: Timing, now: u64) {
        let mut clock = self.clock.lock().unwrap();
        if clock.feedback_link != binding {
            return;
        }
        let generation = match timing {
            Timing::Unavailable => {
                if clock.peer_latest.is_some() {
                    clock.retire_peer_receipt();
                }
                return;
            }
            Timing::Keep(g) | Timing::Withdraw(g) | Timing::Sample(g, _) => g,
        };
        if generation < clock.peer_witness {
            return;
        }
        if let Timing::Sample(_, receipt) = timing {
            if generation == clock.peer_witness && clock.peer_witness_withdrawn {
                return;
            }
            // A rejected diagnostic sample has no evidence for a new output
            // witness. Preserve the last qualified event and its original expiry.
            if self.record_receipt_locked(&mut clock, &receipt, now).is_some()
                && generation > clock.peer_witness
            {
                clock.peer_witness = generation;
                clock.peer_witness_withdrawn = false;
                clock.peer_evidence_epoch = clock.peer_evidence_epoch.wrapping_add(1);
                let epoch = clock.peer_evidence_epoch;
                clock.peer_latest.as_mut().unwrap().evidence_epoch = epoch;
            }
            return;
        }
        if generation > clock.peer_witness {
            clock.retire_peer_receipt();
            clock.peer_witness = generation;
            clock.peer_witness_withdrawn = false;
        }
        if clock.peer_witness_withdrawn {
            return;
        }
        match timing {
            Timing::Withdraw(_) => {
                if clock.peer_latest.is_some() {
                    clock.retire_peer_receipt();
                }
                clock.peer_witness_withdrawn = true;
            }
            Timing::Keep(_) => {
                let capture = self.capture_after.load(Acquire);
                let epoch = clock.peer_evidence_epoch;
                let conflict = self.handoff.clock_conflict.load(Acquire);
                clock.peer_latest = clock.peer_latest.filter(|peer| {
                    !conflict && peer.capture_scope == capture && peer.evidence_epoch == epoch
                });
            }
            Timing::Sample(_, _) | Timing::Unavailable => unreachable!(),
        }
    }

    #[cfg(test)]
    pub(crate) fn record_receipt(&self, bytes: &[u8], now: u64) -> Option<()> {
        let mut clock = self.clock.lock().unwrap();
        self.record_receipt_locked(&mut clock, bytes, now)
    }

    fn record_receipt_locked(&self, clock: &mut Clock, bytes: &[u8], now: u64) -> Option<()> {
        let observed = u64::from_le_bytes(bytes.get(..8)?.try_into().ok()?);
        let source_time = u64::from_le_bytes(bytes.get(8..16)?.try_into().ok()?);
        let lower_ns = u64::from(u32::from_le_bytes(bytes.get(16..20)?.try_into().ok()?));
        let upper_ns = u64::from(u32::from_le_bytes(bytes.get(20..24)?.try_into().ok()?));
        let before = u64::from(u32::from_le_bytes(bytes.get(24..28)?.try_into().ok()?));
        let after = u64::from(u32::from_le_bytes(bytes.get(28..32)?.try_into().ok()?));
        let earliest_remote = observed.checked_sub(before)?;
        let latest_remote = observed.checked_add(after)?;
        let capture_scope = self.capture_after.load(Acquire);
        if self.handoff.clock_conflict.load(Relaxed)
            || clock.clock_boundary.as_ref().is_some_and(|cut| {
                // The receipt gives local capture and remote device centers,
                // but omits the capture uncertainty.
                source_time.saturating_sub(MAX_CAPTURE_UNCERTAINTY_NS) <= cut.local
                    || earliest_remote <= cut.remote
            })
            || source_time < capture_scope
            // Same-peer reauthentication does not retire capture or its
            // clock. The receipt still needs proof that its capture is new.
            || clock.reauthenticated_at.is_some_and(|cut| {
                source_time.saturating_sub(MAX_CAPTURE_UNCERTAINTY_NS) <= cut
            })
            || source_time > now
        {
            return None;
        }
        if clock
            .last_peer_presentation_time
            .is_some_and(|last| last >= observed)
        {
            return None;
        }
        if bytes.len() != RECEIPT_BYTES || upper_ns > MAX_SAMPLE_AGE_NS
            || i128::from(upper_ns.checked_sub(lower_ns)?) > MAX_INTERVAL_NS
            || i128::from(before + after) > MAX_INTERVAL_NS
            || (lower_ns > 0 && before + after > upper_ns - lower_ns)
        {
            return None;
        }
        // The peer converted its device timestamp center into our capture clock.
        // A zero lower bound lost the raw minimum; the accepted interval was
        // at most MAX_INTERVAL_NS wide before clipping and its maximum was >= 0.
        let source = i128::from(source_time);
        let mut local_earliest = if lower_ns == 0 {
            source - MAX_INTERVAL_NS
        } else {
            source + i128::from(lower_ns)
        };
        let capture_latest = source + i128::from(upper_ns);
        let mut local_latest = capture_latest.min(i128::from(now));
        // The remote hardware had already reached the nominal coordinate before
        // issuing this report. Its uncertainty may cross now; its center cannot.
        let mut nominal_earliest = local_earliest + i128::from(minimum_local_span(before));
        let mut nominal_latest = (capture_latest - i128::from(minimum_local_span(after))).min(i128::from(now));
        if let Some((lower, upper)) = clock.offset_at(now, now) {
            if lower > upper {
                return None;
            }
            // A fresh event is at most one freshness window behind the receipt.
            // Project the peer clock over that window and intersect both witnesses.
            let drift = drift_allowance(MAX_ANCHOR_AGE_NS);
            local_earliest = local_earliest.max(i128::from(earliest_remote) - upper - drift);
            local_latest = local_latest.min(i128::from(latest_remote) - lower + drift);
            nominal_earliest = nominal_earliest.max(i128::from(observed) - upper - drift);
            nominal_latest = nominal_latest.min(i128::from(observed) - lower + drift);
        } else if !self.peer_support.load(Acquire) {
            return None;
        }
        if local_earliest > local_latest || nominal_earliest > nominal_latest {
            return None;
        }
        let expiry = u64::try_from(local_earliest + i128::from(MIRRORED_LIFETIME_NS)).ok()?;
        if now >= expiry {
            return None;
        }
        clock.peer_latest = Some(PeerPresented {
            capture_scope,
            evidence_epoch: clock.peer_evidence_epoch,
            observed,
            source_time,
            received_at: now,
            earliest_local: local_earliest,
            proof_probe_send: clock.latest_probe_send,
            reading: LatencyReading {
                bounds: LatencyBounds { lower_ns, upper_ns },
                expires_at_ns: expiry,
            },
        });
        clock.last_peer_presentation_time = Some(observed);
        Some(())
    }

    pub(crate) fn clear_peer_receipt(&self) {
        self.clock.lock().unwrap().retire_peer_receipt();
    }

    pub(crate) fn peer_presentation_snapshot(
        &self,
        binding: impl FnOnce() -> u64,
        now: impl FnOnce() -> u64,
        session: u64,
        timing_origin: u64,
    ) -> LatencySnapshot {
        let clock = self.clock.lock().unwrap();
        let mut scope = LatencyScope {
            session,
            epoch: clock.peer_evidence_epoch,
            route: self.capture_after.load(Acquire),
        };
        let now = now();
        let observation = clock.peer_latest.and_then(|peer| {
            if clock.feedback_link != binding()
                || now >= peer.reading.expires_at_ns
                || peer.capture_scope != scope.route
            {
                return None;
            }
            let expiry = timing_origin.checked_add(peer.reading.expires_at_ns)?;
            // The conservative bound may precede this session. Convert to absolute
            // monotonic time before flooring at boot, which no presentation predates.
            let earliest = u64::try_from((i128::from(timing_origin) + peer.earliest_local).max(0)).ok()?;
            // A clock break can retain a proven earlier observation. Its
            // original scope remains visible until it expires or is retired.
            scope.epoch = peer.evidence_epoch;
            Some(LatencyObservation {
                reading: LatencyReading {
                    bounds: peer.reading.bounds,
                    expires_at_ns: expiry,
                },
                event: LatencyEvent {
                    id: peer.observed,
                    source_time: peer.source_time,
                    origin: LatencyOrigin::MappedEarliest(earliest),
                },
            })
        });
        LatencySnapshot { scope, observation }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: u64 = 1_000_000;

    impl Measurement {
        pub(crate) fn latest(&self, route_epoch: u64, now: u64) -> Option<LatencyReading> {
            self.presentation_snapshot(|| route_epoch, || now, 0, 0)
                .observation
                .map(|observation| observation.reading)
        }

        pub(crate) fn latest_peer(&self, now: u64) -> Option<LatencyReading> {
            self.peer_presentation_snapshot(|| 0, || now, 0, 0)
                .observation
                .map(|observation| observation.reading)
        }
    }

    fn playback_tag(cursor: usize) -> LocatedTag {
        LocatedTag {
            cursor,
            timing: CaptureTiming {
                time_ns: 100 * MS,
                uncertainty_ns: 1_000,
            },
            epoch: 1,
            route_epoch: 1,
        }
    }

    #[test]
    fn enqueue_receipt_requires_a_full_block_and_an_accepted_playback_marker() {
        let tags = PlaybackTags::default();
        let tag = Some(AudioTag {
            frame: 1,
            timing: source(),
        });
        let start = usize::MAX - 1;
        let located = tags.store_decoded(start, 4, 4, tag, 7, 12).unwrap();
        assert_eq!(
            (located.cursor, located.epoch, located.route_epoch),
            (0, 7, 12)
        );
        assert_eq!(located.timing, source());
        // The timing marker for an in-range partial prefix still reaches playback.
        assert!(tags.store_decoded(2, 4, 8, tag, 7, 12).is_none());
        assert_eq!(tags.latest_match(0, |t| Some(t.cursor)), Some(4));
        assert!(tags.store_decoded(6, 2, 4, tag, 7, 12).is_none());
        assert!(tags.store_decoded(6, 4, 4, None, 7, 12).is_none());
        assert_eq!(tags.latest_match(0, |t| Some(t.cursor)), Some(4));
        for ordinal in 2..PLAYBACK_TAG_SLOTS - 1 {
            assert!(tags.store(playback_tag(ordinal * crate::CHANNELS + 2)));
        }
        assert!(tags.store_decoded(1000, 4, 4, tag, 7, 12).is_none());
        assert!(tags
            .latest_match(0, |t| (t.cursor == 1002).then_some(t))
            .is_none());
    }

    #[test]
    fn playback_tag_retirement_wraps_and_keeps_the_first_unread_frame() {
        let tags = PlaybackTags::default();
        let old = usize::MAX - 3;
        let last = usize::MAX - 1;
        for cursor in [old, last, 0, 2] {
            tags.store(playback_tag(cursor));
        }

        // A partially interpolated source may still be at the read cursor.
        assert_eq!(
            tags.latest_match(last, |tag| (tag.cursor != 2).then_some(tag.cursor)),
            Some(0)
        );
        assert_eq!(
            tags.latest_match(last, |tag| (tag.cursor == old).then_some(tag.cursor)),
            None
        );
        assert_eq!(
            tags.latest_match(last, |tag| (tag.cursor == last).then_some(tag.cursor)),
            Some(last)
        );
        tags.discard_before(2);
        assert_eq!(tags.latest_match(2, |tag| Some(tag.cursor)), Some(2));
        tags.discard_before(4);
        assert_eq!(tags.latest_match(4, |tag| Some(tag.cursor)), None);
    }

    #[test]
    fn a_full_playback_tag_queue_keeps_committed_tags_and_reuses_retired_slots() {
        let tags = PlaybackTags::default();
        for tag_index in 0..PLAYBACK_TAG_SLOTS {
            tags.store(playback_tag(tag_index * crate::CHANNELS));
        }
        let full = (PLAYBACK_TAG_SLOTS - 1) * crate::CHANNELS;
        assert_eq!(
            tags.latest_match(0, |tag| Some(tag.cursor)),
            Some(full - crate::CHANNELS)
        );
        assert_eq!(
            tags.latest_match(0, |tag| (tag.cursor == 0).then_some(tag.cursor)),
            Some(0)
        );
        tags.discard_before(full);
        for cursor in (full..full * 3).step_by(crate::CHANNELS) {
            tags.store(playback_tag(cursor));
            assert_eq!(
                tags.latest_match(cursor + crate::CHANNELS, |tag| Some(tag.cursor)),
                Some(cursor)
            );
        }
    }

    fn source() -> CaptureTiming {
        CaptureTiming {
            time_ns: 1_145 * MS,
            uncertainty_ns: MS / 2,
        }
    }

    fn trip(clock: &Measurement, stamps: [u64; 4]) {
        assert!(clock.begin_exchange(clock.epoch.load(Acquire), stamps[0] * MS));
        clock.record_exchange(stamps.map(|t| t * MS));
    }

    #[cfg(feature = "receive-burst-diagnostics")]
    #[test]
    fn enqueue_timing_encloses_both_clock_rates_and_uncertain_boundaries() {
        let exact = |time| LatencyBounds {
            lower_ns: time,
            upper_ns: time,
        };
        for sender_total in [99_900_000, 100_100_000] {
            let row =
                join_enqueue_timing(939 * MS, 941 * MS, 1_000 * MS, [2 * MS; 2], exact(sender_total))
                    .unwrap();
            assert!(row.total.lower_ns <= 100 * MS && row.total.upper_ns >= 100 * MS);
            assert!(
                row.before_enqueue.lower_ns <= 40 * MS && row.before_enqueue.upper_ns >= 40 * MS
            );
            assert_eq!(
                row.after_enqueue,
                LatencyBounds {
                    lower_ns: 57 * MS,
                    upper_ns: 63 * MS
                }
            );
        }
        let overlap = join_enqueue_timing(99, 105, 100, [2; 2], exact(40)).unwrap();
        assert_eq!(
            overlap.after_enqueue,
            LatencyBounds {
                lower_ns: 0,
                upper_ns: 3
            }
        );
        for (a, b, p, u, total) in [
            (102, 101, 120, 1, 80),
            (115, 125, 110, 2, 100),
            (10, 20, 120, 1, 5),
            (0, 1, u64::MAX, 1, 8),
            (0, 1, 1, 5, 8),
        ] {
            assert!(join_enqueue_timing(a, b, p, [u; 2], exact(total)).is_none());
        }
    }

    #[cfg(feature = "receive-burst-diagnostics")]
    #[test]
    fn enqueue_timing_separates_a_63ms_rise_only_when_the_intervals_support_it() {
        let compare = |enqueue: u64, enqueue_radius: u64, presented: u64, device_radius: u64| {
            let center = presented - 900;
            join_enqueue_timing(
                (enqueue - enqueue_radius) * MS,
                (enqueue + enqueue_radius) * MS,
                presented * MS,
                [device_radius * MS; 2],
                LatencyBounds {
                    lower_ns: (center - 2) * MS,
                    upper_ns: (center + 2) * MS,
                },
            )
            .unwrap()
        };
        let baseline = compare(940, 1, 1000, 1);
        let before = compare(1003, 1, 1063, 1);
        let after = compare(940, 1, 1063, 1);
        let contains = |interval: LatencyBounds, ms: u64| {
            interval.lower_ns <= ms * MS && ms * MS <= interval.upper_ns
        };
        assert!(before.before_enqueue.lower_ns > baseline.before_enqueue.upper_ns + 50 * MS);
        assert!(contains(before.after_enqueue, 60) && contains(baseline.after_enqueue, 60));
        assert!(after.after_enqueue.lower_ns > baseline.after_enqueue.upper_ns + 50 * MS);
        assert!(contains(after.before_enqueue, 40) && contains(baseline.before_enqueue, 40));

        // This publication bracket and device aperture admit both decompositions.
        let ambiguous = compare(970, 20, 1063, 20);
        assert!(contains(ambiguous.before_enqueue, 40));
        assert!(contains(ambiguous.before_enqueue, 103));
        assert!(contains(ambiguous.after_enqueue, 60));
        assert!(contains(ambiguous.after_enqueue, 123));
    }

    #[cfg(feature = "receive-burst-diagnostics")]
    #[test]
    fn enqueue_timing_handoff_follows_only_its_qualified_tag_and_scope() {
        let clock = Measurement::default();
        clock.reset_playback_route(4);
        trip(&clock, [1100, 1103, 1104, 1107]);
        let tag = LocatedTag {
            cursor: 84,
            epoch: 0,
            route_epoch: 4,
            timing: CaptureTiming {
                time_ns: 1100 * MS,
                uncertainty_ns: MS,
            },
        };
        let device = DeviceFrameTime {
            frame_offset: 9,
            time_ns: 1170 * MS,
            before_ns: 2 * MS,
            after_ns: 2 * MS,
        };
        {
            let _held = clock.clock.lock().unwrap();
            assert!(clock
                .present_for_diagnostic(tag, device, 1172 * MS, Some(18))
                .is_none());
        }
        assert!(clock.qualified_stage(18, 4, 1173 * MS).is_none());
        let snapshot = clock.presentation_snapshot(|| 4, || 1200 * MS, 7, 0);
        let accepted = clock.qualified_stage(18, 4, 1200 * MS).unwrap();
        assert_eq!(accepted.tag.cursor, tag.cursor);
        assert_eq!(accepted.tag.timing.time_ns, tag.timing.time_ns);
        assert_eq!(accepted.device, device);
        assert_eq!(
            accepted.bounds,
            snapshot.observation.unwrap().reading.bounds
        );
        assert_eq!(accepted.evidence_epoch, snapshot.scope.epoch);
        assert!(clock.qualified_stage(19, 4, 1200 * MS).is_none());
        assert!(clock.qualified_stage(18, 5, 1200 * MS).is_none());
        assert!(clock
            .qualified_stage(18, 4, device.time_ns + MAX_ANCHOR_AGE_NS)
            .is_none());
        let later = DeviceFrameTime {
            time_ns: 1180 * MS,
            ..device
        };
        assert!(clock.present(tag, later, 1201 * MS).is_some());
        assert!(clock.qualified_stage(18, 4, 1201 * MS).is_none());
        let moved = DeviceFrameTime {
            time_ns: 1190 * MS,
            ..device
        };
        assert!(clock
            .present_for_diagnostic(tag, moved, 1202 * MS, Some(18))
            .is_some());
        let previous_scope = clock.stage_scope_if_available().unwrap();
        clock.output_moved_at(|| 1203 * MS);
        let current_scope = clock.stage_scope_if_available().unwrap();
        assert_eq!(previous_scope.0, current_scope.0);
        assert_ne!(previous_scope.1, current_scope.1);
        assert!(clock.qualified_stage(18, 4, 1204 * MS).is_none());
        clock.rebind();
        assert_ne!(
            clock.stage_scope_if_available().unwrap().0,
            accepted.evidence_epoch
        );
    }

    #[test]
    fn contended_presentation_retains_the_original_device_event() {
        let clock = Measurement::default();
        clock.reset_playback_route(4);
        trip(&clock, [1100, 1103, 1104, 1107]);
        let tag = LocatedTag {
            cursor: 0,
            epoch: 0,
            route_epoch: 4,
            timing: CaptureTiming {
                time_ns: 1100 * MS,
                uncertainty_ns: 8 * MS,
            },
        };
        let device = DeviceFrameTime {
            frame_offset: 0,
            time_ns: 1170 * MS,
            before_ns: 2 * MS,
            after_ns: 2 * MS,
        };
        let submit = || {
            let _held = clock.clock.lock().unwrap();
            assert!(clock.present(tag, device, 1172 * MS).is_none());
        };
        submit();
        // These readers sampled a different route or time before this event.
        assert!(clock.latest(5, 1200 * MS).is_none());
        assert!(clock.latest(4, 1169 * MS).is_none());
        let receipt = clock.receipt(4, 1200 * MS).unwrap();
        assert_eq!(
            u64::from_le_bytes(receipt[..8].try_into().unwrap()),
            device.time_ns
        );
        let reading = clock.latest(4, 1200 * MS).unwrap();
        assert_eq!(
            reading.bounds,
            LatencyBounds {
                lower_ns: 56_927_000,
                upper_ns: 83_073_000
            }
        );
        assert_eq!(reading.expires_at_ns, 2668 * MS);
        assert!(clock.latest(4, 2670 * MS).is_none());
    }

    #[test]
    fn an_in_place_output_move_retires_history_and_contended_events() {
        let clock = Measurement::default();
        let route = 65_536;
        clock.reset_playback_route(route);
        trip(&clock, [1100, 1103, 1104, 1107]);
        let observe = |at| {
            clock.present(
                LocatedTag {
                    cursor: 0,
                    epoch: 0,
                    route_epoch: route,
                    timing: CaptureTiming {
                        time_ns: (at - 70) * MS,
                        uncertainty_ns: 8 * MS,
                    },
                },
                DeviceFrameTime {
                    frame_offset: 0,
                    time_ns: at * MS,
                    before_ns: 2 * MS,
                    after_ns: 2 * MS,
                },
                (at + 2) * MS,
            )
        };
        let snapshot = |at| clock.presentation_snapshot(|| route, || at * MS, 7, 0);
        let held = |at| {
            let _busy = clock.clock.lock().unwrap();
            assert!(observe(at).is_none());
        };

        assert!(observe(1170).is_some());
        let original = snapshot(1172);
        assert!(original.observation.is_some());
        clock.invalidate_at(|| 1180 * MS);
        let soft_gap = snapshot(1181);
        assert_eq!(soft_gap.scope, original.scope);
        assert!(soft_gap.observation.is_none());

        held(1190);
        clock.output_moved_at(|| 1200 * MS);
        let moved = snapshot(1201);
        assert_ne!(moved.scope, original.scope);
        assert!(moved.observation.is_none());
        assert!(clock.receipt(route, 1202 * MS).is_none());
        assert!(observe(1190).is_none());

        held(1210);
        assert_eq!(snapshot(1213).scope, moved.scope);
        assert_eq!(snapshot(1213).observation.unwrap().event.id, 1210 * MS);
        assert!(clock.receipt(route, 1213 * MS).is_some());
        clock.reset_playback_route(route * 2);
        let reopened = clock.presentation_snapshot(|| route * 2, || 1214 * MS, 7, 0);
        assert_ne!(reopened.scope, moved.scope);
        assert!(reopened.observation.is_none());
    }

    #[test]
    fn repeated_contended_reports_cannot_exhaust_the_handoff_or_cross_a_route_withdrawal() {
        let clock = Measurement::default();
        clock.reset_playback_route(4);
        trip(&clock, [1100, 1103, 1104, 1107]);
        let tag = LocatedTag {
            cursor: 0,
            route_epoch: 4,
            epoch: 0,
            timing: CaptureTiming {
                time_ns: 1100 * MS,
                uncertainty_ns: 8 * MS,
            },
        };
        let device = DeviceFrameTime {
            frame_offset: 0,
            time_ns: 1170 * MS,
            before_ns: 2 * MS,
            after_ns: 2 * MS,
        };
        {
            let _busy = clock.clock.lock().unwrap();
            for i in 0..PENDING_PRESENTATIONS * 2 {
                assert!(clock
                    .present(
                        tag,
                        DeviceFrameTime {
                            time_ns: device.time_ns + i as u64,
                            before_ns: 55 * MS,
                            after_ns: 55 * MS,
                            ..device
                        },
                        1175 * MS
                    )
                    .is_none());
                assert!(clock.present(tag, device, 1175 * MS).is_none());
            }
        }
        let occupied = clock
            .handoff
            .slots
            .iter()
            .filter(|slot| slot.lock().unwrap().is_some())
            .count();
        assert_eq!(occupied, 1);
        // Invalidation still completes if the fallback producer was preempted
        // in a slot. A delayed callback cannot re-submit its old device frame.
        let slot = clock.handoff.slots[0].lock().unwrap();
        clock.invalidate_at(|| 1180 * MS);
        drop(slot);
        assert!(clock.latest(4, 1200 * MS).is_none());
        assert!(clock.present(tag, device, 1200 * MS).is_none());
        assert!(clock
            .present(
                tag,
                DeviceFrameTime {
                    time_ns: 1182 * MS,
                    ..device
                },
                1200 * MS
            )
            .is_none());
        clock.reset_playback_route(5);
        assert!(clock
            .present(
                LocatedTag {
                    route_epoch: 5,
                    ..tag
                },
                device,
                1200 * MS
            )
            .is_some());
    }

    #[test]
    fn contention_cannot_revive_proof_after_invalidation_or_a_clock_conflict() {
        for condition in ["expiry", "invalidate", "route", "epoch", "clock conflict"] {
            let clock = Measurement::default();
            clock.reset_playback_route(4);
            trip(&clock, [1100, 1103, 1104, 1107]);
            let tag = LocatedTag {
                cursor: 0,
                epoch: 0,
                route_epoch: 4,
                timing: CaptureTiming {
                    time_ns: 1100 * MS,
                    uncertainty_ns: 8 * MS,
                },
            };
            let device = DeviceFrameTime {
                frame_offset: 0,
                time_ns: 1170 * MS,
                before_ns: 2 * MS,
                after_ns: 2 * MS,
            };
            {
                let _held = clock.clock.lock().unwrap();
                assert!(clock.present(tag, device, 1172 * MS).is_none());
            }
            match condition {
                "expiry" => {
                    assert!(clock.latest(4, 2670 * MS).is_none());
                }
                "invalidate" => clock.invalidate_at(|| 1190 * MS),
                "route" => clock.reset_playback_route(5),
                "epoch" => clock.rebind(),
                "clock conflict" => {
                    trip(&clock, [1200, 1280, 1281, 1207]);
                    {
                        let _held = clock.clock.lock().unwrap();
                        assert!(clock.present(tag, device, 1210 * MS).is_none());
                    }
                    for i in 1..=EXCHANGES as u64 {
                        let base = 1200 + i * 10;
                        trip(&clock, [base, base + 80, base + 81, base + 7]);
                    }
                }
                _ => unreachable!(),
            }
            assert!(clock.latest(4, 1400 * MS).is_none(), "{condition}");
            assert!(clock.latest(5, 1400 * MS).is_none(), "{condition}");
        }
    }

    #[test]
    fn rollback_keeps_old_expiry_and_requires_new_events_on_both_clocks() {
        for busy in [false, true] {
            let m = Measurement::default();
            m.reset_playback_route(4);
            let probe = |us: [u64; 4]| {
                let stamps = us.map(|u| u * 1000);
                assert!(m.begin_exchange(0, stamps[0]));
                m.record_exchange(stamps);
            };
            let submit = |capture, radius, device_time, now| {
                let tag = LocatedTag {
                    cursor: 0,
                    epoch: 0,
                    route_epoch: 4,
                    timing: CaptureTiming {
                        time_ns: capture * MS,
                        uncertainty_ns: radius * MS,
                    },
                };
                let device = DeviceFrameTime {
                    frame_offset: 0,
                    time_ns: device_time * MS,
                    before_ns: 2 * MS,
                    after_ns: 2 * MS,
                };
                let held = busy.then(|| m.clock.lock().unwrap());
                m.present(tag, device, now * MS);
                drop(held);
                m.latest(4, now * MS).unwrap()
            };
            probe([1_000_000, 1_039_000, 1_040_000, 1_041_000]);
            let old = submit(920, 1, 990, 1041);
            assert_eq!(old.expires_at_ns, 2488 * MS);
            assert!(m
                .record_receipt(&receipt(1039, 969, 65, 75), 1041 * MS)
                .is_some());
            let peer = m.latest_peer(1041 * MS).unwrap();

            // The second remote receive is 20 us before the first remote send.
            // Their numerical offset intervals nonetheless overlap under drift.
            probe([1_041_000, 1_039_980, 1_040_010, 1_082_000]);
            assert_eq!(submit(1014, 1, 1084, 1085), old);
            assert_eq!(submit(1014, 48, 1084, 1085), old);
            assert!(m.clock.lock().unwrap().pending.iter().all(Option::is_none));
            assert!(m
                .record_receipt(&receipt(1084, 1014, 65, 75), 1085 * MS)
                .is_none());
            assert!(m.latest_peer(1085 * MS).is_none());

            probe([1_120_000, 1_120_100, 1_120_300, 1_123_000]);
            assert_eq!(submit(1014, 1, 1084, 1125), old); // delayed old callback
            assert_eq!(submit(1124, 1, 1125, 1125), old); // device radius touches the cut
            assert_eq!(submit(1121, 1, 1193, 1195), old); // capture radius crosses the cut
            assert_eq!(submit(1080, 1, 1193, 1195), old); // queued old capture
            assert!(m
                .record_receipt(&receipt(1250, 1200, 65, 75), 1290 * MS)
                .is_none());
            assert!(m.latest_peer(1290 * MS).is_none());

            let new = submit(1178, 1, 1250, 1300); // true new-domain offset is -2 ms
            assert!(new.bounds.lower_ns <= 70 * MS && new.bounds.upper_ns >= 70 * MS);
            assert_eq!(new.expires_at_ns, 2748 * MS);
            assert!(m
                .record_receipt(&receipt(1388, 1320, 65, 75), 1400 * MS)
                .is_some());
            let next_peer = m.latest_peer(1400 * MS).unwrap();
            assert!(next_peer.expires_at_ns > peer.expires_at_ns);
            assert!(m.latest_peer(next_peer.expires_at_ns).is_none());
            assert!(m.latest(4, 2750 * MS).is_none());
        }
    }

    #[test]
    fn a_large_backwards_step_cannot_relabel_old_source_stamps_as_new() {
        let m = Measurement::default();
        m.reset_playback_route(4);
        trip(&m, [1000, 2000, 2001, 1041]);
        trip(&m, [1041, 1040, 1041, 1082]);
        trip(&m, [1120, 1120, 1121, 1123]);
        let observe = |at| {
            let tag = LocatedTag {
                cursor: 0,
                epoch: 0,
                route_epoch: 4,
                timing: CaptureTiming {
                    time_ns: (at - 70) * MS,
                    uncertainty_ns: MS,
                },
            };
            let device = DeviceFrameTime {
                frame_offset: 0,
                time_ns: at * MS,
                before_ns: 2 * MS,
                after_ns: 2 * MS,
            };
            m.present(tag, device, (at + 2) * MS)
        };
        // A new-looking lag can use an old capture stamp until the recovered
        // remote clock actually passes the largest possible old stamp.
        assert!(observe(1250).is_none());
        assert!(observe(2080).is_none());
        let new = observe(2250).unwrap();
        assert!(new.lower_ns <= 70 * MS && new.upper_ns >= 70 * MS);
    }

    fn clock_frame(m: &Measurement, capture: u64, at: u64) -> Option<LatencyBounds> {
        let tag = LocatedTag {
            cursor: 0,
            epoch: 0,
            route_epoch: 4,
            timing: CaptureTiming {
                time_ns: capture * MS,
                uncertainty_ns: MS,
            },
        };
        let device = DeviceFrameTime {
            frame_offset: 0,
            time_ns: at * MS,
            before_ns: 2 * MS,
            after_ns: 2 * MS,
        };
        m.present(tag, device, (at + 2) * MS)
    }

    fn output_change_fixture() -> Measurement {
        let m = Measurement::default();
        m.bind_feedback_link(1, 0, false);
        m.reset_playback_route(4);
        trip(&m, [1100, 1103, 1104, 1107]);
        let tag = LocatedTag {
            cursor: 0,
            epoch: 0,
            route_epoch: 4,
            timing: CaptureTiming { time_ns: 1100 * MS, uncertainty_ns: MS },
        };
        let device = DeviceFrameTime {
            frame_offset: 0,
            time_ns: 1170 * MS,
            before_ns: 2 * MS,
            after_ns: 2 * MS,
        };
        assert!(m.present_for_diagnostic(
            tag, device, 1172 * MS,
            #[cfg(feature = "receive-burst-diagnostics")]
            Some(9),
        ).is_some());
        m
    }

    #[test]
    fn output_withdrawal_does_not_wait_to_submit_ready_pcm() {
        let m = output_change_fixture();
        let (Timing::Sample(old_witness, _), old_token) =
            m.feedback_timing(1, 4, || 1172 * MS)
        else { panic!("fixture did not prepare a report"); };
        let handoff_before = m.handoff.token();
        let stereo_frame = [321i16, -123i16];
        std::thread::scope(|scope| {
            let held = m.clock.lock().unwrap();
            let (submitted, ready) = std::sync::mpsc::sync_channel(1);
            let measurement = &m;
            scope.spawn(move || {
                measurement.defer_output_change(1180 * MS, false);
                // Synthetic backend records the ready write after the real
                // withdrawal entry point used by the Pulse worker.
                submitted.send(stereo_frame).unwrap();
            });
            let written = ready.recv_timeout(std::time::Duration::from_secs(2));
            let token_current_at_submit = m.feedback_token_is_current(old_token);
            drop(held);
            assert_eq!(written.unwrap(), stereo_frame);
            assert!(!token_current_at_submit);
        });
        let after = m.handoff.token();
        assert_eq!(after.output_change, handoff_before.output_change + 1);
        assert_eq!(after.generation, handoff_before.generation);
        assert!(m.latest(4, 1181 * MS).is_none());
        assert_eq!(
            m.feedback_timing(1, 4, || 1181 * MS).0,
            Timing::Withdraw(old_witness)
        );
        assert!(m.handoff.is_current(after));
        assert!(clock_frame(&m, 1100, 1179).is_none());
        assert!(clock_frame(&m, 1100, 1181).is_none(), "device interval straddles the cut");
    }

    #[test]
    fn overlapping_output_changes_fence_feedback_and_stage_before_coalesced_apply() {
        let m = output_change_fixture();
        let (Timing::Sample(witness, _), old) = m.feedback_timing(1, 4, || 1172 * MS)
        else { panic!("fixture did not prepare a sample"); };
        #[cfg(feature = "receive-burst-diagnostics")]
        let old_stage = {
            assert!(m.qualified_stage(9, 4, 1172 * MS).is_some());
            m.stage_scope_if_available().unwrap()
        };

        let pending = &m.handoff.deferred_output;
        // A starts, then B publishes and finishes before A. Both withdrawals
        // are live, but Clock cannot apply a partially published batch.
        pending.begin();
        pending.begin();
        pending.record(1200 * MS, true);
        pending.finish();
        assert!(!m.feedback_token_is_current(old));
        assert_eq!(m.feedback_timing(1, 4, || 1201 * MS).0, Timing::Unavailable);
        let unavailable = m.presentation_snapshot(|| 4, || 1201 * MS, 7, 0);
        assert!(unavailable.observation.is_none());
        assert_eq!(unavailable.scope.route, 4);
        #[cfg(feature = "receive-burst-diagnostics")]
        {
            assert!(m.stage_scope_if_available().is_none());
            assert!(m.output_timing_generation().is_none());
            assert!(m.qualified_stage(9, 4, 1201 * MS).is_none());
        }
        {
            let clock = m.clock.lock().unwrap();
            assert_eq!(clock.applied_output_change, 0);
            assert_eq!(clock.invalidated_at, None);
            assert_eq!(clock.latest.unwrap().local_time, 1170 * MS);
        }

        pending.record(1180 * MS, true);
        pending.finish();
        let closed = m.presentation_snapshot(|| 4, || 1202 * MS, 7, 0);
        assert_eq!(closed.scope.route, 6);
        assert!(closed.observation.is_none());
        assert_eq!(m.clock.lock().unwrap().invalidated_at, Some(1200 * MS));
        assert_eq!(m.feedback_timing(1, 4, || 1202 * MS).0, Timing::Withdraw(witness));
        #[cfg(feature = "receive-burst-diagnostics")]
        {
            let successor = old_stage.1 + 2;
            assert_eq!(m.stage_scope_if_available(), Some((old_stage.0, successor)));
            assert_eq!(m.output_timing_generation(), Some(successor));
            assert!(m.qualified_stage(9, 4, 1202 * MS).is_none());
        }
        assert!(clock_frame(&m, 1100, 1190).is_none());
        assert!(clock_frame(&m, 1100, 1210).is_some());
        assert_eq!(m.presentation_snapshot(|| 4, || 1212 * MS, 7, 0).scope, closed.scope);
        assert_eq!(m.handoff.generation.load(Acquire), old.generation);
    }

    #[test]
    fn output_reconcile_rechecks_after_concurrent_payload_write() {
        let m = output_change_fixture();
        m.defer_output_change(1180 * MS, true);
        let mut clock = m.clock.lock().unwrap();
        let token = m.handoff.token();
        let pending = &m.handoff.deferred_output;
        assert!(!m.apply_output_change_with(&mut clock, token, || {
            pending.begin();
            pending.record(1200 * MS, true);
        }));
        assert_eq!(clock.applied_output_change, 0);
        assert_eq!(clock.output_scope_revision, 0);
        assert_eq!(clock.invalidated_at, None);
        assert_eq!(clock.latest.unwrap().local_time, 1170 * MS);
        pending.finish();
        assert!(m.reconcile_output(&mut clock).is_some());
        assert_eq!(clock.applied_output_change, 2);
        assert_eq!(clock.output_scope_revision, 2);
        assert_eq!(clock.invalidated_at, Some(1200 * MS));
    }

    #[test]
    fn output_withdrawal_during_feedback_offer_cannot_advertise_the_old_sample() {
        let m = output_change_fixture();
        let (timing, token) = m.feedback_timing(1, 4, || {
            m.defer_output_change(1180 * MS, false);
            1180 * MS
        });
        assert_eq!(timing, Timing::Unavailable);
        assert!(!m.feedback_token_is_current(token));
        assert!(m.latest(4, 1181 * MS).is_none());
    }

    #[test]
    fn stale_output_drain_leaves_new_generation_marker_for_its_cutoff() {
        let m = output_change_fixture();
        let mut held = m.clock.lock().unwrap();
        let prior = m.reconcile_output(&mut held).unwrap();
        assert!(clock_frame(&m, 1100, 1178).is_none());
        m.defer_output_change(1180 * MS, true);
        m.defer_output_change(1180 * MS, true);
        assert!(clock_frame(&m, 1100, 1190).is_none());
        m.handoff.drain(&mut held, 4, 1200 * MS, prior);
        assert_eq!(held.latest.unwrap().local_time, 1170 * MS);
        assert!(m.handoff.available.load(Acquire));
        assert!(m.handoff.slots.iter().any(|slot| slot.lock().unwrap()
            .is_some_and(|held| held.frame.device.time_ns == 1190 * MS)));
        drop(held);

        // Application time is deliberately later than this valid event.
        let snapshot = m.presentation_snapshot(|| 4, || 1200 * MS, 7, 0);
        assert_eq!(snapshot.scope.route, 6);
        let reading = snapshot.observation.unwrap();
        assert_eq!(reading.event.id, 1190 * MS);
        assert_eq!(reading.reading.expires_at_ns, 1188 * MS + MAX_ANCHOR_AGE_NS);
        assert!(clock_frame(&m, 1100, 1181).is_none());
        let (Timing::Sample(_, receipt), _) = m.feedback_timing(1, 4, || 1201 * MS)
        else { panic!("new generation marker was lost"); };
        assert_eq!(u64::from_le_bytes(receipt[..8].try_into().unwrap()), 1190 * MS);
    }

    #[test]
    fn completed_output_move_cannot_follow_a_plain_overlapping_change_to_new_peer() {
        let m = output_change_fixture();
        m.defer_output_change(1180 * MS, true);
        let pending = &m.handoff.deferred_output;
        pending.begin();
        m.bind_feedback_link(2, 1190 * MS, true);
        m.reset_playback_route(5);
        assert!(m.presentation_snapshot(|| 5, || 1190 * MS, 7, 0).observation.is_none());
        {
            let clock = m.clock.lock().unwrap();
            assert_eq!(clock.applied_output_change, 0);
            assert_eq!(clock.applied_output_moves, 1);
            assert_eq!(clock.invalidated_at, None);
        }
        pending.record(1200 * MS, false);
        pending.finish();
        let snapshot = m.presentation_snapshot(|| 5, || 1201 * MS, 7, 0);
        assert_eq!(snapshot.scope.route, 5);
        assert!(snapshot.observation.is_none());
        assert_eq!(m.clock.lock().unwrap().invalidated_at, Some(1200 * MS));

        m.defer_output_change(1210 * MS, true);
        let moved = m.presentation_snapshot(|| 5, || 1211 * MS, 7, 0);
        assert_eq!(moved.scope.route, 6);
        assert_eq!(m.presentation_snapshot(|| 5, || 1212 * MS, 7, 0).scope, moved.scope);
    }

    #[test]
    fn equal_time_output_change_after_route_reset_is_new_and_old_moves_do_not_replay() {
        let m = output_change_fixture();
        let cutoff = 1180 * MS;
        m.defer_output_change(cutoff, true);
        m.reset_playback_route(5);
        assert_eq!(m.clock.lock().unwrap().invalidated_at, None);
        assert!(m.present(
            LocatedTag {
                cursor: 0, epoch: 0, route_epoch: 5,
                timing: CaptureTiming { time_ns: 1100 * MS, uncertainty_ns: MS },
            },
            DeviceFrameTime { frame_offset: 0, time_ns: cutoff, before_ns: 2 * MS, after_ns: 2 * MS},
            1182 * MS,
        ).is_some(), "existing structural reset permits the same hardware stamp");
        m.defer_output_change(cutoff, true);
        let snapshot = m.presentation_snapshot(|| 5, || 1182 * MS, 7, 0);
        assert_eq!(snapshot.scope.route, 7);
        assert!(snapshot.observation.is_none());
        assert_eq!(m.clock.lock().unwrap().invalidated_at, Some(cutoff));

        // A different peer reconstructs Clock. The cumulative request is
        // already accounted for and cannot reapply to the new evidence scope.
        m.defer_output_change(cutoff, true);
        m.bind_feedback_link(2, cutoff, true);
        m.reset_playback_route(6);
        let rebind = m.presentation_snapshot(|| 6, || 1183 * MS, 7, 0);
        assert_eq!(rebind.scope.route, 6);
        assert!(rebind.observation.is_none());
        assert_eq!(m.clock.lock().unwrap().invalidated_at, None);
    }

    #[test]
    fn scoped_feedback_fences_historical_clock_evidence_and_reopens_with_a_new_witness() {
        let m = Measurement::default();
        m.bind_feedback_link(1, 0, false);
        m.reset_playback_route(4);
        let probe = |us: [u64; 4]| {
            let stamps = us.map(|u| u * 1000);
            assert!(m.begin_exchange(0, stamps[0]));
            m.record_exchange(stamps);
        };
        probe([1_000_000, 1_039_000, 1_040_000, 1_041_000]);
        let tag = LocatedTag {
            cursor: 0,
            epoch: 0,
            route_epoch: 4,
            timing: CaptureTiming { time_ns: 920 * MS, uncertainty_ns: MS },
        };
        let frame = DeviceFrameTime { frame_offset: 0, time_ns: 990 * MS, before_ns: 2 * MS, after_ns: 2 * MS };
        m.present(tag, frame, 1041 * MS).unwrap();
        let old = m.latest(4, 1041 * MS).unwrap();
        let (Timing::Sample(first, offered), token) =
            m.feedback_timing(1, 4, || 1041 * MS)
        else { panic!("missing first publication"); };
        assert_eq!(u64::from_le_bytes(offered[..8].try_into().unwrap()), 990 * MS);
        assert_eq!(m.feedback_timing(1, 4, || old.expires_at_ns).0, Timing::Keep(first));

        // This rollback preserves the historical local observation, while
        // the publication lineage that advertised it is now retired.
        probe([1_041_000, 1_039_980, 1_040_010, 1_082_000]);
        assert_eq!(m.latest(4, 1085 * MS), Some(old));
        assert_eq!(m.feedback_timing(1, 4, || 1085 * MS).0, Timing::Withdraw(first));
        assert!(!m.feedback_token_is_current(token));
        assert_eq!(m.feedback_timing(1, 5, || 1085 * MS).0, Timing::Unavailable);
        probe([1_120_000, 1_120_100, 1_120_300, 1_123_000]);
        assert_eq!(m.feedback_timing(1, 4, || 1125 * MS).0, Timing::Withdraw(first));
        clock_frame(&m, 1178, 1250).unwrap();
        let (Timing::Sample(next, offered), _) = m.feedback_timing(1, 4, || 1252 * MS)
        else { panic!("missing post-conflict publication"); };
        assert!(next > first);
        assert_eq!(u64::from_le_bytes(offered[..8].try_into().unwrap()), 1250 * MS);
        m.output_moved_at(|| 1260 * MS);
        assert_eq!(m.feedback_timing(1, 4, || 1260 * MS).0, Timing::Withdraw(next));
    }

    #[test]
    fn scoped_feedback_reauth_and_source_boundaries_require_new_native_capture_evidence() {
        let m = Measurement::default();
        m.bind_feedback_link(1, 0, true);
        m.peer_support.store(true, Release);
        let original = receipt(1250, 1200, 49, 51);
        m.record_feedback_timing(1, Timing::Sample(1, original), 1270 * MS);
        let sample = |link, now| m.peer_presentation_snapshot(|| link, || now, 0, 0).observation;
        let old = sample(1, 1270 * MS).unwrap();
        assert_eq!(old.reading.expires_at_ns, 1249 * MS + MIRRORED_LIFETIME_NS);
        m.record_feedback_timing(1, Timing::Keep(1), 1500 * MS);
        assert_eq!(sample(1, 1500 * MS), Some(old));
        m.record_feedback_timing(1, Timing::Sample(1, original), 1600 * MS);
        assert_eq!(sample(1, 1600 * MS), Some(old));
        assert_eq!(sample(1, old.reading.expires_at_ns), None);

        m.bind_feedback_link(2, 1300 * MS, false);
        assert_eq!(sample(1, 1400 * MS), None);
        assert_eq!(sample(2, 1400 * MS), None);
        let ambiguous = receipt(1450, 1400, 49, 51);
        m.record_feedback_timing(1, Timing::Sample(2, ambiguous), 1470 * MS);
        m.record_feedback_timing(2, Timing::Sample(2, ambiguous), 1470 * MS);
        assert_eq!(sample(2, 1470 * MS), None);
        let fresh = receipt(1451, 1401, 49, 51);
        m.record_feedback_timing(2, Timing::Sample(2, fresh), 1471 * MS);
        let replacement = sample(2, 1471 * MS).unwrap();
        assert_eq!(replacement.event.source_time, 1401 * MS);
        assert_eq!(replacement.reading.expires_at_ns, 1450 * MS + MIRRORED_LIFETIME_NS);
        m.capture_after.store(1402 * MS, Release);
        m.clear_peer_receipt();
        m.record_feedback_timing(2, Timing::Keep(2), 1500 * MS);
        m.record_feedback_timing(2, Timing::Sample(2, fresh), 1501 * MS);
        assert_eq!(sample(2, 1501 * MS), None);
        m.record_feedback_timing(2, Timing::Sample(2, receipt(1453, 1403, 49, 51)), 1502 * MS);
        assert_eq!(sample(2, 1502 * MS).unwrap().event.source_time, 1403 * MS);
    }

    #[test]
    fn retained_local_history_keeps_its_pre_break_scope_until_original_expiry() {
        let m = Measurement::default();
        m.reset_playback_route(4);
        trip(&m, [1000, 1001, 1002, 1003]);
        assert!(clock_frame(&m, 1000, 1050).is_some());
        let snap = |now| m.presentation_snapshot(|| 4, || now * MS, 0, 0);
        let original = snap(1060);
        assert_eq!(original.observation.unwrap().reading.expires_at_ns, 2548 * MS);

        trip(&m, [1100, 1101, 1102, 1103]);
        trip(&m, [1200, 1301, 1302, 1203]);
        assert_eq!(snap(1210), original);
        assert_eq!(snap(2547), original);
        let expired = snap(2548);
        assert_eq!(expired.observation, None);
        assert_eq!(expired.scope.route, original.scope.route);
        assert_ne!(expired.scope.epoch, original.scope.epoch);
    }

    #[test]
    fn retained_peer_history_keeps_its_pre_break_scope_until_retired() {
        let m = Measurement::default();
        m.bind_feedback_link(1, 0, false);
        trip(&m, [1000, 1001, 1002, 1003]);
        m.record_feedback_timing(1, Timing::Sample(1, receipt(1050, 1000, 49, 51)), 1060 * MS);
        let snap = |now| m.peer_presentation_snapshot(|| 1, || now * MS, 0, 0);
        let original = snap(1060);
        assert!(original.observation.is_some());
        trip(&m, [1100, 1101, 1102, 1103]);
        trip(&m, [1200, 1301, 1302, 1203]);
        assert_eq!(snap(1210), original);
        m.record_feedback_timing(1, Timing::Keep(1), 1211 * MS);
        let retired = snap(1211);
        assert_eq!(retired.observation, None);
        assert_ne!(retired.scope, original.scope);
    }

    #[test]
    fn increasing_stamps_do_not_admit_old_captures_after_an_offset_step() {
        for next in [2400, 2600] {
            let m = Measurement::default();
            m.reset_playback_route(4);
            trip(&m, [1000, 2001, 2002, 1003]);
            trip(&m, [next, next + 1, next + 2, next + 3]);
            // At 2600 ms the old raw anchor has expired. All stamps increase.
            assert_eq!(m.clock.lock().unwrap().evidence_epoch, 1);
            trip(&m, [next + 350, next + 351, next + 352, next + 353]);
            let at = next + 470;
            // The old remote was 1000 ms ahead. Actual duration is 1070 ms.
            assert!(clock_frame(&m, at - 70, at).is_none());
            let at = next + 1200;
            let bounds = clock_frame(&m, at - 70, at).unwrap();
            assert!(bounds.lower_ns <= 70 * MS && bounds.upper_ns >= 70 * MS);
            assert_eq!(
                m.latest(4, (at + 2) * MS).unwrap().expires_at_ns,
                (at + 1498) * MS
            );
        }
    }

    #[test]
    fn detecting_a_clock_step_retires_ambiguous_events_in_both_directions() {
        for ambiguous in [true, false] {
            let m = Measurement::default();
            m.reset_playback_route(4);
            trip(&m, [1000, 1181, 1182, 1003]);
            let (capture, device, arrival, peer_stamp, peer_source) = if ambiguous {
                // A previously unseen 180 ms remote pause has completed.
                // At the old +180 ms offset this remote stamp maps to local
                // 2190 ms, consistent with the receipt's 65–75 ms interval.
                (2300, 2370, 2390, 2370, 2120)
            } else {
                (1140, 1030, 1065, 1210, 960)
            };
            let early = clock_frame(&m, capture, device).unwrap();
            if ambiguous {
                assert!(early.lower_ns > 240 * MS); // actual duration is 70 ms
            }
            m.record_receipt(&receipt(peer_stamp, peer_source, 65, 75), arrival * MS)
                .unwrap();
            let previous = m.latest(4, (device + 2) * MS).unwrap();
            let peer = m.latest_peer(arrival * MS).unwrap();
            if !ambiguous {
                // This old-segment exchange certifies both earlier events.
                trip(&m, [1100, 1281, 1282, 1103]);
            }
            trip(&m, [2400, 2401, 2402, 2403]);
            assert_eq!(m.clock.lock().unwrap().evidence_epoch, 1);
            assert_eq!(m.latest(4, 2403 * MS), (!ambiguous).then_some(previous));
            assert_eq!(m.latest_peer(2403 * MS), (!ambiguous).then_some(peer));
            trip(&m, [2750, 2751, 2752, 2753]);
            assert!(m.latest(4, previous.expires_at_ns).is_none());
            assert!(m.latest_peer(peer.expires_at_ns).is_none());
            m.rebind();
            assert_eq!(m.clock.lock().unwrap().evidence_epoch, 2);
            assert_eq!(m.epoch.load(Acquire), 1);
        }
    }

    #[test]
    fn a_broad_intermediate_probe_cannot_certify_an_ambiguous_reading() {
        let m = Measurement::default();
        m.reset_playback_route(4);
        trip(&m, [1000, 1071, 1072, 1003]);
        // A 70 ms pause has already occurred; the last narrow probe still
        // projects the old offset through the true 70 ms presentation.
        assert!(clock_frame(&m, 1200, 1270).unwrap().lower_ns > 130 * MS);
        trip(&m, [1300, 1371, 1372, 1372]); // includes both offsets
        assert_eq!(m.clock.lock().unwrap().evidence_epoch, 0);
        trip(&m, [1500, 1501, 1502, 1503]);
        assert_eq!(m.clock.lock().unwrap().evidence_epoch, 1);
        assert!(m.latest(4, 1503 * MS).is_none());
    }

    #[test]
    fn a_delayed_old_device_event_can_have_used_a_post_step_probe() {
        let m = Measurement::default();
        m.reset_playback_route(4);
        trip(&m, [1000, 1089, 1090, 1060]); // actual old offset +70 ms
        trip(&m, [1200, 1250, 1251, 1262]); // new actual offset 0, overlaps old bounds
        let tag = LocatedTag {
            cursor: 0,
            epoch: 0,
            route_epoch: 4,
            timing: CaptureTiming {
                time_ns: 970 * MS,
                uncertainty_ns: MS,
            },
        };
        let device = DeviceFrameTime {
            frame_offset: 0,
            time_ns: 970 * MS,
            before_ns: 2 * MS,
            after_ns: 2 * MS,
        };
        // Old capture at local 900 and old device event at 970. The later
        // ambiguous probe wrongly narrows this delayed report below 70 ms.
        assert!(m.present(tag, device, 1270 * MS).unwrap().upper_ns < 70 * MS);
        trip(&m, [1500, 1501, 1502, 1503]);
        assert!(m.latest(4, 1503 * MS).is_none());
    }

    #[test]
    fn disjoint_linked_offsets_are_detected_in_both_directions() {
        for (old, new) in [(20, 80), (80, 20)] {
            let m = Measurement::default();
            m.reset_playback_route(4);
            trip(&m, [1000, 1001 + old, 1002 + old, 1003]);
            for i in 1..=8 {
                let t = 1000 + i * 200;
                // Every raw measurement encompasses both 20 and 80 ms.
                trip(&m, [t, t + 85, t + 86, t + 71]);
            }
            assert_eq!(m.clock.lock().unwrap().evidence_epoch, 0);
            trip(&m, [2800, 2801 + new, 2802 + new, 2803]);
            assert_eq!(m.clock.lock().unwrap().evidence_epoch, 1);
            assert!(clock_frame(&m, 2900 + new - 70, 2900).is_none());
            trip(&m, [3150, 3151 + new, 3152 + new, 3153]);
            let recent = clock_frame(&m, 3300 + new - 70, 3300).unwrap();
            assert!(recent.lower_ns <= 70 * MS && recent.upper_ns >= 70 * MS);
        }
    }

    fn receipt(
        presentation_ms: u64,
        capture_ms: u64,
        lower_ms: u32,
        upper_ms: u32,
    ) -> [u8; RECEIPT_BYTES] {
        let mut bytes = [0; RECEIPT_BYTES];
        bytes[..8].copy_from_slice(&(presentation_ms * MS).to_le_bytes());
        bytes[8..16].copy_from_slice(&(capture_ms * MS).to_le_bytes());
        bytes[16..20].copy_from_slice(&(lower_ms * MS as u32).to_le_bytes());
        bytes[20..24].copy_from_slice(&(upper_ms * MS as u32).to_le_bytes());
        bytes
    }

    #[test]
    fn clock_discontinuity_retires_both_snapshot_scopes_before_rebind() {
        let clock = Measurement::default();
        let scopes = |now| {
            let rx = clock.presentation_snapshot(|| 4, || now, 7, 0);
            let tx = clock.peer_presentation_snapshot(|| 0, || now, 7, 0);
            assert_eq!(rx.scope.epoch, tx.scope.epoch);
            (rx, tx)
        };
        trip(&clock, [1000, 1181, 1182, 1003]);
        let old = scopes(1003 * MS).0.scope.epoch;
        let tag = LocatedTag {
            cursor: 0,
            timing: CaptureTiming {
                time_ns: 2300 * MS,
                uncertainty_ns: MS,
            },
            epoch: 0,
            route_epoch: 4,
        };
        let device = DeviceFrameTime {
            frame_offset: 0,
            time_ns: 2370 * MS,
            before_ns: 2 * MS,
            after_ns: 2 * MS,
        };
        clock.present(tag, device, 2372 * MS).unwrap();
        assert!(scopes(2372 * MS).0.observation.is_some());

        // The peer clock paused after the last probe. The new exchange
        // disproves the extrapolation carried by the previous snapshot.
        trip(&clock, [2400, 2401, 2402, 2403]);
        let (rx, tx) = scopes(2403 * MS);
        assert!(rx.observation.is_none() && tx.observation.is_none());
        assert_ne!(rx.scope.epoch, old);

        clock.rebind();
        let next = scopes(2410 * MS).0.scope.epoch;
        assert_ne!(next, old);
        assert_ne!(next, rx.scope.epoch);
    }

    #[test]
    fn snapshots_pair_original_stamps_and_preserve_scope_while_empty() {
        let receiver = Measurement::default();
        trip(&receiver, [1_000, 1_051, 1_052, 1_015]);
        let tag = LocatedTag {
            cursor: 0,
            timing: source(),
            epoch: 0,
            route_epoch: 4,
        };
        let device = DeviceFrameTime {
            frame_offset: 0,
            time_ns: 1_120 * MS,
            before_ns: MS,
            after_ns: MS,
        };
        let bounds = receiver.present(tag, device, 1_130 * MS).unwrap();
        let receiver_snapshot =
            |route, now| receiver.presentation_snapshot(|| route, || now, 17, 5_000 * MS);
        let rx = receiver_snapshot(4, 1_300 * MS);
        assert_eq!(
            rx.scope,
            LatencyScope {
                session: 17,
                epoch: 0,
                route: 4
            }
        );
        let observation = rx.observation.unwrap();
        assert_eq!(observation.reading.bounds, bounds);
        assert_eq!(observation.event.id, device.time_ns);
        assert_eq!(observation.event.source_time, source().time_ns);
        assert_eq!(
            observation.event.origin,
            LatencyOrigin::PresentedAt(6_120 * MS)
        );
        assert_eq!(
            observation.reading.expires_at_ns,
            6_119 * MS + MAX_ANCHOR_AGE_NS
        );
        assert_eq!(receiver_snapshot(4, 1_400 * MS), rx);
        assert_eq!(
            receiver_snapshot(4, device.time_ns + MAX_ANCHOR_AGE_NS).observation,
            None
        );

        let sender = Measurement::default();
        sender.peer_support.store(true, Release);
        let report = receiver.receipt(4, 1_400 * MS).unwrap();
        sender.record_receipt(&report, 1_400 * MS).unwrap();
        let sender_snapshot = || sender.peer_presentation_snapshot(|| 0, || 1_400 * MS, 23, 6_000 * MS);
        let tx = sender_snapshot();
        assert_eq!(
            tx.scope,
            LatencyScope {
                session: 23,
                epoch: 0,
                route: 0
            }
        );
        let mirrored = tx.observation.unwrap();
        assert_eq!(mirrored.event.id, observation.event.id);
        assert_eq!(mirrored.event.source_time, observation.event.source_time);
        assert_eq!(mirrored.reading.bounds, bounds);
        assert_eq!(
            mirrored.event.origin,
            LatencyOrigin::MappedEarliest(6_000 * MS + source().time_ns + bounds.lower_ns)
        );
        assert_eq!(sender_snapshot(), tx);

        // A reset becomes visible immediately, including the interval between
        // publishing the new cutoff and clearing the old receipt.
        sender.capture_after.store(source().time_ns, Release);
        assert_eq!(sender_snapshot().scope.route, source().time_ns);
        assert_eq!(sender_snapshot().observation, None);
        let next_route = receiver_snapshot(5, 1_400 * MS);
        assert_eq!(next_route.scope.route, 5);
        assert_eq!(next_route.observation, None);
        receiver.rebind();
        let rebound = receiver_snapshot(4, 1_400 * MS);
        assert_eq!(rebound.scope.epoch, 1);
        assert_eq!(rebound.observation, None);
    }

    #[test]
    fn mirrored_origin_can_predate_session_and_floors_only_at_boot() {
        let sender = Measurement::default();
        sender.peer_support.store(true, Release);
        sender
            .record_receipt(&receipt(130, 20, 0, 15), 100 * MS)
            .unwrap();
        let observation = |origin| {
            sender
                .peer_presentation_snapshot(|| 0, || 100 * MS, 8, origin)
                .observation
                .unwrap()
        };
        let before_session = observation(200 * MS);
        assert_eq!(
            before_session.event.origin,
            LatencyOrigin::MappedEarliest(120 * MS)
        );
        assert_eq!(
            before_session.reading.expires_at_ns,
            120 * MS + MIRRORED_LIFETIME_NS
        );
        let at_boot = observation(30 * MS);
        assert_eq!(at_boot.event.origin, LatencyOrigin::MappedEarliest(0));
        assert_eq!(at_boot.reading.expires_at_ns, MIRRORED_LIFETIME_NS - 50 * MS);
    }

    #[test]
    fn native_ingress_rounds_outward_and_requires_a_current_route() {
        let witness = CaptureOrigin::Since {
            before_ns: 18 * MS,
            route: NonZeroU64::new(7).unwrap(),
        };
        let timing = witness.resolve(7, 25 * MS + 1).unwrap();
        assert!(timing.time_ns - timing.uncertainty_ns <= 18 * MS);
        assert!(timing.time_ns + timing.uncertainty_ns >= 25 * MS + 1);
        // An old route may already have queued audio. Let it play without a tag.
        assert!(witness.resolve(8, 25 * MS).is_none());
        assert!(witness.resolve(0, 25 * MS).is_none());
        assert!(witness.resolve(7, 17 * MS).is_none());
        assert!(witness.resolve(7, 68 * MS + 1).is_none());
        assert!(witness.resolve(7, 68 * MS).is_some());
        // The midpoint is newer than cutoff, but part of the interval is older.
        assert!(!timing.supports_capture_after(19 * MS));
    }

    #[test]
    fn capture_slot_preserves_the_next_usable_observation() {
        let timed = |time_ns, uncertainty_ns| {
            CaptureOrigin::Timed(CaptureTiming {
                time_ns,
                uncertainty_ns,
            })
        };
        let cutoff = 100 * MS;
        assert!(timed(150 * MS, 50 * MS).fits_capture_slot(cutoff));
        assert!(!timed(160 * MS, 50 * MS + 1).fits_capture_slot(cutoff));
        let straddles_cutoff = timed(101 * MS, 5 * MS);
        assert!(!straddles_cutoff.fits_capture_slot(cutoff));
        assert!(straddles_cutoff.fits_capture_slot(95 * MS));
        let first = CaptureMark {
            cursor: 0,
            epoch: 1,
            origin: straddles_cutoff,
        };
        let next = CaptureMark {
            cursor: 960,
            origin: timed(111 * MS, 5 * MS),
            ..first
        };
        assert!(next.origin.fits_capture_slot(cutoff));
        assert!(next.can_replace(first, cutoff));
        assert!(!next.can_replace(first, 95 * MS));
    }

    #[test]
    fn native_sender_batch_keeps_one_marker_for_a_tick_and_spacing_matches_media() {
        let route = NonZeroU64::new(7).unwrap();
        let mark = |before_ns, cursor| CaptureMark {
            origin: CaptureOrigin::Since { before_ns, route },
            cursor,
            epoch: 1,
        };
        let first = mark(18 * MS, 0);
        let later = mark(218 * MS, 1_920);
        assert!(!mark(18 * MS, 960).can_replace(first, 0));
        assert!(!mark(217 * MS + 999_999, 960).can_replace(first, 0));
        assert!(later.can_replace(first, 0));
        assert_eq!(first.packet_offset(0, 960, 1, 0), Some(0));
        assert!(first.packet_offset(960, 960, 1, 0).is_none());
        assert_eq!(later.packet_offset(1_920, 960, 1, 0), Some(0));

        let media = CaptureMark {
            origin: CaptureOrigin::Timed(CaptureTiming {
                time_ns: 218 * MS,
                uncertainty_ns: 1_000,
            }),
            ..later
        };
        assert_eq!(later.can_replace(first, 0), media.can_replace(first, 0));
    }

    #[test]
    fn native_route_retirement_after_resolve_vetoes_tag_even_before_cutoff_moves() {
        let route = NonZeroU64::new(7).unwrap();
        let original = CaptureOrigin::Since {
            before_ns: 18 * MS,
            route,
        };
        let mut pending = Some(PendingTag {
            #[cfg(all(feature = "sender-stage-diagnostics", not(target_os = "android")))]
            stage: None,
            decoded_frame: 500,
            timing: original.resolve(7, 25 * MS).unwrap(),
            epoch: 1,
            native_route: original.native_route(),
        });
        assert!(PendingTag::for_packet(&mut pending, 0, 480, 1).is_none());
        let completed = PendingTag::for_packet(&mut pending, 480, 480, 1).unwrap();
        let cutoff = 17 * MS;
        assert!(completed.encode_current(7, cutoff).is_some());
        assert!(completed.encode_current(0, cutoff).is_none());
        assert!(completed.encode_current(8, cutoff).is_none());
        assert!(completed.encode_current(7, 19 * MS).is_none());
        assert!(PendingTag::for_packet(&mut pending, 480, 480, 1).is_none());
    }

    #[test]
    fn capture_slot_native_bound_is_not_a_completed_timestamp() {
        let slot = CaptureSlot::default();
        let cutoff = 16 * MS;
        let mark = CaptureMark {
            epoch: 2,
            cursor: 4,
            origin: CaptureOrigin::Since {
                before_ns: 18 * MS,
                route: NonZeroU64::new(7).unwrap(),
            },
        };
        slot.store(mark);
        let mark = slot.load().unwrap();
        assert!(matches!(mark.origin, CaptureOrigin::Since { .. }));
        assert_eq!(mark.packet_offset(usize::MAX - 7, 24, 2, cutoff), Some(12));
        assert!(mark.packet_offset(6, 16, 2, cutoff).is_none());
        assert!(mark.packet_offset(5, 16, 2, cutoff).is_none());
        assert!(mark.packet_offset(2, 16, 3, cutoff).is_none());
        assert!(mark.packet_offset(2, 16, 2, 20 * MS).is_none());
        let direct = CaptureTiming {
            time_ns: 20 * MS,
            uncertainty_ns: 1_000,
        };
        slot.store(CaptureMark {
            origin: CaptureOrigin::Timed(direct),
            ..mark
        });
        assert_eq!(
            slot.load().unwrap().origin.resolve(7, 22 * MS),
            Some(direct)
        );
    }

    #[test]
    fn rejected_local_refresh_keeps_the_original_finite_reading() {
        let clock = Measurement::default();
        trip(&clock, [1_000, 1_051, 1_052, 1_015]);
        let tag = LocatedTag {
            cursor: 0,
            timing: source(),
            epoch: 0,
            route_epoch: 64,
        };
        let valid = DeviceFrameTime {
            frame_offset: 0,
            time_ns: 1_120 * MS,
            before_ns: MS,
            after_ns: MS,
        };
        assert!(clock.present(tag, valid, 1_300 * MS).is_some());
        let original = clock.latest(64, 1_300 * MS).unwrap();
        let invalid = DeviceFrameTime {
            time_ns: 1_130 * MS,
            before_ns: 60 * MS,
            after_ns: 60 * MS,
            ..valid
        };
        assert!(clock.present(tag, invalid, 1_310 * MS).is_none());
        assert_eq!(clock.latest(64, 1_310 * MS), Some(original));
        assert_eq!(clock.latest(64, original.expires_at_ns), None);
        assert_eq!(clock.latest(65, 1_310 * MS), None);

        let newer = DeviceFrameTime {
            time_ns: 1_140 * MS,
            ..valid
        };
        assert!(clock.present(tag, newer, 1_320 * MS).is_some());
        assert_eq!(
            clock.latest(64, 1_320 * MS).unwrap().expires_at_ns,
            original.expires_at_ns + 20 * MS
        );
        clock.invalidate_at(|| 1320 * MS);
        assert_eq!(clock.latest(64, 1_320 * MS), None);
        assert!(clock.present(tag, valid, 1_320 * MS).is_none());
        assert_eq!(clock.latest(64, 1_320 * MS), None);
        clock.rebind();
        assert_eq!(clock.latest(64, 1_320 * MS), None);
        assert!(clock.present(tag, newer, 1_320 * MS).is_none());
    }

    #[test]
    fn rejected_peer_refresh_keeps_the_original_finite_reading() {
        let clock = Measurement::default();
        trip(&clock, [1_000, 1_051, 1_052, 1_015]);
        let first = receipt(1_300, 1_225, 19, 29);
        assert!(clock.record_receipt(&first, 1_400 * MS).is_some());
        let prior = clock.latest_peer(1_400 * MS).unwrap();
        assert!(clock
            .record_receipt(&receipt(1_350, 1_275, 29, 19), 1_450 * MS)
            .is_none());
        assert_eq!(clock.latest_peer(1_450 * MS), Some(prior));

        // The earlier reading still has time left, but this receipt is too old
        // to qualify based on either its presentation or its capture event.
        let expired = receipt(1_350, 1_000, 19, 29);
        assert!(clock.record_receipt(&expired, 2_550 * MS).is_none());
        assert_eq!(clock.latest_peer(2_550 * MS), Some(prior));
        assert_eq!(clock.latest_peer(prior.expires_at_ns), None);

        trip(&clock, [2_560, 2_611, 2_612, 2_575]);
        let second = receipt(1_350, 1_275, 19, 29);
        assert!(clock.record_receipt(&second, 2_600 * MS).is_some());
        let replacement = clock.latest_peer(2_600 * MS).unwrap();
        assert!(replacement.expires_at_ns > prior.expires_at_ns);
        assert!(clock.record_receipt(&first, 2_610 * MS).is_none());
        assert_eq!(clock.latest_peer(2_610 * MS), Some(replacement));
        clock.clear_peer_receipt();
        assert!(clock.record_receipt(&first, 2_610 * MS).is_none());
        assert!(clock.record_receipt(&second, 2_610 * MS).is_none());
        assert_eq!(clock.latest_peer(2_610 * MS), None);
        assert!(clock
            .record_receipt(&receipt(1_390, 1_320, 19, 29), 2_620 * MS)
            .is_some());
        clock.rebind();
        assert_eq!(clock.latest_peer(2_630 * MS), None);
    }

    #[test]
    fn receipt_uses_both_clock_witnesses_to_date_the_original_event() {
        let report = receipt(2_200, 2_130, 69, 71);
        for arrival in [3_590, 3_650, 3_697] {
            let clock = Measurement::default();
            trip(&clock, [3_490, 3_580, 3_581, 3_582]);
            // The reverse clock alone places presentation as early as 2108 ms.
            // The capture-side witness places it in 2199..2201 ms.
            assert_eq!(clock.record_receipt(&report, arrival * MS), Some(()));
            let reading = clock.latest_peer(arrival * MS).unwrap();
            assert_eq!(reading.bounds.lower_ns, 69 * MS);
            assert_eq!(reading.bounds.upper_ns, 71 * MS);
            assert_eq!(reading.expires_at_ns, 2_199 * MS + MIRRORED_LIFETIME_NS);
            assert_eq!(clock.latest_peer(3_699 * MS), None);
        }
        let clock = Measurement::default();
        trip(&clock, [3_490, 3_580, 3_581, 3_582]);
        assert_eq!(clock.record_receipt(&report, 3_699 * MS), None);
    }

    #[test]
    fn receipt_rejects_disjoint_and_future_clock_witnesses() {
        let clock = Measurement::default();
        trip(&clock, [1_000, 1_001, 1_002, 1_003]);
        let now = 1_250 * MS;
        assert!(clock
            .record_receipt(&receipt(1_200, 1_130, 69, 71), now)
            .is_some());
        let prior = clock.latest_peer(now).unwrap();
        for impossible in [
            receipt(1_210, 1_230, 35, 45), // Future on the capture clock.
            receipt(1_210, 1_135, 30, 40), // Source upper precedes reverse lower.
            receipt(1_210, 1_155, 70, 80), // Source lower follows reverse upper.
            receipt(1_210, 1_150, 12, 11), // Reversed duration bounds.
        ] {
            assert!(clock.record_receipt(&impossible, now).is_none());
            assert_eq!(clock.latest_peer(now), Some(prior));
        }
        let near_origin = Measurement::default();
        trip(&near_origin, [10, 512, 513, 14]);
        // The device center can map just before our clock's origin when the
        // reported latency was clipped to zero. Keep the signed event bounds.
        assert!(near_origin
            .record_receipt(&receipt(495, 10, 0, 30), 30 * MS)
            .is_some());
        assert!(near_origin.latest_peer(30 * MS).unwrap().expires_at_ns < MAX_ANCHOR_AGE_NS);
    }

    #[test]
    fn fresh_device_receipt_survives_asymmetric_clock_probe_loss() {
        let sender = Measurement::default();
        let receiver = Measurement::default();
        trip(&sender, [1_000, 1_052, 1_053, 1_008]);
        trip(&receiver, [2_570, 2_522, 2_523, 2_578]);
        let capture_time = 2_540 * MS;
        let actual_presentation_time = 2_560 * MS;
        let bounds = receiver
            .present(
                LocatedTag {
                    cursor: 0,
                    timing: CaptureTiming {
                        time_ns: capture_time,
                        uncertainty_ns: MS / 2,
                    },
                    epoch: 0,
                    route_epoch: 64,
                },
                DeviceFrameTime {
                    frame_offset: 0,
                    time_ns: 2_610 * MS,
                    before_ns: MS,
                    after_ns: MS,
                },
                2_640 * MS,
            )
            .unwrap();
        let delay = actual_presentation_time - capture_time;
        assert!(bounds.lower_ns > 0 && bounds.lower_ns <= delay);
        assert!(bounds.upper_ns >= delay);
        let report = receiver.receipt(64, 2_640 * MS).unwrap();
        let now = 2_590 * MS;
        assert!(sender.clock.lock().unwrap().offset_at(now, now).is_none());
        assert_eq!(sender.record_receipt(&report, now), Some(()));
        let reading = sender.latest_peer(now).unwrap();
        assert_eq!(reading.bounds, bounds);
        assert_eq!(
            reading.expires_at_ns,
            capture_time + bounds.lower_ns + MIRRORED_LIFETIME_NS
        );
        assert!(reading.expires_at_ns <= actual_presentation_time + MAX_ANCHOR_AGE_NS);
        assert!(sender
            .record_receipt(&report, reading.expires_at_ns - 1)
            .is_none());
        assert_eq!(sender.latest_peer(reading.expires_at_ns), None);

        sender.rebind();
        assert!(sender.record_receipt(&report, now).is_none());
    }

    #[test]
    fn receipt_without_reverse_probe_uses_conservative_zero_and_rejects_bad_anchors() {
        let clock = Measurement::default();
        trip(&clock, [1_000, 1_052, 1_053, 1_008]);
        let now = 2_590 * MS;
        let report = receipt(2_610, 2_560, 0, 15);
        assert_eq!(clock.record_receipt(&report, now), Some(()));
        assert_eq!(
            clock.latest_peer(now).unwrap().expires_at_ns,
            2_560 * MS - MAX_CAPTURE_UNCERTAINTY_NS + MIRRORED_LIFETIME_NS
        );
        assert!(clock
            .record_receipt(&receipt(2_611, 2_580, 20, 30), now)
            .is_none());

        clock.capture_after.store(2_561 * MS, Release);
        assert_eq!(clock.latest_peer(now), None);
        assert!(clock
            .record_receipt(&receipt(2_611, 2_560, 0, 15), now)
            .is_none());

        trip(&clock, [2_500, 2_502, 2_503, 2_510]);
        trip(&clock, [2_550, 2_601, 2_602, 2_560]);
        let (lower, upper) = clock.clock.lock().unwrap().offset_at(now, now).unwrap();
        assert!(lower > upper);
        assert!(clock
            .record_receipt(&receipt(2_611, 2_565, 0, 15), now)
            .is_none());
        assert_eq!(clock.latest_peer(now), None);
    }

    #[test]
    fn a_later_clock_reply_can_bound_the_original_presentation_until_its_own_expiry() {
        let clock = Measurement::default();
        trip(&clock, [1_000, 1_045, 1_046, 1_091]);
        let tag = LocatedTag {
            cursor: 0,
            timing: CaptureTiming {
                time_ns: 1_100 * MS,
                uncertainty_ns: 8 * MS,
            },
            epoch: 0,
            route_epoch: 4,
        };
        let device = DeviceFrameTime {
            frame_offset: 0,
            time_ns: 1_170 * MS,
            before_ns: 2 * MS,
            after_ns: 2 * MS,
        };
        assert!(clock.present(tag, device, 1_172 * MS).is_none());
        assert!(clock.latest(4, 1_172 * MS).is_none());
        trip(&clock, [1_220, 1_223, 1_224, 1_227]);
        let reading = clock.latest(4, 1_227 * MS).unwrap();
        assert!((reading.bounds.lower_ns..=reading.bounds.upper_ns).contains(&(70 * MS)));
        assert_eq!(reading.expires_at_ns, 2_668 * MS);
        assert!(clock.latest(4, 2_670 * MS).is_none());
        assert!(clock.latest(5, 1_227 * MS).is_none());
        assert_eq!(
            u64::from_le_bytes(
                clock.receipt(4, 1_227 * MS).unwrap()[..8]
                    .try_into()
                    .unwrap()
            ),
            device.time_ns
        );
    }

    #[test]
    fn replacing_output_retires_pending_frames_and_accepts_an_equal_new_stamp() {
        let clock = Measurement::default();
        let tag = LocatedTag {
            cursor: 0,
            timing: source(),
            epoch: 0,
            route_epoch: 4,
        };
        let device = DeviceFrameTime {
            frame_offset: 0,
            time_ns: 1_120 * MS,
            before_ns: MS,
            after_ns: MS,
        };
        assert!(clock.present(tag, device, 1_130 * MS).is_none());
        clock.reset_playback_route(5);
        trip(&clock, [1_000, 1_051, 1_052, 1_015]);
        assert!(clock.latest(4, 1_130 * MS).is_none());
        assert!(clock.present(tag, device, 1_130 * MS).is_none());
        assert!(clock
            .present(
                LocatedTag {
                    route_epoch: 5,
                    ..tag
                },
                device,
                1_130 * MS
            )
            .is_some());
        clock.reset_playback_route(6);
        assert!(clock.latest(5, 1_130 * MS).is_none());
        assert!(clock
            .present(
                LocatedTag {
                    route_epoch: 6,
                    ..tag
                },
                device,
                1_130 * MS
            )
            .is_some());
        assert!(clock
            .present(
                LocatedTag {
                    route_epoch: 5,
                    ..tag
                },
                DeviceFrameTime {
                    time_ns: 1_125 * MS,
                    ..device
                },
                1_130 * MS
            )
            .is_none());
        assert!(clock.latest(6, 1_130 * MS).is_some());
    }

    #[test]
    fn pending_frames_are_bounded_and_a_withdrawn_frame_cannot_reenter() {
        let clock = Measurement::default();
        let tag = LocatedTag {
            cursor: 0,
            timing: source(),
            epoch: 0,
            route_epoch: 4,
        };
        let device = |ms: u64| DeviceFrameTime {
            frame_offset: 0,
            time_ns: ms * MS,
            before_ns: MS,
            after_ns: MS,
        };
        for ms in [
            1105, 1101, 1101, 1110, 1109, 1107, 1106, 1103, 1104, 1102, 1108,
        ] {
            assert!(clock.present(tag, device(ms), 1130 * MS).is_none());
        }
        let mut retained: Vec<_> = clock
            .clock
            .lock()
            .unwrap()
            .pending
            .iter()
            .flatten()
            .map(|frame| frame.device.time_ns / MS)
            .collect();
        retained.sort_unstable();
        assert_eq!(retained, (1103..=1110).collect::<Vec<_>>());
        clock.invalidate_at(|| 1130 * MS);
        trip(&clock, [1000, 1051, 1052, 1015]);
        assert!(clock.latest(4, 1130 * MS).is_none());
        assert!(clock.present(tag, device(1110), 1130 * MS).is_none());
        assert!(clock.present(tag, device(1111), 1130 * MS).is_none());
        assert!(clock.present(tag, device(1131), 1133 * MS).is_none());
        assert!(clock.present(tag, device(1132), 1133 * MS).is_some());
    }

    #[test]
    fn asymmetric_stamps_bound_known_delay_and_expire() {
        let clock = Measurement::default();
        let tag = LocatedTag {
            cursor: 0,
            timing: source(),
            epoch: 0,
            route_epoch: 64,
        };
        let device = DeviceFrameTime {
            frame_offset: 0,
            time_ns: 1_120 * MS,
            before_ns: MS,
            after_ns: MS,
        };
        assert!(clock.present(tag, device, 1_300 * MS).is_none());
        trip(&clock, [1_000, 1_051, 1_052, 1_015]);
        let one = clock.latest(64, 1_300 * MS).unwrap().bounds;
        assert!(clock.present(tag, device, 1_300 * MS).is_none());
        assert!(one.lower_ns < 14 * MS && one.upper_ns > 27 * MS);
        trip(&clock, [1_200, 1_263, 1_264, 1_215]);
        let newer_tag = LocatedTag {
            timing: CaptureTiming {
                time_ns: tag.timing.time_ns + MS,
                ..tag.timing
            },
            ..tag
        };
        let newer_device = DeviceFrameTime {
            time_ns: device.time_ns + MS,
            ..device
        };
        let two = clock.present(newer_tag, newer_device, 1_300 * MS).unwrap();
        assert!(two.lower_ns < 25 * MS && two.upper_ns > 25 * MS);
        assert!(two.upper_ns - two.lower_ns < 6 * MS);
        assert_eq!(
            clock.latest(64, 1_300 * MS).map(|reading| reading.bounds),
            Some(two)
        );
        assert!(clock.latest(65, 1_300 * MS).is_none());
        assert!(clock.latest(64, 3_000 * MS).is_none());
        clock.rebind();
        assert!(!clock.peer_support.load(Acquire));
        assert!(clock.present(tag, device, 1_300 * MS).is_none());
    }

    #[test]
    fn fresh_presentations_survive_rolling_probe_windows_at_both_drift_limits() {
        for ppm in [-RELATIVE_DRIFT_PPM, 0, RELATIVE_DRIFT_PPM] {
            let clock = Measurement::default();
            let remote =
                |t: u64| (i128::from(50 * MS + t) + i128::from(t) * ppm / 1_000_000) as u64;
            for i in 0..240 {
                let sent = (1_000 + i * 350) * MS;
                let (outbound, inbound) = match i % 24 {
                    0..=5 => (29, 29),
                    6..=8 => (16, 20),
                    9..=11 => (4, 17),
                    12..=13 => (9, 3),
                    _ => (35, 37),
                };
                let rx = sent + outbound * MS;
                let tx = rx + MS;
                let received = tx + inbound * MS;
                assert!(clock.begin_exchange(0, sent));
                clock.record_exchange([sent, remote(rx), remote(tx), received]);

                let presented = received + 5 * MS;
                let captured = presented - 80 * MS;
                let tag = LocatedTag {
                    cursor: 0,
                    timing: CaptureTiming {
                        time_ns: remote(captured),
                        uncertainty_ns: 16 * MS,
                    },
                    epoch: 0,
                    route_epoch: 1,
                };
                let device = DeviceFrameTime {
                    frame_offset: 0,
                    time_ns: presented,
                    before_ns: 2 * MS,
                    after_ns: 2 * MS,
                };
                let bounds = clock
                    .present(tag, device, presented)
                    .expect("fresh timed frame");
                let delay = remote(presented) - remote(captured);
                assert!((bounds.lower_ns..=bounds.upper_ns).contains(&delay));
                let (lo, hi) = clock
                    .clock
                    .lock()
                    .unwrap()
                    .offset_at(presented - 2 * MS, presented + 2 * MS)
                    .unwrap();
                for time in [presented - 2 * MS, presented + 2 * MS] {
                    assert!((lo..=hi).contains(&(i128::from(remote(time)) - i128::from(time))));
                }
            }
        }
    }

    #[test]
    fn historical_offset_conflicts_retire_and_a_probe_pause_restarts_wide() {
        for shifted in [30, 70] {
            let clock = Measurement::default();
            let offset_at = |ms| clock.clock.lock().unwrap().offset_at(ms * MS, ms * MS);
            trip(&clock, [1_000, 1_050, 1_051, 1_001]);
            // The sharp probe leaves the raw window. The broad paths that follow
            // allow both the original offset and the later step on their own.
            for i in 1..=8 {
                let t = 1_000 + i * 350;
                trip(&clock, [t, t + 85, t + 86, t + 71]);
            }
            for i in 9..=15 {
                let t = 1_000 + i * 350;
                trip(&clock, [t, t + shifted, t + shifted + 1, t + 1]);
                let (lo, hi) = offset_at(t + 5).unwrap();
                if i == 9 {
                    assert!(
                        lo > hi,
                        "incompatible clock evidence must block measurements"
                    );
                } else if i == 15 {
                    assert!((lo..=hi).contains(&i128::from(shifted * MS)));
                    assert!(hi - lo < i128::from(MS));
                }
            }
            assert!(offset_at(30_000).is_none());
            trip(&clock, [30_000, 30_085, 30_086, 30_071]);
            let (lo, hi) = offset_at(30_075).unwrap();
            assert!(hi - lo >= i128::from(70 * MS));
            clock.rebind();
            assert!(offset_at(30_076).is_none());
        }
    }

    #[derive(Debug, PartialEq, Eq)]
    struct ClockProbeState {
        epoch: u64,
        sent: Option<u64>,
        latest_probe_send: u64,
        cursor: usize,
        exchanges: [Option<OffsetHistory>; EXCHANGES],
        peer_support: bool,
    }

    impl ClockProbeState {
        fn sample(measurement: &Measurement, clock: &Clock) -> Self {
            Self {
                epoch: clock.epoch,
                sent: clock.sent,
                latest_probe_send: clock.latest_probe_send,
                cursor: clock.cursor,
                exchanges: clock.exchanges,
                peer_support: measurement.peer_support.load(Acquire),
            }
        }
    }

    fn assert_reservation_skips_held_clock(
        measurement: &Measurement,
        reserve: impl FnOnce(&Measurement) -> bool + Send,
    ) {
        std::thread::scope(|scope| {
            let held = measurement.clock.lock().unwrap();
            let before = ClockProbeState::sample(measurement, &held);
            let (done, result) = std::sync::mpsc::sync_channel(1);
            scope.spawn(move || {
                let _ = done.send(reserve(measurement));
            });
            // The deadline guards a regression to a blocking reservation.
            // Release the clock even if the worker has not returned.
            let reserved = result.recv_timeout(std::time::Duration::from_secs(2));
            let after = ClockProbeState::sample(measurement, &held);
            drop(held);
            assert_eq!(reserved, Ok(false));
            assert_eq!(after, before);
        });
    }

    #[test]
    fn busy_standalone_clock_reservation_preserves_outstanding_exchange() {
        let measurement = Measurement::default();
        trip(&measurement, [100, 101, 102, 103]);
        assert!(measurement.begin_exchange(0, 450 * MS));
        let before = ClockProbeState::sample(&measurement, &measurement.clock.lock().unwrap());
        assert_reservation_skips_held_clock(&measurement, |m| m.begin_exchange(0, 451 * MS));
        measurement.record_exchange([451, 452, 453, 454].map(|t| t * MS));
        assert_eq!(
            ClockProbeState::sample(&measurement, &measurement.clock.lock().unwrap()),
            before,
        );
        measurement.record_exchange([450, 451, 452, 455].map(|t| t * MS));
        {
            let clock = measurement.clock.lock().unwrap();
            assert_eq!(clock.sent, None);
            assert_eq!(clock.latest_probe_send, 450 * MS);
            assert_eq!(clock.cursor, before.cursor + 1);
            assert_eq!(clock.exchanges[before.cursor].unwrap().probe.local_send, 450 * MS);
        }
        assert!(measurement.begin_exchange(0, 460 * MS));
        assert_eq!(measurement.clock.lock().unwrap().sent, Some(460 * MS));
    }

    #[test]
    fn busy_quiet_clock_reservation_preserves_eligible_checkpoint() {
        let measurement = Measurement::default();
        trip(&measurement, [100, 101, 102, 103]);
        assert!(measurement.peer_support.load(Acquire));
        assert!(measurement.clock.lock().unwrap().sent.is_none());
        assert_reservation_skips_held_clock(&measurement, |m| m.begin_quiet_exchange(0, 450 * MS));
        assert!(measurement.begin_quiet_exchange(0, 450 * MS));
        assert!(!measurement.begin_quiet_exchange(0, 451 * MS));
        measurement.record_exchange([450, 451, 452, 453].map(|t| t * MS));
        assert!(measurement.begin_quiet_exchange(0, 460 * MS));
        assert_eq!(measurement.clock.lock().unwrap().sent, Some(460 * MS));
    }

    #[test]
    fn quiet_clock_needs_a_recent_reply_and_falls_back_after_loss_or_rebind() {
        let clock = Measurement::default();
        assert!(!clock.begin_quiet_exchange(0, MS));
        trip(&clock, [100, 101, 102, 103]);
        assert!(!clock.begin_quiet_exchange(1, 450 * MS));
        assert!(clock.begin_quiet_exchange(0, 450 * MS));
        assert!(!clock.begin_quiet_exchange(0, 800 * MS));
        // An independent exchange supersedes the lost or delayed combined reply.
        assert!(clock.begin_exchange(0, 800 * MS));
        clock.record_exchange([450 * MS, 451 * MS, 452 * MS, 804 * MS]);
        assert!(!clock.begin_quiet_exchange(0, 805 * MS));
        clock.record_exchange([800 * MS, 801 * MS, 802 * MS, 803 * MS]);
        assert!(clock.begin_quiet_exchange(0, 1_150 * MS));
        clock.record_exchange([1_150 * MS, 1_151 * MS, 1_152 * MS, 1_153 * MS]);
        assert!(!clock.begin_quiet_exchange(0, 3_000 * MS));
        clock.rebind();
        assert!(!clock.begin_quiet_exchange(1, 3_100 * MS));
    }

    #[test]
    fn invalid_probe_cannot_enable_timed_packets() {
        let clock = Measurement::default();
        clock.record_exchange([10, 11, 12, 13]);
        assert!(!clock.peer_support.load(Acquire));
        assert!(clock.begin_exchange(0, 10));
        clock.record_exchange([10, 13, 12, 14]);
        assert!(!clock.peer_support.load(Acquire));
    }

    #[test]
    fn receipt_uses_the_original_device_event_time() {
        let clock = Measurement::default();
        trip(&clock, [1_000, 1_051, 1_052, 1_015]);
        trip(&clock, [1_200, 1_263, 1_264, 1_215]);
        let bytes = receipt(1_140, 1_065, 19, 29);
        assert!(clock.record_receipt(&bytes, 1_300 * MS).is_some());
        let reading = clock.latest_peer(1_300 * MS).unwrap();
        assert_eq!(
            reading.bounds,
            LatencyBounds {
                lower_ns: 19 * MS,
                upper_ns: 29 * MS
            }
        );
        assert!(clock.record_receipt(&bytes, 1_350 * MS).is_none());
        assert_eq!(clock.latest_peer(1_500 * MS), Some(reading));
        assert!(clock.latest_peer(2_590 * MS).is_none());
        clock.capture_after.store(1_100 * MS, Release);
        assert!(clock.latest_peer(1_300 * MS).is_none());
        clock.clear_peer_receipt();
        assert!(clock.record_receipt(&bytes, 1_300 * MS).is_none());
        assert!(clock.latest_peer(1_300 * MS).is_none());
        clock.rebind();
        assert!(clock.record_receipt(&bytes, 1_300 * MS).is_none());
    }

    #[test]
    fn pending_marker_crosses_variable_packet_boundary_once() {
        let mut mark = Some(PendingTag {
            #[cfg(all(feature = "sender-stage-diagnostics", not(target_os = "android")))]
            stage: None,
            decoded_frame: 712,
            timing: source(),
            epoch: 2,
            native_route: None,
        });
        assert!(PendingTag::for_packet(&mut mark, 0, 480, 2).is_none());
        let actual = PendingTag::for_packet(&mut mark, 480, 960, 2)
            .unwrap()
            .audio;
        assert_eq!(actual.frame, 232);
        assert_eq!(AudioTag::decode(&actual.encode().unwrap()), Some(actual));
        assert!(PendingTag::for_packet(&mut mark, 1440, 480, 2).is_none());
        let excessive = CaptureTiming {
            uncertainty_ns: u64::MAX,
            ..actual.timing
        };
        assert!(AudioTag {
            timing: excessive,
            ..actual
        }
        .encode()
        .is_none());
    }

    #[test]
    fn broad_complementary_exchanges_preserve_fresh_presentations() {
        for ppm in [-RELATIVE_DRIFT_PPM, 0, RELATIVE_DRIFT_PPM] {
            let clock = Measurement::default();
            clock.reset_playback_route(4);
            let remote = |t: u64| (i128::from(t + 50 * MS) + i128::from(t) * ppm / 1_000_000) as u64;
            for i in 0..16 {
                let sent = (1_000 + i * 350) * MS;
                let arrived = sent + if i % 2 == 0 { 5 * MS } else { 115 * MS };
                let returned = sent + 120 * MS;
                assert!(clock.begin_exchange(0, sent));
                clock.record_exchange([sent, remote(arrived), remote(arrived), returned]);

                let presented = returned + 5 * MS;
                let tag = LocatedTag {
                    cursor: 0,
                    timing: CaptureTiming { time_ns: remote(presented - 80 * MS), uncertainty_ns: MS },
                    epoch: 0,
                    route_epoch: 4,
                };
                let frame = DeviceFrameTime { frame_offset: 0, time_ns: presented, before_ns: MS, after_ns: MS };
                let reading = clock.present(tag, frame, presented);
                if i == 0 {
                    assert!(reading.is_none(), "one broad exchange cannot qualify the frame");
                } else {
                    let bounds = reading.expect("complementary fresh clock evidence");
                    assert!((bounds.lower_ns..=bounds.upper_ns).contains(&(80 * MS)));
                    assert!(bounds.upper_ns - bounds.lower_ns < 20 * MS);
                    assert_eq!(clock.latest(4, presented).unwrap().expires_at_ns, presented - MS + MAX_ANCHOR_AGE_NS);
                }
            }
        }
    }

    #[test]
    fn broad_uninformative_exchanges_do_not_fabricate_or_extend_readings() {
        let clock = Measurement::default();
        clock.reset_playback_route(4);
        for i in 0..8 {
            let sent = 1_000 + i * 350;
            trip(&clock, [sent, sent + 55, sent + 55, sent + 120]);
            let presented = sent + 125;
            assert!(clock_frame(&clock, presented - 30, presented).is_none());
            assert!(clock.latest(4, (presented + 2) * MS).is_none());
        }
        trip(&clock, [3_800, 3_965, 3_965, 3_920]);
        let presented = 3_925;
        let bounds = clock_frame(&clock, presented - 30, presented).expect("now bounded");
        assert!((bounds.lower_ns..=bounds.upper_ns).contains(&(80 * MS)));
        let reading = clock.latest(4, (presented + 2) * MS).unwrap();
        assert!(clock.latest(4, reading.expires_at_ns).is_none());
    }

    #[test]
    fn broad_exchanges_cannot_extend_a_narrow_anchor_across_a_hidden_step() {
        let clock = Measurement::default();
        clock.reset_playback_route(4);
        trip(&clock, [1_000, 1_051, 1_051, 1_002]);
        assert!(clock_frame(&clock, 1_000, 1_030).is_some());
        // After the peer clock offset moves from +50 to -50 ms, each broad
        // exchange supports either offset. The original anchor must age out.
        for i in 1..=12 {
            let sent = 1_000 + i * 350;
            trip(&clock, [sent, sent + 65, sent + 65, sent + 120]);
            let at = sent + 125;
            let result = clock_frame(&clock, at - 130, at);
            if i >= 5 {
                assert!(result.is_none(), "an expired narrow anchor cannot certify this frame");
            }
            if i == 12 {
                assert!(clock.latest(4, (at + 2) * MS).is_none());
            }
        }
    }

    #[test]
    fn broad_exchanges_leave_short_calibration_continuous() {
        let clock = Measurement::default();
        clock.reset_playback_route(4);
        trip(&clock, [1_000, 1_051, 1_051, 1_002]);
        for i in 1..=16 {
            let sent = 1_000 + i * 350;
            let outbound = if i % 2 == 0 { 70 } else { 110 };
            let remote = sent + outbound + 50;
            trip(&clock, [sent, remote, remote, sent + outbound + 10]);
            let at = (sent + outbound + 15) * MS;
            let tag = LocatedTag {
                cursor: 0,
                timing: CaptureTiming { time_ns: at - 30 * MS, uncertainty_ns: 8 * MS },
                epoch: 0,
                route_epoch: 4,
            };
            let frame = DeviceFrameTime { frame_offset: 0, time_ns: at, before_ns: 8 * MS, after_ns: 8 * MS };
            let bounds = clock.present(tag, frame, at).expect("short-anchor chain remains usable");
            assert!((bounds.lower_ns..=bounds.upper_ns).contains(&(80 * MS)));
        }
    }

    #[test]
    fn broad_exchange_between_post_step_short_probes_allows_recovery() {
        let clock = Measurement::default();
        clock.reset_playback_route(4);
        trip(&clock, [1_000, 1_051, 1_051, 1_002]);
        assert!(clock_frame(&clock, 1_000, 1_030).is_some());
        // The new +150 ms clock contradicts the original +50 ms anchor.
        trip(&clock, [1_350, 1_501, 1_501, 1_352]);
        assert!(clock.latest(4, 1_353 * MS).is_none());
        trip(&clock, [1_700, 1_960, 1_960, 1_820]);
        assert!(clock.latest(4, 1_821 * MS).is_none());
        trip(&clock, [2_050, 2_201, 2_201, 2_052]);
        assert!(clock_frame(&clock, 1_000, 1_030).is_none());
        let bounds = clock_frame(&clock, 2_320, 2_250).expect("two post-step short anchors recover");
        assert!((bounds.lower_ns..=bounds.upper_ns).contains(&(80 * MS)));
    }
    #[test]
    fn asymmetric_hardware_endpoints_keep_distinct_ids_and_original_deadlines() {
        const PAD: u64 = 2_020_834;
        let lower = 1_000 * MS - PAD;
        let upper = 1_050 * MS + PAD;
        let receiver = Measurement::default();
        receiver.bind_feedback_link(1, 0, false);
        receiver.reset_playback_route(4);
        trip(&receiver, [950, 951, 951, 952]);
        let sender = Measurement::default();
        sender.bind_feedback_link(1, 0, false);
        trip(&sender, [950, 951, 951, 952]);

        for (t, capture) in [(1_001, 916), (1_049, 1_029)] {
            let time_ns = t * MS;
            let device = DeviceFrameTime {
                frame_offset: 0, time_ns, before_ns: time_ns - lower, after_ns: upper - time_ns,
            };
            let tag = LocatedTag { cursor: 0, route_epoch: 4, epoch: 0,
                timing: CaptureTiming { time_ns: capture * MS, uncertainty_ns: MS } };
            let now = 1_055 * MS;
            let bounds = receiver.present(tag, device, now).expect("bounded interior");
            assert!((upper - lower..=100 * MS).contains(&(bounds.upper_ns - bounds.lower_ns))
                    || (capture == 1_029 && bounds.lower_ns == 0));
            assert!(bounds.lower_ns <= lower.saturating_sub(capture * MS));
            assert!(bounds.upper_ns >= upper - capture * MS);
            let rx = receiver.presentation_snapshot(|| 4, || now, 1, 0).observation.unwrap();
            assert_eq!(rx.event.id, time_ns);
            assert_eq!(rx.reading.expires_at_ns, lower + MAX_ANCHOR_AGE_NS);
            assert_eq!(receiver.latest(4, rx.reading.expires_at_ns - 1), Some(rx.reading));
            assert_eq!(receiver.latest(4, rx.reading.expires_at_ns), None);

            let (sample, _) = receiver.feedback_timing(1, 4, || now);
            let mut wire = [0; crate::feedback_wire::SAMPLE_BYTES];
            let bytes = sample.encode([0; 4], &mut wire);
            assert_eq!(bytes.len(), 45);
            let parsed = Timing::decode(bytes).unwrap();
            let Timing::Sample(_, receipt) = parsed else { panic!("missing event"); };
            assert_eq!(u32::from_le_bytes(receipt[24..28].try_into().unwrap()) as u64, time_ns - lower);
            assert_eq!(u32::from_le_bytes(receipt[28..32].try_into().unwrap()) as u64, upper - time_ns);
            sender.record_feedback_timing(1, parsed, now);
            let peer_at = |at| sender.peer_presentation_snapshot(|| 1, || at, 2, 0).observation;
            let peer = peer_at(now).unwrap();
            assert_eq!((peer.event.id, peer.event.source_time), (time_ns, capture * MS));
            assert_eq!(peer.reading.bounds, bounds);
            let LatencyOrigin::MappedEarliest(earliest) = peer.event.origin else { panic!("missing mapped origin"); };
            assert!(earliest <= lower);
            assert_eq!(peer.reading.expires_at_ns, earliest + MIRRORED_LIFETIME_NS);
            sender.record_feedback_timing(1, parsed, now + 5 * MS);
            assert_eq!(peer_at(peer.reading.expires_at_ns - 1), Some(peer));
            assert_eq!(peer_at(peer.reading.expires_at_ns), None);
        }
    }

    #[test]
    fn envelope_rejects_imprecise_withdrawn_and_impossible_samples() {
        let receiver = Measurement::default();
        receiver.reset_playback_route(4);
        trip(&receiver, [950, 951, 951, 952]);
        let tag = LocatedTag { cursor: 0, route_epoch: 4, epoch: 0,
            timing: CaptureTiming { time_ns: 950 * MS, uncertainty_ns: MS } };
        let device = DeviceFrameTime {
            frame_offset: 0, time_ns: 1_025 * MS, before_ns: 25 * MS, after_ns: 25 * MS,
        };
        assert!(receiver.present(tag, DeviceFrameTime { after_ns: 75 * MS, ..device }, 1_060 * MS).is_none());
        assert!(receiver.latest(4, 1_060 * MS).is_none());
        receiver.invalidate_at(|| 1_001 * MS);
        assert!(receiver.present(tag, device, 1_060 * MS).is_none());

        let sender = Measurement::default();
        sender.bind_feedback_link(1, 0, false);
        trip(&sender, [950, 951, 951, 952]);
        sender.record_feedback_timing(1, Timing::Sample(3, receipt(1000, 950, 48, 52)), 1_060 * MS);
        let first = sender.peer_presentation_snapshot(|| 1, || 1_060 * MS, 2, 0);
        assert!(first.observation.is_some());
        for (before, after) in [(2 * MS, 3 * MS), (101 * MS, 0), (0, 101 * MS)] {
            let mut invalid = receipt(1010, 960, 48, 52);
            invalid[24..28].copy_from_slice(&(before as u32).to_le_bytes());
            invalid[28..32].copy_from_slice(&(after as u32).to_le_bytes());
            sender.record_feedback_timing(1, Timing::Sample(4, invalid), 1_065 * MS);
            assert_eq!(sender.peer_presentation_snapshot(|| 1, || 1_065 * MS, 2, 0), first);
        }
    }

    #[test]
    fn an_early_envelope_endpoint_cannot_admit_a_future_nominal_event() {
        for reverse in [false, true] {
            let sender = Measurement::default();
            sender.bind_feedback_link(1, 0, false);
            if reverse {
                trip(&sender, [950, 951, 951, 952]);
            } else {
                sender.peer_support.store(true, Release);
            }
            sender.record_feedback_timing(1, Timing::Sample(3, receipt(1000, 950, 48, 52)), 1_060 * MS);
            let snap = || sender.peer_presentation_snapshot(|| 1, || 1_060 * MS, 2, 0);
            let first = snap();
            assert!(first.observation.is_some());
            let mut future = receipt(1_100, 1_000, 47, 103);
            future[24..28].copy_from_slice(&(50 * MS as u32).to_le_bytes());
            sender.record_feedback_timing(1, Timing::Sample(4, future), 1_060 * MS);
            assert_eq!(snap(), first);

            if reverse {
                // Capture alone permits the center. The independent offset
                // still puts the claimed nominal coordinate after receipt.
                let mut future = receipt(1_100, 970, 38, 105);
                future[24..28].copy_from_slice(&(50 * MS as u32).to_le_bytes());
                sender.record_feedback_timing(1, Timing::Sample(4, future), 1_060 * MS);
                assert_eq!(snap(), first);
            }

            // The nominal is in the past though the latest credible endpoint
            // extends beyond receipt. Clamp the endpoint, not the center evidence.
            let mut live = receipt(1_050, 990, 49, 93);
            live[24..28].copy_from_slice(&(10 * MS as u32).to_le_bytes());
            live[28..32].copy_from_slice(&(30 * MS as u32).to_le_bytes());
            sender.record_feedback_timing(1, Timing::Sample(4, live), 1_060 * MS);
            assert_eq!(snap().observation.unwrap().event.id, 1_050 * MS);
        }
    }

    #[test]
    fn mirrored_expiry_precedes_the_receiver_deadline_at_both_drift_limits() {
        let scale = 1_000_000_i128;
        for slope in [scale - RELATIVE_DRIFT_PPM, scale + RELATIVE_DRIFT_PPM] {
            // Remote clock is an exactly affine function of local time.
            let remote = |local: u64| (i128::from(local) * slope / scale) as u64;
            let sender = Measurement::default();
            sender.bind_feedback_link(1, 0, false);
            let start = 2_000 * MS;
            assert!(sender.begin_exchange(0, start));
            sender.record_exchange([start, remote(start + MS), remote(start + MS), start + 2 * MS]);
            let truth_lower = 2_100 * MS;
            let truth_upper = truth_lower + 50 * MS;
            let t = remote(truth_lower + 49 * MS);
            let mut sample = receipt(0, 2_075, 22, 78);
            sample[..8].copy_from_slice(&t.to_le_bytes());
            sample[24..28].copy_from_slice(&u32::try_from(t - remote(truth_lower)).unwrap().to_le_bytes());
            sample[28..].copy_from_slice(&u32::try_from(remote(truth_upper) - t).unwrap().to_le_bytes());
            sender.record_feedback_timing(1, Timing::Sample(1, sample), 2_160 * MS);
            let peer_at = |at| sender.peer_presentation_snapshot(|| 1, || at, 1, 0).observation;
            let p = peer_at(2_160 * MS).unwrap();
            let LatencyOrigin::MappedEarliest(earliest) = p.event.origin else { unreachable!() };
            assert!(earliest <= truth_lower);
            assert!(remote(p.reading.expires_at_ns) <= remote(truth_lower) + MAX_ANCHOR_AGE_NS);
            assert_eq!(peer_at(p.reading.expires_at_ns - 1), Some(p));
            assert!(peer_at(p.reading.expires_at_ns).is_none());
        }
    }

}

#[cfg(test)]
#[path = "latency/aaudio_coverage.rs"]
mod aaudio_coverage;
