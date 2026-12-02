#[cfg(test)]
#[path = "capture_handoff/stationary_tests.rs"]
mod stationary_tests;
#[path = "capture_handoff/stationary.rs"]
mod stationary;
#[path = "capture_handoff/align.rs"]
mod align;
#[path = "capture_handoff/exact.rs"]
mod exact;
use airbridge_core::{
    CaptureDetailSnapshot, CaptureGrantSummary, CaptureProvenance, CaptureTiming, CHANNELS,
    PACKET_FRAMES, SAMPLE_RATE,
};
use std::collections::VecDeque;

#[cfg(test)]
fn fixture_provenance(samples: &[i16]) -> CaptureProvenance {
    // DSP fixtures carry shape only, never an authenticated destination grant.
    CaptureProvenance::mix(samples.len() / CHANNELS, Vec::new())
}

// A full history covers the native monitor and program tap clock uncertainty.
// Limit metadata independently when a provider delivers many tiny fragments.
const HISTORY: usize = SAMPLE_RATE as usize * 160 / 1000;
const MAX_BLOCKS: usize = 256;
const DETAIL_SLOTS: usize = 12;
const WINDOW: usize = SAMPLE_RATE as usize / 100;
const MAX_MATCHES: usize = 24;
const FRAME_NS: u64 = 1_000_000_000u64.div_ceil(SAMPLE_RATE as u64);
fn frame_ns(frames: usize) -> u64 {
    ((frames as u128 * 1_000_000_000) / u128::from(SAMPLE_RATE)) as u64
}
fn bounds(stamp: Option<CaptureTiming>, now: u64) -> Option<(u64, u64)> {
    let s = stamp?;
    if s.time_ns == 0
        || s.uncertainty_ns > 250_000_000
        || now.saturating_sub(s.time_ns) > 250_000_000
    {
        return None;
    }
    let lower = s.time_ns.saturating_sub(s.uncertainty_ns);
    let upper = s.time_ns.checked_add(s.uncertainty_ns)?.min(now);
    (lower <= upper).then_some((lower, upper))
}

// A timestamp describes the first frame in a native write. Keep that original
// origin even if the rolling window or a partial encoder write trims its front.
struct Block {
    start: u64,
    end: u64,
    stamp: Option<CaptureTiming>,
    observed_ns: u64,
}

impl Block {
    // A timestamp comes from libpulse at the first observed position of this
    // native write. As the position advances beyond that observation, both its
    // nominal time and its possible projection error grow by up to the elapsed
    // frame duration. Its lower bound therefore need not advance at all.
    fn capture_bounds(&self, frame: u64, now: u64) -> Option<(u64, u64)> {
        let native = self.stamp?;
        let observed = now.min(self.observed_ns);
        if native.time_ns > observed.saturating_add(FRAME_NS)
            || now.saturating_sub(native.time_ns) > 250_000_000
        {
            return None;
        }
        bounds(self.stamp_at(frame), observed)
    }

    fn stamp_at(&self, frame: u64) -> Option<CaptureTiming> {
        let mut stamp = self.stamp?;
        let delta = frame_ns(usize::try_from(frame.checked_sub(self.start)?).ok()?);
        stamp.time_ns = stamp.time_ns.checked_add(delta)?;
        stamp.uncertainty_ns = stamp.uncertainty_ns.checked_add(delta)?;
        Some(stamp)
    }
}

// Grant authority is never evicted while its PCM remains. Optional exact detail
// has a separate fixed budget; losing it cannot manufacture a new acquisition.
// Keep the handle ring separate so a one-byte handle does not pad every grant.
#[derive(Default)]
struct HistoryProvenance {
    grants: VecDeque<CaptureGrantSummary>,
    handles: VecDeque<u8>,
    details: [Option<CaptureDetailSnapshot>; DETAIL_SLOTS],
}

impl HistoryProvenance {
    fn reserve(&mut self) {
        self.grants.reserve_exact(MAX_BLOCKS);
        self.handles.reserve_exact(MAX_BLOCKS);
    }

    fn push(&mut self, provenance: &CaptureProvenance) {
        let handle = self
            .details
            .iter()
            .position(Option::is_none)
            .and_then(|index| {
                let detail = provenance.snapshot_single_detail()?;
                self.details[index] = Some(detail);
                Some(index as u8 + 1)
            })
            .unwrap_or(0);
        self.grants.push_back(provenance.grant_summary());
        self.handles.push_back(handle);
    }

    fn pop_front(&mut self) {
        self.grants.pop_front().expect("a timing block owns its original grant");
        let handle = self.handles.pop_front().expect("a timing block owns its detail handle");
        if handle != 0 {
            self.details[usize::from(handle - 1)] = None;
        }
    }

    fn clear(&mut self) {
        self.grants.clear();
        self.handles.clear();
        self.details.fill(None);
    }

    fn front(&self, offset: Option<usize>, frames: usize) -> CaptureProvenance {
        let grant = *self.grants.front().expect("retained PCM owns its original grant");
        let handle = *self.handles.front().expect("retained PCM owns its detail handle");
        let exact = handle.checked_sub(1)
            .and_then(|index| self.details[usize::from(index)])
            .map(CaptureProvenance::from_single_detail)
            .and_then(|provenance| provenance.slice_frames(offset?, frames));
        // A zero handle is sticky for this block, including after a slot is
        // freed. Publication must never attempt to reacquire missing detail.
        exact.unwrap_or_else(|| CaptureProvenance::from_grant_summary(frames, grant))
    }

    #[cfg(test)]
    fn heap_bytes(&self) -> usize {
        self.grants.capacity() * std::mem::size_of::<CaptureGrantSummary>()
            + self.handles.capacity() * std::mem::size_of::<u8>()
    }
}

// All detail storage is inline and opaque snapshots own no heap allocation.
// Runtime accounting also checks the actual deque capacities after allocation.
const _: () = assert!(
    2 * (std::mem::size_of::<HistoryProvenance>()
        + MAX_BLOCKS * (std::mem::size_of::<CaptureGrantSummary>() + std::mem::size_of::<u8>()))
        <= 16 * 1024
);

#[derive(Default)]
struct History {
    samples: VecDeque<[i16; CHANNELS]>,
    blocks: VecDeque<Block>,
    received: u64,
    epoch: u64,
    provenance: HistoryProvenance,
}

impl History {
    fn len(&self) -> usize {
        self.samples.len()
    }

    fn base_frame(&self) -> u64 {
        self.received - self.len() as u64
    }

    fn sample(&self, index: usize) -> [i16; CHANNELS] {
        self.samples[index]
    }

    fn stamp_at(&self, index: usize) -> Option<CaptureTiming> {
        if index >= self.len() {
            return None;
        }
        let frame = self.base_frame() + index as u64;
        let i = self.blocks.partition_point(|block| block.end <= frame);
        self.blocks[i].stamp_at(frame)
    }

    // Local half-open spans and the stamp of the first retained sample in each.
    fn spans(&self) -> impl DoubleEndedIterator<Item = (usize, usize, Option<CaptureTiming>)> + '_ {
        let base = self.base_frame();
        self.blocks.iter().map(move |block| {
            let start = block.start.max(base);
            (
                (start - base) as usize,
                (block.end - base) as usize,
                block.stamp_at(start),
            )
        })
    }

    fn capture_bounds(&self, index: usize, now: u64) -> Option<(u64, u64)> {
        self.bounds_iter(index..index + 1, now).next()?
    }
    fn bounds_iter(
        &self,
        range: std::ops::Range<usize>,
        now: u64,
    ) -> impl DoubleEndedIterator<Item = Option<(u64, u64)>> + '_ {
        let first = self.base_frame() + range.start as u64;
        let end = self.base_frame() + range.end as u64;
        self.blocks.iter().flat_map(move |b| {
            (first.max(b.start)..end.min(b.end)).map(move |i| b.capture_bounds(i, now))
        })
    }

    fn clear(&mut self) {
        self.samples.clear();
        self.blocks.clear();
        self.provenance.clear();
        self.epoch = self.epoch.wrapping_add(1);
    }

    fn discard(&mut self, count: usize) {
        self.samples.drain(..count);
        let base = self.base_frame();
        while self.blocks.front().is_some_and(|block| block.end <= base) {
            self.blocks.pop_front();
            self.provenance.pop_front();
        }
    }

    fn push(&mut self, pcm: &[i16], stamp: Option<CaptureTiming>, provenance: &CaptureProvenance) {
        let count = pcm.len() / CHANNELS;
        if count == 0 {
            return;
        }
        if let (Some(old), Some(new)) = (self.tail_stamp(), stamp) {
            let expected = old.time_ns.saturating_add(FRAME_NS);
            let tolerance = old
                .uncertainty_ns
                .saturating_add(new.uncertainty_ns)
                .saturating_add(FRAME_NS);
            if expected.abs_diff(new.time_ns) > tolerance {
                self.clear();
            }
        }
        // Allocate once, lazily. Reset and trim leave both allocations in place.
        if self.samples.capacity() == 0 {
            self.samples.reserve_exact(HISTORY);
            self.blocks.reserve_exact(MAX_BLOCKS);
            self.provenance.reserve();
        }
        let keep = count.min(HISTORY);
        self.discard(self.len().saturating_sub(HISTORY - keep));
        if self.blocks.len() == MAX_BLOCKS {
            let count = self.blocks[0].end - self.base_frame();
            self.discard(count as usize);
        }
        let start = self.received;
        self.received += count as u64;
        self.provenance.push(provenance);
        self.blocks.push_back(Block {
            start,
            end: self.received,
            stamp,
            observed_ns: airbridge_core::monotonic_ns(),
        });
        let retained = &pcm[(count - keep) * CHANNELS..count * CHANNELS];
        self.samples
            .extend(retained.chunks_exact(CHANNELS).map(|lr| [lr[0], lr[1]]));
    }

    fn tail_stamp(&self) -> Option<CaptureTiming> {
        self.blocks.back()?.stamp_at(self.received - 1)
    }

    fn quiet(&self, range: std::ops::Range<usize>) -> bool {
        self.samples
            .range(range)
            .all(|lr| lr.iter().all(|s| s.unsigned_abs() <= 1))
    }

    fn quiet_tail(&self, n: usize) -> bool {
        self.len() >= n && self.quiet(self.len() - n..self.len())
    }
}
#[derive(Default)]
pub(super) struct CaptureHandoff {
    sent: History,
    isolated: History,
    probe: Option<(u64, u64, u64)>,
    pending_direct: Option<usize>,
    challenge: Option<exact::Challenge>,
    committed: bool,
}
impl CaptureHandoff {
    #[cfg(test)]
    pub(super) fn history_lengths(&self) -> (usize, usize) {
        (self.sent.len(), self.isolated.len())
    }

    pub(super) fn record_sent(
        &mut self,
        samples: &[i16],
        stamp: Option<CaptureTiming>,
        provenance: &CaptureProvenance,
    ) {
        if !self.committed {
            self.pending_direct = None;
            self.challenge = None;
            self.sent.push(samples, stamp, provenance);
        }
    }
    pub(super) fn record_isolated(
        &mut self,
        samples: &[i16],
        stamp: Option<CaptureTiming>,
        provenance: &CaptureProvenance,
    ) {
        if !self.committed {
            self.pending_direct = None;
            self.isolated.push(samples, stamp, provenance);
        }
    }
    // The handoff cut is relative to the last PCM accepted by the encoder.
    pub(super) fn reset_capture(&mut self) {
        if !self.committed {
            self.sent.clear();
            self.reset_isolated();
        }
    }

    pub(super) fn reset_isolated(&mut self) {
        if !self.committed {
            self.challenge = None;
            self.isolated.clear();
            self.probe = None;
            self.pending_direct = None;
        }
    }
    pub(super) fn take_suffix(
        &mut self,
        now_ns: u64,
        emit: impl FnMut(&[i16], Option<CaptureTiming>, &CaptureProvenance) -> usize,
    ) -> bool {
        if self.committed {
            return true;
        }
        if let Some(challenge) = &self.challenge {
            return match challenge.check(&self.sent, &self.isolated) {
                Some(align::Boundary::Covered(cut)) => self.commit(cut, emit),
                Some(align::Boundary::Pending(frames)) => {
                    self.pending_direct = Some(frames);
                    false
                }
                None => {
                    self.pending_direct = None;
                    false
                }
            };
        }
        let tips = (self.sent.received, self.isolated.received);
        if self.probe.is_some_and(|(r, i, t)| {
            (r, i) == tips || now_ns.saturating_sub(t) < frame_ns(PACKET_FRAMES)
        }) {
            return false;
        }
        self.probe = Some((tips.0, tips.1, now_ns));
        if self.sent.len() < WINDOW || self.isolated.len() < WINDOW {
            return false;
        }
        match exact::boundary(&self.sent, &self.isolated, now_ns) {
            Some(align::Boundary::Covered(cut)) => return self.commit(cut, emit),
            Some(align::Boundary::Pending(frames)) => {
                self.challenge = Some(exact::Challenge::new(&self.isolated, frames));
                self.pending_direct = Some(frames);
                return false;
            }
            None => {}
        }
        let Some((first, last)) = self.observed_cuts(now_ns) else {
            return match align::interior(&self.sent, &self.isolated, now_ns) {
                Some(align::Boundary::Covered(cut)) => self.commit(cut, emit),
                Some(align::Boundary::Pending(frames)) => {
                    self.pending_direct = Some(frames);
                    false
                }
                None => false,
            };
        };
        if self.sent.quiet_tail(WINDOW) && self.isolated.quiet(first - WINDOW..last) {
            return self.commit(last, emit);
        }
        let Some(cut) = self.match_boundary(first, last, now_ns) else {
            return false;
        };
        self.commit(cut, emit)
    }
    // A unique match can request a short hold on raw admissions while the tap
    // catches up. No cut has happened yet. Any new PCM revokes the estimate.
    pub(super) fn pending_direct_frames(&self) -> Option<usize> {
        self.pending_direct
    }

    pub(super) fn sent_upper(&self, now_ns: u64) -> Option<u64> {
        let block = self.sent.blocks.back()?;
        let (_, upper) = block.capture_bounds(block.end - 1, now_ns)?;
        // Every admitted frame was already captured by this call.
        // The returned watermark is exclusive. A tap at exactly the last
        // possible raw sample instant might contain the same sample.
        Some(
            upper
                .saturating_add(FRAME_NS)
                .min(now_ns.min(block.observed_ns))
                .max(upper.checked_add(1)?),
        )
    }

    // On timeout only audio definitely later than the last admitted raw frame
    // can be published. Uncertain overlap may be lost, but cannot be replayed.
    pub(super) fn timed_suffix(
        &mut self,
        now_ns: u64,
        emit: impl FnMut(&[i16], Option<CaptureTiming>, &CaptureProvenance) -> usize,
    ) -> bool {
        if self.committed {
            return true;
        }
        let Some(end) = self.sent_upper(now_ns) else {
            return false;
        };
        let base = self.isolated.base_frame();
        let n = self
            .isolated
            .blocks
            .iter()
            .rev()
            .take_while(|b| {
                b.capture_bounds(b.end - 1, now_ns)
                    .is_some_and(|(lower, _)| lower >= end)
            })
            .map(|b| (b.end - b.start.max(base)) as usize)
            .sum::<usize>();
        if n == 0 {
            return false;
        }
        self.commit(self.isolated.len() - n, emit)
    }
    fn commit(
        &mut self,
        cut: usize,
        emit: impl FnMut(&[i16], Option<CaptureTiming>, &CaptureProvenance) -> usize,
    ) -> bool {
        self.isolated.discard(cut);
        self.sent.clear();
        self.committed = true;
        self.flush_pending(emit);
        true
    }
    pub(super) fn flush_pending(
        &mut self,
        mut emit: impl FnMut(&[i16], Option<CaptureTiming>, &CaptureProvenance) -> usize,
    ) -> bool {
        if !self.committed {
            return false;
        }
        let mut pcm = [0i16; PACKET_FRAMES * CHANNELS];
        for _ in 0..16 {
            let Some((_, end, stamp)) = self.isolated.spans().next() else {
                return true;
            };
            let frames = end.min(PACKET_FRAMES);
            let count = frames * CHANNELS;
            // A trim changes the selected range, never the acquisition or grant
            // attached to that original native block.
            let block = &self.isolated.blocks[0];
            let offset = self
                .isolated
                .base_frame()
                .checked_sub(block.start)
                .and_then(|offset| usize::try_from(offset).ok());
            let provenance = self.isolated.provenance.front(offset, frames);
            for (out, sample) in pcm[..count]
                .chunks_exact_mut(CHANNELS)
                .zip(&self.isolated.samples)
            {
                out.copy_from_slice(sample);
            }
            let accepted = (emit(&pcm[..count], stamp, &provenance).min(count) / CHANNELS) * CHANNELS;
            self.isolated.discard(accepted / CHANNELS);
            if accepted < count {
                break;
            }
        }
        self.isolated.len() == 0
    }
    fn observed_cuts(&self, now: u64) -> Option<(usize, usize)> {
        let raw = &self.sent;
        let tap = &self.isolated;
        let raw_end = raw.capture_bounds(raw.len() - 1, now)?;
        // A match is unique only if every clock-consistent cut is actually
        // visible. Missing observations cannot distinguish a recurring phrase
        // in the retained history from another cycle not yet captured.
        for observed in raw.bounds_iter(raw.len() - WINDOW..raw.len(), now) {
            observed?;
        }
        let (_, left) = tap.capture_bounds(WINDOW - 1, now)?;
        let (right, _) = tap.capture_bounds(tap.len() - 1, now)?;
        if left > raw_end.0.saturating_add(1) || right.saturating_add(1) < raw_end.1 {
            return None;
        }
        let mut first = None;
        let mut last = 0;
        for (index, observed) in tap.bounds_iter(0..tap.len(), now).enumerate() {
            let (lo, hi) = observed?;
            if index + 1 >= WINDOW
                && lo <= raw_end.1.saturating_add(1)
                && hi.saturating_add(1) >= raw_end.0
            {
                first.get_or_insert(index + 1);
                last = index + 1;
            }
        }
        first.map(|first| (first, last))
    }
    fn match_boundary(&self, first: usize, last: usize, now: u64) -> Option<usize> {
        let raw = &self.sent;
        let tap = &self.isolated;
        let raw_start = raw.len() - WINDOW;
        let (rlo, rhi) = raw.capture_bounds(raw.len() - 1, now)?;
        let mut candidates = [0; MAX_MATCHES];
        let mut count = 0;
        for (cut, observed) in (first..=last).zip(tap.bounds_iter(first - 1..last, now)) {
            let (lo, hi) = observed?;
            if hi.saturating_add(1) < rlo || lo > rhi.saturating_add(1) {
                continue;
            }
            if similarity(raw, raw_start, tap, cut - WINDOW, WINDOW, 19) < 0.993 {
                continue;
            }
            if count == MAX_MATCHES {
                return None;
            }
            candidates[count] = cut;
            count += 1;
        }
        let mut scores = [0.0; MAX_MATCHES];
        let mut best = None;
        for (k, &cut) in candidates[..count].iter().enumerate() {
            let mut worst = 1.0_f64;
            for window in 0..3 {
                let pos = window * (WINDOW / 3);
                worst = worst.min(similarity(
                    raw,
                    raw_start + pos,
                    tap,
                    cut - WINDOW + pos,
                    WINDOW / 3,
                    1,
                ));
            }
            scores[k] = worst;
            if worst >= 0.9975 && best.is_none_or(|(score, _)| worst > score) {
                best = Some((worst, cut));
            }
        }
        let (score, cut) = best?;
        if candidates[..count]
            .iter()
            .zip(scores)
            .any(|(&other, rival)| other.abs_diff(cut) > 2 && rival >= score - 0.0005)
        {
            return None;
        }
        Some(cut)
    }
}
// Score each channel separately: a matching loud left channel cannot mask
// an unrelated right channel. Constant signals supply no timing information.
fn similarity(a: &History, ai: usize, b: &History, bi: usize, n: usize, step: usize) -> f64 {
    compare(a, ai, b, bi, n, step).unwrap_or(0.0)
}
fn compare(a: &History, ai: usize, b: &History, bi: usize, n: usize, step: usize) -> Option<f64> {
    let mut m = [[0i64; 5]; CHANNELS];
    let mut count = 0;
    for j in (0..n).step_by(step) {
        count += 1;
        for (ch, row) in m.iter_mut().enumerate() {
            let x = i64::from(a.sample(ai + j)[ch]);
            let y = i64::from(b.sample(bi + j)[ch]);
            row[0] += x;
            row[1] += y;
            row[2] += x * x;
            row[3] += y * y;
            row[4] += x * y;
        }
    }
    let mut score = 1.0_f64;
    let mut informative = false;
    for [sx, sy, xx, yy, xy] in m {
        let vx = count * xx - sx * sx;
        let vy = count * yy - sy * sy;
        let floor = 4 * count * count;
        if vx <= floor && vy <= floor {
            if (sx.signum() != sy.signum() && sx.abs().min(sy.abs()) > 12 * count)
                || (sx.abs() < 3 * count && sy.abs() > 12 * count)
                || (sy.abs() < 3 * count && sx.abs() > 12 * count)
            {
                return Some(0.0);
            }
            continue;
        }
        if vx <= floor || vy <= floor {
            return Some(0.0);
        }
        let cross = count * xy - sx * sy;
        if cross <= 0 {
            return Some(0.0);
        }
        informative = true;
        score = score.min((cross as f64).powi(2) / (vx as f64 * vy as f64));
    }
    informative.then_some(score)
}

#[cfg(test)]
mod tests {
    use super::fixture_provenance as proof;
    use super::*;

    fn paired_capture() -> (airbridge_core::Session, airbridge_core::Session, airbridge_core::SendGrant) {
        use airbridge_core::{Config, Mode, PairingKey, Session};
        use std::time::{Duration, Instant};

        let bind = "127.0.0.1:0".parse().unwrap();
        let key = PairingKey::generate().unwrap();
        let sender = Session::start(Config { bind, mode: Mode::Host, key: key.clone() }).unwrap();
        let peer = Session::start(Config { bind, mode: Mode::Join(sender.local_addr()), key }).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        let grant = loop {
            if let (Some(grant), Some(_)) =
                (sender.capture_activation_grant(), peer.capture_activation_grant())
            {
                break grant;
            }
            assert!(Instant::now() < deadline, "capture activation was not committed");
            std::thread::sleep(Duration::from_millis(1));
        };
        (sender, peer, grant)
    }

    fn assert_storage(history: &History) {
        assert_eq!(history.blocks.len(), history.provenance.grants.len());
        assert_eq!(history.blocks.len(), history.provenance.handles.len());
        let mut owned = [false; DETAIL_SLOTS];
        for &handle in &history.provenance.handles {
            if handle != 0 {
                let index = usize::from(handle - 1);
                assert!(index < DETAIL_SLOTS);
                assert!(!owned[index], "two blocks cannot own the same detail slot");
                owned[index] = true;
            }
        }
        for (index, slot) in history.provenance.details.iter().enumerate() {
            assert_eq!(slot.is_some(), owned[index]);
        }
        assert!(2 * (std::mem::size_of::<HistoryProvenance>() + history.provenance.heap_bytes())
            <= 16 * 1024);
    }

    const ORIGIN: u64 = 1_000_000_000;
    fn ts(frame: usize, unc: u64) -> Option<CaptureTiming> {
        Some(CaptureTiming {
            time_ns: ORIGIN + frame_ns(frame),
            uncertainty_ns: unc,
        })
    }
    fn signal(frames: usize) -> Vec<i16> {
        let mut seed = 41u32;
        (0..2 * frames)
            .map(|_| {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                ((seed >> 17) as i16) - 16000
            })
            .collect()
    }
    fn native_blocks(history: &mut History, data: &[i16], uncertainty: u64) {
        let frames = data.len() / CHANNELS;
        // The synthetic clock supplies a fresh measurement for the last frame.
        let last = frames - 1;
        for begin in (0..last).step_by(PACKET_FRAMES) {
            let end = (begin + PACKET_FRAMES).min(last);
            history.push(
                &data[begin * CHANNELS..end * CHANNELS],
                ts(begin, uncertainty),
                &proof(&data[begin * CHANNELS..end * CHANNELS]),
            );
        }
        history.push(
            &data[last * CHANNELS..],
            ts(last, uncertainty),
            &proof(&data[last * CHANNELS..]),
        );
    }
    #[test]
    fn exact_novel_stereo_suffix_survives_partial_and_zero_encoder_admission() {
        let src = signal(1800);
        let direct: Vec<_> = src.iter().map(|s| s / 2).collect();
        let mut h = CaptureHandoff::default();
        h.record_sent(&src[..2400], ts(0, 2_000_000), &proof(&src[..2400]));
        h.record_isolated(&direct[74..1618], ts(37, 2_000_000), &proof(&direct[74..1618]));
        h.record_isolated(&direct[1618..3000], ts(809, 2_000_000), &proof(&direct[1618..3000]));
        let mut writes = 0;
        assert!(h.take_suffix(ORIGIN + frame_ns(1500), |_, _, _| {
            writes += 1;
            0
        }));
        assert_eq!(writes, 1);
        let mut novel = Vec::new();
        let mut expected = 1200;
        while !h.flush_pending(|pcm, stamp, provenance| {
            let frames = pcm.len() / CHANNELS;
            assert!(provenance.is_retained());
            assert!(provenance.slice_frames(0, frames).is_some());
            assert!(provenance.slice_frames(frames, 1).is_none());
            let count = pcm.len().min(34);
            assert!(
                stamp
                    .unwrap()
                    .time_ns
                    .abs_diff(ts(expected, 0).unwrap().time_ns)
                    <= 1
            );
            novel.extend_from_slice(&pcm[..count]);
            expected += count / CHANNELS;
            count
        }) {}
        assert_eq!(novel, direct[2400..3000]);
        assert!(h.flush_pending(|_, _, _| panic!("duplicate write")));
    }
    #[test]
    fn ambiguous_periodic_audio_requires_a_distinguishing_clock() {
        let src: Vec<_> = (0..3200)
            .map(|i| (((i / 2) % 100) as i16 - 50) * 300)
            .collect();
        for precise in [false, true] {
            let mut h = CaptureHandoff::default();
            h.record_sent(&src[..2400], precise.then(|| ts(0, 0).unwrap()), &proof(&src[..2400]));
            h.record_isolated(&src, precise.then(|| ts(0, 0).unwrap()), &proof(&src));
            let mut novel = Vec::new();
            assert_eq!(
                h.take_suffix(ORIGIN + frame_ns(1600), |pcm, _, _| {
                    novel.extend_from_slice(pcm);
                    pcm.len()
                }),
                precise
            );
            if precise {
                assert_eq!(novel, src[2400..]);
            } else {
                assert!(novel.is_empty());
            }
        }
    }
    #[test]
    fn a_single_periodic_window_cannot_hide_unobserved_equivalent_offsets() {
        let src: Vec<_> = (0..2 * WINDOW)
            .map(|i| ((i / 2 % 80) as i16 - 40) * 300)
            .collect();
        let mut h = CaptureHandoff::default();
        h.record_sent(&src, ts(0, 4_000_000), &proof(&src));
        h.record_isolated(&src, ts(0, 4_000_000), &proof(&src));
        assert!(!h.take_suffix(ORIGIN + frame_ns(WINDOW), |_, _, _| panic!("ambiguous cut")));
    }

    #[test]
    fn an_unseen_400_frame_cycle_cannot_establish_the_cut() {
        assert_unseen_cycle(400);
    }
    #[test]
    fn an_unseen_800_frame_cycle_cannot_establish_the_cut() {
        assert_unseen_cycle(800);
    }
    fn assert_unseen_cycle(period: usize) {
        {
            let pattern = if period == 400 {
                (0..period * CHANNELS)
                    .map(|i| {
                        (10000.0 * (std::f64::consts::TAU * (i / CHANNELS) as f64 / 400.0).sin())
                            as i16
                    })
                    .collect()
            } else {
                signal(period)
            };
            let sample: Vec<_> = pattern
                .iter()
                .copied()
                .cycle()
                .take(3000 * CHANNELS)
                .collect();
            let (raw_end, tap_start, tap_end) = if period == 400 {
                (960, 240, 1200)
            } else {
                (2150, 0, 1100)
            };
            for stamp in [None, Some(30_000_000)] {
                let mut h = CaptureHandoff::default();
                h.record_sent(
                    &sample[..raw_end * 2],
                    stamp.and_then(|u| ts(0, u)),
                    &proof(&sample[..raw_end * 2]),
                );
                h.record_isolated(
                    &sample[2 * tap_start..2 * tap_end],
                    stamp.and_then(|u| ts(tap_start, u)),
                    &proof(&sample[2 * tap_start..2 * tap_end]),
                );
                assert!(
                    !h.take_suffix(ORIGIN + frame_ns(3000), |_, _, _| 0),
                    "period {period}, uncertainty {stamp:?}"
                );
            }
        }
    }

    #[test]
    fn a_quiet_tap_twenty_milliseconds_behind_cannot_own_the_output_yet() {
        let mut h = CaptureHandoff::default();
        let pcm = [0; 1920 * CHANNELS];
        h.record_sent(&pcm, ts(960, 0), &proof(&pcm));
        h.record_isolated(&pcm, ts(0, 0), &proof(&pcm));
        assert!(!h.take_suffix(ORIGIN + frame_ns(3000), |_, _, _| 0));
    }

    #[test]
    fn quiet_boundaries_cover_the_whole_uncertain_interval() {
        let src = vec![0; 3600];
        for keep_transient in [false, true] {
            let mut candidate = src.clone();
            if keep_transient {
                candidate[2600] = 2000;
            }
            let mut h = CaptureHandoff::default();
            native_blocks(&mut h.sent, &src[..3000], 2_000_000);
            native_blocks(&mut h.isolated, &candidate, 2_000_000);
            assert_eq!(
                h.take_suffix(ORIGIN + frame_ns(1800), |pcm, _, _| {
                    assert!(pcm.iter().all(|s| *s == 0));
                    pcm.len()
                }),
                !keep_transient
            );
        }
    }
    #[test]
    fn unrelated_channel_or_separated_timestamps_do_not_select_a_waveform_match() {
        let src = signal(1600);
        for mismatch in [false, true] {
            let mut may = src.clone();
            if mismatch {
                for s in may.iter_mut().skip(1).step_by(2) {
                    *s = 0;
                }
            }
            let mut h = CaptureHandoff::default();
            h.record_sent(&src[..2400], ts(0, 0), &proof(&src[..2400]));
            h.record_isolated(&may, ts(if mismatch { 0 } else { 2400 }, 0), &proof(&may));
            assert!(!h.take_suffix(ORIGIN + frame_ns(4000), |_, _, _| panic!("unsafe splice")));
        }
    }
    #[test]
    fn conservative_timeout_discards_every_uncertain_earlier_frame() {
        let src = signal(2000);
        let mut h = CaptureHandoff::default();
        for start in (0..1000).step_by(PACKET_FRAMES) {
            let end = (start + PACKET_FRAMES).min(1000);
            h.record_sent(
                &src[2 * start..2 * end],
                ts(start, frame_ns(10)),
                &proof(&src[2 * start..2 * end]),
            );
        }
        for start in (0..2000).step_by(PACKET_FRAMES) {
            let end = (start + PACKET_FRAMES).min(2000);
            h.record_isolated(
                &src[2 * start..2 * end],
                ts(start, frame_ns(20)),
                &proof(&src[2 * start..2 * end]),
            );
        }
        let mut first = None;
        assert!(h.timed_suffix(ORIGIN + frame_ns(2000), |pcm, when, _| {
            if first.is_none() {
                first = Some((pcm[0], when.unwrap()));
            }
            pcm.len()
        }));
        let (s, at) = first.unwrap();
        // The last raw block begins at 960, so conservative uncertainty
        // reaches source frame 1049. Only the *next measured tap block's*
        // lower edge fences out all prior PCM.
        let first_n = 1080;
        assert_eq!(s, src[2 * first_n]);
        assert_eq!(at.time_ns, ts(first_n, 0).unwrap().time_ns);
        let mut no = CaptureHandoff::default();
        no.record_sent(&src[..2000], None, &proof(&src[..2000]));
        no.record_isolated(&src, ts(0, 0), &proof(&src));
        assert!(!no.timed_suffix(ORIGIN + frame_ns(2000), |_, _, _| panic!(
            "missing raw upper bound"
        )));
    }
    #[test]
    fn projected_samples_do_not_move_a_native_blocks_lower_time_bound() {
        let src = signal(600);
        let mut h = CaptureHandoff::default();
        h.record_sent(&src[..240], ts(200, 50_000), &proof(&src[..240]));
        h.record_isolated(&src[..240], ts(320, 50_000), &proof(&src[..240]));
        let now = ORIGIN + frame_ns(550);
        let upper = h.sent_upper(now).unwrap();
        assert!(upper > ORIGIN + frame_ns(437));
        assert!(!h.timed_suffix(now, |_, _, _| panic!(
            "tap block has insufficient time evidence"
        )));
        h.record_isolated(&src[240..480], ts(450, 50_000), &proof(&src[240..480]));
        let mut out = Vec::new();
        assert!(h.timed_suffix(now, |s, _, _| {
            out.extend_from_slice(s);
            s.len()
        }));
        assert_eq!(&out[..], &src[240..480]);
        assert!(upper <= now);
    }
    #[test]
    fn quiet_handoff_must_reach_the_raw_cutoff_with_an_independent_native_observation() {
        let mut h = CaptureHandoff::default();
        let pcm = [0; PACKET_FRAMES * CHANNELS];
        for i in 0..7 {
            let stamp = ts(i * PACKET_FRAMES, 50_000);
            if i < 6 {
                h.record_sent(&pcm, stamp, &proof(&pcm));
            }
            h.record_isolated(&pcm, stamp, &proof(&pcm));
        }
        assert!(!h.take_suffix(ORIGIN + frame_ns(900), |_, _, _| panic!(
            "unproven quiet cutoff"
        )));
    }
    #[test]
    fn capped_time_cannot_replay_the_last_published_sample_at_equality() {
        let mut h = CaptureHandoff::default();
        let now = ORIGIN + frame_ns(120);
        let stamp = Some(CaptureTiming {
            time_ns: now,
            uncertainty_ns: 1_000_000,
        });
        h.record_sent(&[42, 42], stamp, &proof(&[42, 42]));
        h.sent.blocks.back_mut().unwrap().observed_ns = now;
        h.record_isolated(
            &[42, 42],
            Some(CaptureTiming {
                time_ns: now,
                uncertainty_ns: 0,
            }),
            &proof(&[42, 42]),
        );
        assert_eq!(h.sent_upper(now), Some(now + 1));
        assert_eq!(h.sent_upper(now + 80_000_000), Some(now + 1));
        assert!(!h.timed_suffix(now, |_, _, _| panic!("replayed boundary sample")));
    }

    #[test]
    fn inferred_frame_time_cannot_rehabilitate_a_stale_or_future_native_anchor() {
        let now = ORIGIN + 500_000_000;
        for t in [now - 300_000_000, now + 8_000_000] {
            let b = Block {
                start: 0,
                end: 6000,
                stamp: Some(CaptureTiming {
                    time_ns: t,
                    uncertainty_ns: 9_000_000,
                }),
                observed_ns: now,
            };
            assert_eq!(b.capture_bounds(5760, now), None);
        }
    }
    #[test]
    fn a_large_opposite_polarity_plateau_invalidates_a_matching_other_channel() {
        let mut src = signal(1800);
        for right in src.iter_mut().skip(1).step_by(2) {
            *right = 16000;
        }
        let mut tap = src.clone();
        for right in tap.iter_mut().skip(1).step_by(2) {
            *right = -16000;
        }
        let mut h = CaptureHandoff::default();
        h.record_sent(&src[..2400], ts(0, 0), &proof(&src[..2400]));
        h.record_isolated(&tap, ts(0, 0), &proof(&tap));
        assert!(!h.take_suffix(ORIGIN + frame_ns(1800), |_, _, _| panic!("opposite plateau")));
    }
    #[test]
    fn alignment_needs_an_unbroken_observed_history_and_fresh_clocks() {
        let pcm = signal(1800);
        let mut h = CaptureHandoff::default();
        h.record_sent(&pcm[..2400], ts(0, 0), &proof(&pcm[..2400]));
        h.record_isolated(&pcm[..1200], ts(0, 0), &proof(&pcm[..1200]));
        h.record_isolated(&pcm[1200..1220], None, &proof(&pcm[1200..1220]));
        h.record_isolated(&pcm[1220..], ts(610, 0), &proof(&pcm[1220..]));
        assert!(!h.take_suffix(ORIGIN + frame_ns(1800), |_, _, _| panic!(
            "unobserved interior"
        )));
        for now in [ORIGIN - 1_000_000, ORIGIN + 500_000_000] {
            assert!(!h.timed_suffix(now, |_, _, _| panic!("stale or future observation")));
        }
    }
    #[test]
    fn a_quiet_handoff_keeps_the_first_novel_note_at_its_timed_position() {
        let sent = [0; 1200 * CHANNELS];
        let mut tap = [0; 1600 * CHANNELS];
        tap[2 * 1300] = 6000;
        let mut h = CaptureHandoff::default();
        native_blocks(&mut h.sent, &sent, 0);
        native_blocks(&mut h.isolated, &tap, 0);
        let mut novel = Vec::new();
        assert!(h.take_suffix(ORIGIN + frame_ns(1600), |pcm, _, _| {
            novel.extend_from_slice(pcm);
            pcm.len()
        }));
        assert_eq!(novel, tap[2 * 1200..]);
    }
    #[test]
    fn interrupted_raw_admission_revokes_both_histories_and_the_pending_cut() {
        let mut h = CaptureHandoff::default();
        let pcm = signal(1500);
        h.record_sent(&pcm, ts(0, 0), &proof(&pcm));
        h.record_isolated(&pcm, ts(0, 0), &proof(&pcm));
        h.pending_direct = Some(20);
        h.reset_capture();
        assert_eq!(h.history_lengths(), (0, 0));
        assert_eq!(h.pending_direct_frames(), None);
        assert!(h.sent_upper(ORIGIN + frame_ns(2000)).is_none());
        assert!(!h.take_suffix(ORIGIN + frame_ns(2000), |_, _, _| panic!("stale cut")));
        h.record_sent(&pcm[..20], ts(2000, 0), &proof(&pcm[..20]));
        h.record_isolated(&pcm[..20], ts(2000, 0), &proof(&pcm[..20]));
        assert_eq!(h.history_lengths(), (10, 10));
    }

    #[test]
    fn staging_is_bounded_and_reset_drops_replaced_programs() {
        let src = signal(10000);
        let mut h = CaptureHandoff::default();
        h.record_sent(&src, None, &proof(&src));
        h.record_isolated(&src, None, &proof(&src));
        assert_eq!(h.sent.len(), HISTORY);
        assert_eq!(h.isolated.len(), HISTORY);
        h.reset_isolated();
        assert!(!h.take_suffix(ORIGIN, |_, _, _| panic!("removed program")));
        assert_eq!(h.sent.len(), HISTORY);
    }
    #[test]
    fn rolling_pcm_preserves_absolute_ordinals_and_original_block_timestamps() {
        let pcm = signal(HISTORY * 2);
        let mut history = History::default();
        let large = HISTORY + 19;
        history.push(&pcm[..large * CHANNELS], ts(0, 123), &proof(&pcm[..large * CHANNELS]));
        history.push(
            &pcm[large * CHANNELS..(large + 33) * CHANNELS],
            None,
            &proof(&pcm[large * CHANNELS..(large + 33) * CHANNELS]),
        );
        assert_eq!(history.base_frame(), 52);
        assert_eq!(history.received, (HISTORY + 52) as u64);
        assert_eq!(history.sample(0), pcm[52 * CHANNELS..53 * CHANNELS]);
        assert_eq!(
            history.sample(HISTORY - 1),
            pcm[(large + 32) * CHANNELS..(large + 33) * CHANNELS]
        );
        let spans: Vec<_> = history.spans().collect();
        assert_eq!(spans.len(), 2);
        assert_eq!((spans[0].0, spans[0].1), (0, HISTORY - 33));
        assert_eq!((spans[1].0, spans[1].1), (HISTORY - 33, HISTORY));
        assert_eq!(spans[0].2.unwrap().time_ns, ts(52, 0).unwrap().time_ns);
        assert!(spans[1].2.is_none());
        // Fractional nanoseconds do not accumulate across separate prefix trims.
        for take in [1, 4, 7] {
            history.discard(take);
            assert_eq!(
                history.stamp_at(2).unwrap().time_ns,
                ts(history.base_frame() as usize + 2, 0).unwrap().time_ns
            );
        }
        for i in 0..history.len() {
            let stamp = history.stamp_at(i);
            assert_eq!(
                stamp.map(|s| s.time_ns),
                history.stamp_at(i).map(|s| s.time_ns)
            );
        }
        let original_epoch = history.epoch;
        history.clear();
        assert_eq!(history.len(), 0);
        assert!(history.epoch > original_epoch);
        let prior_frames = history.received;
        history.push(&pcm[..32 * CHANNELS], ts(0, 0), &proof(&pcm[..32 * CHANNELS]));
        history.push(
            &pcm[..4 * CHANNELS],
            ts(SAMPLE_RATE as usize, 0),
            &proof(&pcm[..4 * CHANNELS]),
        );
        assert_eq!(history.len(), 4);
        assert_eq!(history.base_frame(), prior_frames + 32);
        assert_eq!(history.epoch, original_epoch + 2);
    }

    #[test]
    fn bounded_detail_pressure_preserves_pcm_and_never_reuses_an_old_blocks_handle() {
        let (sender, _peer, grant) = paired_capture();
        let producer = airbridge_core::CaptureProducer::new();
        let mut history = History::default();
        let mut original = Vec::new();
        for n in 0..DETAIL_SLOTS + 4 {
            let provenance = sender.begin_capture_with_grant(&producer, grant).finish(4);
            assert!(provenance.snapshot_single_detail().is_some());
            history.push(&[n as i16; 4 * CHANNELS], None, &provenance);
            original.push(provenance);
            assert_storage(&history);
        }
        assert_eq!(history.provenance.details.iter().filter(|slot| slot.is_some()).count(), DETAIL_SLOTS);
        assert!(history.provenance.handles.iter().skip(DETAIL_SLOTS).all(|&handle| handle == 0));

        // A partial trim keeps the original slot and native offset.
        let first_handle = history.provenance.handles[0];
        history.discard(1);
        assert_eq!(history.provenance.handles[0], first_handle);
        assert_eq!(history.provenance.front(Some(1), 2),
            original[0].slice_frames(1, 2).unwrap().as_retained());
        history.discard(3);
        assert!(history.provenance.details[usize::from(first_handle - 1)].is_none());

        // Reusing the freed slot cannot add detail to an older overflow block.
        let later = sender.begin_capture_with_grant(&producer, grant).finish(4);
        history.push(&[91; 4 * CHANNELS], None, &later);
        assert_eq!(*history.provenance.handles.back().unwrap(), first_handle);
        history.discard((DETAIL_SLOTS - 1) * 4);
        let mut handoff = CaptureHandoff { isolated: history, committed: true, ..Default::default() };
        let mut calls = 0;
        assert!(!handoff.flush_pending(|pcm, _, provenance| {
            calls += 1;
            assert_eq!(pcm, &[DETAIL_SLOTS as i16; 4 * CHANNELS]);
            assert_eq!(provenance.grant_summary(), original[DETAIL_SLOTS].grant_summary());
            assert!(provenance.is_retained());
            assert!(provenance.snapshot_single_detail().is_none());
            0
        }));
        assert_eq!(calls, 1);
        let mut history = handoff.isolated;
        for n in DETAIL_SLOTS..DETAIL_SLOTS + 4 {
            assert_eq!(history.provenance.handles[0], 0);
            assert_eq!(history.sample(0), [n as i16; CHANNELS]);
            assert!(history.provenance.front(Some(0), 4).snapshot_single_detail().is_none());
            history.discard(4);
            assert_storage(&history);
        }
        assert_eq!(history.provenance.front(Some(0), 4), later.as_retained());

        history.clear();
        assert_storage(&history);
        assert!(history.provenance.details.iter().all(Option::is_none));
        // Exercise wraparound and metadata eviction at the unchanged block cap.
        for n in 0..2 * MAX_BLOCKS {
            let provenance = sender.begin_capture_with_grant(&producer, grant).finish(1);
            history.push(&[n as i16; CHANNELS], None, &provenance);
            assert_storage(&history);
        }
        assert_eq!(history.len(), MAX_BLOCKS);
        assert_eq!(history.sample(0), [MAX_BLOCKS as i16; CHANNELS]);
        history.clear();
        let replacement = sender.begin_capture_with_grant(&producer, grant).finish(1);
        history.push(&[123; CHANNELS], None, &replacement);
        assert_eq!(history.provenance.front(Some(0), 1), replacement.as_retained());
        assert_storage(&history);
    }

    #[test]
    fn oversized_retained_block_preserves_origin_through_zero_and_partial_emission() {
        let (sender, _peer, grant) = paired_capture();
        let producer = airbridge_core::CaptureProducer::new();
        let frames = HISTORY + 19;
        let pcm = signal(frames);
        let original = sender.begin_capture_with_grant(&producer, grant).finish(frames);
        let mut handoff = CaptureHandoff { committed: true, ..Default::default() };
        handoff.isolated.push(&pcm, None, &original);
        assert_eq!(handoff.isolated.blocks[0].start, 0);
        assert_eq!(handoff.isolated.base_frame(), 19);
        assert_storage(&handoff.isolated);
        for accepted_frames in [0, 3, 0] {
            let offset = handoff.isolated.base_frame() as usize;
            let before = handoff.isolated.len();
            let mut calls = 0;
            assert!(!handoff.flush_pending(|samples, _, provenance| {
                calls += 1;
                let frames = samples.len() / CHANNELS;
                assert_eq!(samples, &pcm[offset * CHANNELS..(offset + frames) * CHANNELS]);
                assert!(provenance.is_retained());
                assert_eq!(*provenance, original.slice_frames(offset, frames).unwrap().as_retained());
                accepted_frames * CHANNELS
            }));
            assert_eq!(calls, 1);
            assert_eq!(handoff.isolated.len(), before - accepted_frames);
            assert_eq!(handoff.isolated.blocks[0].start, 0);
            assert_storage(&handoff.isolated);
        }
    }

    #[test]
    fn sparse_timestamps_have_a_fixed_memory_budget_even_for_single_frame_writes() {
        let mut history = History::default();
        assert_eq!(history.samples.capacity(), 0);
        assert_eq!(history.blocks.capacity(), 0);
        history.push(&[0; CHANNELS], None, &proof(&[0; CHANNELS]));
        let samples_capacity = history.samples.capacity();
        let blocks_capacity = history.blocks.capacity();
        let bytes = samples_capacity * std::mem::size_of::<[i16; CHANNELS]>()
            + blocks_capacity * std::mem::size_of::<Block>();
        assert!(2 * (bytes + std::mem::size_of::<History>()) < 90 * 1024);
        assert_eq!(std::mem::size_of::<Block>(), 48);
        assert_storage(&history);
        // Include the actual additional heap, not just handles to its contents.
        assert!(2 * (bytes + std::mem::size_of::<History>() + history.provenance.heap_bytes())
            < (90 + 16) * 1024);
        for n in 1..2 * MAX_BLOCKS {
            history.push(
                &[n as i16; CHANNELS],
                (n % 2 == 0).then(|| ts(n, 0).unwrap()),
                &proof(&[n as i16; CHANNELS]),
            );
            assert_storage(&history);
        }
        assert_eq!(history.base_frame(), MAX_BLOCKS as u64);
        assert_eq!(history.len(), MAX_BLOCKS);
        assert_eq!(history.sample(0), [MAX_BLOCKS as i16; CHANNELS]);
        assert!(history.stamp_at(0).is_some());
        assert!(history.stamp_at(1).is_none());
        // Returning to normal capture cadence restores the entire audio window.
        let pcm = [14; PACKET_FRAMES * CHANNELS];
        for _ in 0..HISTORY / PACKET_FRAMES {
            history.push(&pcm, None, &proof(&pcm));
        }
        assert_eq!(history.len(), HISTORY);
        assert_eq!(history.blocks.len(), HISTORY / PACKET_FRAMES);
        history.clear();
        assert_storage(&history);
        assert_eq!(history.samples.capacity(), samples_capacity);
        assert_eq!(history.blocks.capacity(), blocks_capacity);
    }
}
