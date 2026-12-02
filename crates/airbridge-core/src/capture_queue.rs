//! Single-producer capture FIFO with one lossless, sparse run of stereo zeroes.
use crate::{ring::SampleRing, CaptureProvenance, CHANNELS};
use std::cell::UnsafeCell;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

const MAX_PENDING: u64 = (isize::MAX as u64) & !1;
const PROVENANCE_RECORDS: usize = 64;

/// Interleaved stereo scalar offsets in one returned codec input. Missing
/// metadata is neither generated audio nor a new source authority.
pub(crate) enum CaptureRange {
    Captured { scalars: Range<usize>, provenance: Option<CaptureProvenance> },
    Generated { scalars: Range<usize> },
}

struct ProvenanceRecord {
    first: u64,
    end: u64,
    provenance: CaptureProvenance,
}

struct Claim<'a>(&'a AtomicBool);
impl Drop for Claim<'_> {
    fn drop(&mut self) { self.0.store(false, Ordering::Release); }
}
fn claim(value: &AtomicBool) -> Option<Claim<'_>> {
    value.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed).ok()?;
    Some(Claim(value))
}

/// Fixed metadata capacity allocated with the queue. A same-side claim makes
/// one attempt: metadata pressure never changes PCM acceptance or progress.
struct ProvenanceRecords {
    slots: Box<[UnsafeCell<Option<ProvenanceRecord>>]>,
    read: AtomicU64,
    write: AtomicU64,
    reading: AtomicBool,
    writing: AtomicBool,
}

// SAFETY: producer writes an empty slot before Release-publishing write;
// consumer reads/drops published slots before Release-publishing read.
// Acquire cursors prevent reuse while the preceding owner retains a slot.
// Single-attempt claims serialize same-side callers without waiting.
unsafe impl Sync for ProvenanceRecords {}

impl ProvenanceRecords {
    fn new() -> Self {
        Self {
            slots: (0..PROVENANCE_RECORDS).map(|_| UnsafeCell::new(None)).collect(),
            read: AtomicU64::new(0), write: AtomicU64::new(0),
            reading: AtomicBool::new(false), writing: AtomicBool::new(false),
        }
    }

    fn publish(&self, first: u64, accepted_scalars: usize, provenance: &CaptureProvenance) {
        if accepted_scalars == 0 { return; }
        let Some(_writer) = claim(&self.writing) else { return; };
        let write = self.write.load(Ordering::Relaxed);
        if write.wrapping_sub(self.read.load(Ordering::Acquire)) >= PROVENANCE_RECORDS as u64 {
            return;
        }
        let slot = &self.slots[write as usize % PROVENANCE_RECORDS];
        // SAFETY: the claimed producer exclusively owns this empty slot.
        unsafe { *slot.get() = Some(ProvenanceRecord {
            first, end: first.wrapping_add(accepted_scalars as u64),
            provenance: provenance.clone(),
        }); }
        self.write.store(write.wrapping_add(1), Ordering::Release);
    }

    fn discard_locked(&self, through: u64, mut read: u64, write: u64) -> u64 {
        while read != write {
            let slot = &self.slots[read as usize % PROVENANCE_RECORDS];
            // SAFETY: the reader claim owns all published, unread slots.
            let record = unsafe { (&*slot.get()).as_ref().expect("published capture provenance") };
            let ahead = record.end.wrapping_sub(through);
            if ahead != 0 && ahead <= MAX_PENDING { break; }
            // SAFETY: the producer cannot reuse this slot until read is published.
            unsafe { *slot.get() = None; }
            read = read.wrapping_add(1);
        }
        self.read.store(read, Ordering::Release);
        read
    }

    fn discard_through(&self, through: u64) {
        let Some(_reader) = claim(&self.reading) else { return; };
        self.discard_locked(through, self.read.load(Ordering::Relaxed), self.write.load(Ordering::Acquire));
    }

    fn coverage(&self, first: u64, count: usize, ranges: &mut Vec<CaptureRange>, output_offset: usize) {
        if count == 0 { return; }
        let unknown = |scalars: Range<usize>| CaptureRange::Captured {
            scalars: output_offset + scalars.start..output_offset + scalars.end,
            provenance: None,
        };
        let Some(_reader) = claim(&self.reading) else { ranges.push(unknown(0..count)); return; };
        let write = self.write.load(Ordering::Acquire);
        let mut read = self.discard_locked(first, self.read.load(Ordering::Relaxed), write);
        let mut offset = 0;
        while offset < count && read != write {
            let slot = &self.slots[read as usize % PROVENANCE_RECORDS];
            // SAFETY: the reader claim retains this published slot until consumed.
            let record = unsafe { (&*slot.get()).as_ref().expect("published capture provenance") };
            let position = first.wrapping_add(offset as u64);
            let start = record.first.wrapping_sub(position);
            let before = if start > MAX_PENDING { 0 } else { start.min((count - offset) as u64) as usize };
            if before != 0 {
                ranges.push(unknown(offset..offset + before));
                offset += before;
                continue;
            }
            let available = record.end.wrapping_sub(position);
            if available == 0 || available > MAX_PENDING {
                read = self.discard_locked(position, read, write);
                continue;
            }
            let scalars = (available as usize).min(count - offset);
            let native_offset = position.wrapping_sub(record.first) as usize / CHANNELS;
            let provenance = record.provenance.slice_frames(native_offset, scalars / CHANNELS)
                .unwrap_or_else(|| record.provenance.unqualified_frames(scalars / CHANNELS));
            ranges.push(CaptureRange::Captured {
                scalars: output_offset + offset..output_offset + offset + scalars,
                provenance: Some(provenance),
            });
            offset += scalars;
            if scalars as u64 == available {
                read = self.discard_locked(first.wrapping_add(offset as u64), read, write);
            }
        }
        if offset < count { ranges.push(unknown(offset..count)); }
    }
}

pub(crate) struct CaptureQueue {
    pcm: SampleRing,
    // These positions count interleaved stereo scalars, including virtual zeroes.
    read: AtomicU64,
    write: AtomicU64,
    gap_start: AtomicU64,
    gap_end: AtomicU64,
    last_signal_end: AtomicU64,
    generation: AtomicU64,
    proven_generation: AtomicU64,
    proven_through: AtomicU64,
    interval_pending: AtomicBool,
    provenance: ProvenanceRecords,
}

impl CaptureQueue {
    pub(crate) fn new(samples: usize) -> Self {
        Self {
            pcm: SampleRing::new(samples),
            read: AtomicU64::new(0),
            write: AtomicU64::new(0),
            gap_start: AtomicU64::new(0),
            gap_end: AtomicU64::new(0),
            last_signal_end: AtomicU64::new(0),
            generation: AtomicU64::new(1),
            proven_generation: AtomicU64::new(0),
            proven_through: AtomicU64::new(0),
            interval_pending: AtomicBool::new(false),
            provenance: ProvenanceRecords::new(),
        }
    }

    pub(crate) fn len(&self) -> usize {
        let read = self.read.load(Ordering::Acquire);
        self.write_position()
            .wrapping_sub(read)
            .min(MAX_PENDING) as usize
    }

    pub(crate) fn stored_len(&self) -> usize {
        self.pcm.len()
    }

    pub(crate) fn read_position(&self) -> u64 {
        self.read.load(Ordering::Acquire)
    }

    pub(crate) fn write_position(&self) -> u64 {
        self.write.load(Ordering::Acquire)
    }

    pub(crate) fn read_cursor(&self) -> usize {
        self.read_position() as usize
    }

    pub(crate) fn idle_generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// The sender supplies the boundary of a canonical unit it actually encoded.
    pub(crate) fn certify_idle(&self, through: usize, generation: u64) {
        let read = self.read.load(Ordering::Acquire);
        if read as usize == through && self.idle_generation() == generation
            && !self.interval_pending.load(Ordering::Acquire)
        {
            self.proven_through.store(read, Ordering::Relaxed);
            self.proven_generation.store(generation, Ordering::Release);
        }
    }

    pub(crate) fn set_interval_pending(&self, pending: bool) {
        self.interval_pending.store(pending, Ordering::Release);
    }

    pub(crate) fn revoke_idle(&self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
    }

    pub(crate) fn push_interleaved_with<const INPUT_CHANNELS: usize>(
        &self,
        input: &[i16],
        publish: impl FnOnce(usize, usize),
    ) -> usize {
        self.push_interleaved_with_provenance::<INPUT_CHANNELS>(input, None, publish)
    }

    pub(crate) fn push_interleaved_with_provenance<const INPUT_CHANNELS: usize>(
        &self,
        input: &[i16],
        provenance: Option<&CaptureProvenance>,
        publish: impl FnOnce(usize, usize),
    ) -> usize {
        const { assert!(INPUT_CHANNELS == 1 || INPUT_CHANNELS == CHANNELS) };
        let write = self.write.load(Ordering::Relaxed);
        let read = self.read.load(Ordering::Acquire);
        let pending = write.wrapping_sub(read);
        let room = MAX_PENDING - pending;
        let input_frames = (input.len() / INPUT_CHANNELS).min((room / CHANNELS as u64) as usize);
        let input = &input[..input_frames * INPUT_CHANNELS];
        let end = self.gap_end.load(Ordering::Relaxed);
        let pending_end = end.wrapping_sub(read);
        let incomplete = pending_end != 0 && pending_end <= pending;
        let proven = self.proven_generation.load(Ordering::Acquire) == self.idle_generation()
            && self
                .proven_through
                .load(Ordering::Relaxed)
                .wrapping_sub(self.last_signal_end.load(Ordering::Relaxed))
                < (1u64 << 63);

        // A later nonzero source invalidates the certificate. Even in the
        // presence of an obsolete certificate, never overwrite an unread gap.
        let may_compress = proven && (end == write || !incomplete);
        let sparse = if may_compress {
            input
                .iter()
                .position(|&v| v != 0)
                .map_or(input_frames, |i| i / INPUT_CHANNELS)
        } else {
            0
        };
        if sparse != 0 {
            if end != write || !incomplete {
                self.gap_start.store(write, Ordering::Release);
            } else if self.gap_start.load(Ordering::Relaxed).wrapping_sub(read) > MAX_PENDING {
                // The consumer has passed the old start. Keep a long-running
                // interval representable across cursor wrap.
                self.gap_start.store(read, Ordering::Release);
            }
            self.gap_end.store(
                write.wrapping_add((sparse * CHANNELS) as u64),
                Ordering::Release,
            );
        }
        let stored = if sparse == input_frames {
            0
        } else {
            self.pcm.push_interleaved_with::<INPUT_CHANNELS>(
                &input[sparse * INPUT_CHANNELS..],
                |_, _| {},
            )
        };
        let accepted = sparse * CHANNELS + stored;
        let next = write.wrapping_add(accepted as u64);
        // Outside sparse mode the physical ring may have admitted only a
        // prefix. Never scan a rejected tail in the real-time callback.
        let has_signal = stored != 0
            && (may_compress
                || input[..stored / CHANNELS * INPUT_CHANNELS]
                    .iter()
                    .any(|&v| v != 0));
        if has_signal {
            // Conservatively cover the entire accepted callback after its first
            // nonzero stereo frame. Both lanes, including a single LSB, count.
            self.last_signal_end.store(next, Ordering::Relaxed);
        }
        if let Some(provenance) = provenance {
            self.provenance.publish(write, accepted, provenance);
        }
        publish(write as usize, accepted);
        self.write.store(next, Ordering::Release);
        accepted
    }

    // Sample logical write before taking this interval. A writer publishes the
    // start of a new gap before its end. Reading end before start can see an
    // already consumed interval as empty, but cannot extend it over later PCM.
    fn gap_in(&self, read: u64, count: usize) -> Range<usize> {
        let end = self.gap_end.load(Ordering::Acquire);
        let start = self.gap_start.load(Ordering::Acquire);
        let to = end.wrapping_sub(read);
        if end.wrapping_sub(start) > MAX_PENDING || to == 0 || to > MAX_PENDING {
            return 0..0;
        }
        let from = start.wrapping_sub(read);
        let from = if from > MAX_PENDING {
            0
        } else {
            from.min(count as u64) as usize
        };
        let to = to.min(count as u64) as usize;
        if from < to {
            from..to
        } else {
            0..0
        }
    }

    pub(crate) fn silent_prefix(&self) -> usize {
        let read = self.read.load(Ordering::Relaxed);
        let count = self.write.load(Ordering::Acquire).wrapping_sub(read) as usize;
        let gap = self.gap_in(read, count);
        if gap.start == 0 {
            gap.end
        } else {
            0
        }
    }

    pub(crate) fn pop(&self, out: &mut [i16]) -> usize {
        self.pop_recorded(out, None)
    }

    /// The sender supplies reusable storage. Capture callbacks never allocate
    /// coverage, and generated padding uses a distinct range in the reader.
    pub(crate) fn pop_with_provenance(
        &self,
        out: &mut [i16],
        provenance: &mut Vec<CaptureRange>,
        output_scalar_offset: usize,
    ) -> usize {
        self.pop_recorded(out, Some((provenance, output_scalar_offset)))
    }

    fn pop_recorded(&self, out: &mut [i16], provenance: Option<(&mut Vec<CaptureRange>, usize)>) -> usize {
        let read = self.read.load(Ordering::Relaxed);
        let count = self.write.load(Ordering::Acquire).wrapping_sub(read) as usize;
        let count = count.min(out.len()) & !1;
        if let Some((provenance, offset)) = provenance {
            self.provenance.coverage(read, count, provenance, offset);
        }
        let gap = self.gap_in(read, count);
        if gap.is_empty() {
            let got = self.pcm.pop(&mut out[..count]);
            debug_assert_eq!(got, count);
        } else {
            let before = self.pcm.pop(&mut out[..gap.start]);
            debug_assert_eq!(before, gap.start);
            out[gap.clone()].fill(0);
            let after = self.pcm.pop(&mut out[gap.end..count]);
            debug_assert_eq!(after, count - gap.end);
        }
        let through = read.wrapping_add(count as u64);
        self.read.store(through, Ordering::Release);
        self.provenance.discard_through(through);
        count
    }

    pub(crate) fn discard(&self, wanted: usize) {
        if wanted == usize::MAX {
            self.revoke_idle();
        }
        let read = self.read.load(Ordering::Relaxed);
        let count = self.write.load(Ordering::Acquire).wrapping_sub(read) as usize;
        let count = count.min(wanted) & !1;
        let gap = self.gap_in(read, count);
        self.pcm.discard(count - gap.len());
        let through = read.wrapping_add(count as u64);
        self.read.store(through, Ordering::Release);
        self.provenance.discard_through(through);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture_grant::fixture_provenance;

    fn stereo(queue: &CaptureQueue, data: &[i16]) -> usize {
        queue.push_interleaved_with::<2>(data, |_, _| {})
    }

    fn pop_provenance(queue: &CaptureQueue, pcm: &mut [i16]) -> (usize, Vec<CaptureRange>) {
        let mut ranges = Vec::new();
        let count = queue.pop_with_provenance(pcm, &mut ranges, 0);
        (count, ranges)
    }

    fn known(range: &CaptureRange) -> (&Range<usize>, &CaptureProvenance) {
        match range {
            CaptureRange::Captured { scalars, provenance: Some(origin) } => (scalars, origin),
            _ => panic!("expected original captured provenance"),
        }
    }

    fn captured_frames(ranges: &[CaptureRange]) -> (usize, usize) {
        let mut known = 0;
        let mut missing = 0;
        for range in ranges {
            match range {
                CaptureRange::Captured { scalars, provenance: Some(origin) } => {
                    assert_eq!(origin.frames() * CHANNELS, scalars.len());
                    known += origin.frames();
                }
                CaptureRange::Captured { scalars, provenance: None } => missing += scalars.len() / CHANNELS,
                CaptureRange::Generated { .. } => panic!("queue PCM became generated input"),
            }
        }
        (known, missing)
    }

    #[test]
    fn partial_mono_admission_keeps_the_accepted_native_frame_offsets() {
        let queue = CaptureQueue::new(8);
        let provenance = fixture_provenance(8);
        assert_eq!(queue.push_interleaved_with_provenance::<1>(
            &[1, 2, 3, 4, 5, 6, 7, 8], Some(&provenance), |first, accepted| {
                assert_eq!((first, accepted), (0, 8));
                assert_eq!(queue.len(), 0);
                assert_eq!(queue.provenance.write.load(Ordering::Acquire), 1);
            }), 8);
        let mut pcm = [0; 4];
        let (count, first) = pop_provenance(&queue, &mut pcm);
        assert_eq!(count, 4);
        assert_eq!(pcm, [1, 1, 2, 2]);
        let (range, origin) = known(&first[0]);
        assert_eq!(range, &(0..4));
        assert_eq!(origin, &provenance.slice_frames(0, 2).unwrap());
        let (count, second) = pop_provenance(&queue, &mut pcm);
        assert_eq!(count, 4);
        assert_eq!(pcm, [3, 3, 4, 4]);
        assert_eq!(known(&second[0]).1, &provenance.slice_frames(2, 2).unwrap());
        assert_eq!(queue.len(), 0);
    }

    #[test]
    fn provenance_pressure_preserves_pcm_and_marks_only_missing_receipts() {
        let queue = CaptureQueue::new(256);
        let mut expected = Vec::new();
        for index in 0..PROVENANCE_RECORDS + 3 {
            let pair = [index as i16 + 1, -(index as i16) - 1];
            expected.extend(pair);
            assert_eq!(queue.push_interleaved_with_provenance::<2>(
                &pair, Some(&fixture_provenance(1)), |_, _| {}), CHANNELS);
        }
        let mut pcm = vec![0; expected.len()];
        let (count, ranges) = pop_provenance(&queue, &mut pcm);
        assert_eq!(count, expected.len());
        assert_eq!(pcm, expected);
        assert_eq!(captured_frames(&ranges), (PROVENANCE_RECORDS, 3));
        assert_eq!(queue.provenance.read.load(Ordering::Acquire),
            queue.provenance.write.load(Ordering::Acquire));
    }

    #[test]
    fn publication_hook_discard_keeps_the_new_unpublished_receipt() {
        let queue = CaptureQueue::new(16);
        assert_eq!(queue.push_interleaved_with_provenance::<2>(
            &[1, 2, 3, 4], Some(&fixture_provenance(2)), |_, _| {}), 4);
        let next = fixture_provenance(2);
        assert_eq!(queue.push_interleaved_with_provenance::<2>(
            &[5, 6, 7, 8], Some(&next), |_, _| {
                queue.discard(usize::MAX);
                assert_eq!(queue.len(), 0);
            }), 4);
        let mut pcm = [0; 4];
        let (count, ranges) = pop_provenance(&queue, &mut pcm);
        assert_eq!(count, 4);
        assert_eq!(pcm, [5, 6, 7, 8]);
        assert_eq!(known(&ranges[0]).1, &next);
    }

    #[test]
    fn provenance_and_pcm_cursors_wrap_without_aliasing() {
        let queue = CaptureQueue::new(16);
        let start = u64::MAX - 3;
        queue.read.store(start, Ordering::Relaxed);
        queue.write.store(start, Ordering::Relaxed);
        queue.last_signal_end.store(start, Ordering::Relaxed);
        queue.provenance.read.store(u64::MAX - 1, Ordering::Relaxed);
        queue.provenance.write.store(u64::MAX - 1, Ordering::Relaxed);
        let first = fixture_provenance(2);
        let second = fixture_provenance(2);
        for (block, provenance) in [([1, 2, 3, 4], &first), ([5, 6, 7, 8], &second)] {
            assert_eq!(queue.push_interleaved_with_provenance::<2>(
                &block, Some(provenance), |_, _| {}), 4);
        }
        let mut pcm = [0; 8];
        let (count, ranges) = pop_provenance(&queue, &mut pcm);
        assert_eq!(count, 8);
        assert_eq!(pcm, [1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(known(&ranges[0]).1, &first);
        assert_eq!(known(&ranges[1]).1, &second);
        assert_eq!(queue.read_position(), 4);
        assert_eq!(queue.provenance.read.load(Ordering::Acquire), 0);
    }

    #[test]
    fn sparse_captured_zeroes_keep_capture_provenance() {
        let queue = CaptureQueue::new(8);
        queue.certify_idle(0, queue.idle_generation());
        let provenance = fixture_provenance(10);
        assert_eq!(queue.push_interleaved_with_provenance::<2>(
            &[0; 20], Some(&provenance), |_, _| {}), 20);
        assert_eq!(queue.stored_len(), 0);
        let mut pcm = [1; 20];
        let (count, ranges) = pop_provenance(&queue, &mut pcm);
        assert_eq!(count, 20);
        assert_eq!(pcm, [0; 20]);
        assert_eq!(known(&ranges[0]).1, &provenance);
    }

    #[test]
    fn malformed_span_retains_known_dependencies_as_unqualified() {
        let queue = CaptureQueue::new(8);
        let provenance = fixture_provenance(1);
        assert_eq!(queue.push_interleaved_with_provenance::<2>(
            &[1, 2, 3, 4, 5, 6], Some(&provenance), |_, _| {}), 6);
        let (count, ranges) = pop_provenance(&queue, &mut [0; 6]);
        assert_eq!(count, 6);
        assert_eq!(known(&ranges[0]).1, &provenance.unqualified_frames(3));
    }

    #[test]
    fn a_busy_metadata_reader_withholds_proof_without_changing_pcm() {
        let queue = CaptureQueue::new(8);
        assert_eq!(queue.push_interleaved_with_provenance::<2>(
            &[1, 2, 3, 4], Some(&fixture_provenance(2)), |_, _| {}), 4);
        let hold = claim(&queue.provenance.reading).unwrap();
        let mut pcm = [0; 4];
        let (count, ranges) = pop_provenance(&queue, &mut pcm);
        assert_eq!(count, 4);
        assert_eq!(pcm, [1, 2, 3, 4]);
        assert_eq!(captured_frames(&ranges), (0, 2));
        drop(hold);
        let next = fixture_provenance(1);
        assert_eq!(queue.push_interleaved_with_provenance::<2>(
            &[5, 6], Some(&next), |_, _| {}), 2);
        let (count, ranges) = pop_provenance(&queue, &mut pcm[..2]);
        assert_eq!(count, 2);
        assert_eq!(known(&ranges[0]).1, &next);
    }

    #[test]
    fn a_busy_metadata_writer_cannot_stall_or_relabel_capture() {
        let queue = CaptureQueue::new(8);
        let hold = claim(&queue.provenance.writing).unwrap();
        assert_eq!(queue.push_interleaved_with_provenance::<2>(
            &[1, 2, 3, 4], Some(&fixture_provenance(2)), |_, _| {}), 4);
        drop(hold);
        let mut pcm = [0; 4];
        let (count, ranges) = pop_provenance(&queue, &mut pcm);
        assert_eq!(count, 4);
        assert_eq!(pcm, [1, 2, 3, 4]);
        assert_eq!(captured_frames(&ranges), (0, 2));
    }

    #[test]
    fn a_mixed_callback_keeps_its_one_lane_onset_and_capture_origin_across_the_gap() {
        let q = CaptureQueue::new(16);
        let generation = q.idle_generation();
        assert_eq!(stereo(&q, &[0; 8]), 8);
        assert_eq!(q.pop(&mut [0; 4]), 4);
        q.certify_idle(q.read_cursor(), generation);

        let mut callback = [0; 28];
        callback[23] = -1;
        callback[24] = 87;
        assert_eq!(
            q.push_interleaved_with::<2>(&callback, |start, accepted| {
                assert_eq!((start, accepted), (8, 28));
            }),
            28
        );
        assert_eq!(q.stored_len(), 4 + 6);
        assert_eq!(q.len(), 4 + 28);
        assert_eq!(q.silent_prefix(), 0); // Four older dense zeroes still precede the gap.
        assert_eq!(q.pop(&mut [123; 4]), 4);
        assert_eq!(q.silent_prefix(), 22);
        q.discard(20);
        let mut mixed = [55; 8];
        assert_eq!(q.pop(&mut mixed), 8);
        assert_eq!(mixed, [0, 0, 0, -1, 87, 0, 0, 0]);
        assert_eq!(q.stored_len(), 0);
        assert_eq!(q.read_cursor(), 36);
    }

    #[test]
    fn delayed_proof_never_earns_idle_after_pending_signal_or_route_retirement() {
        let q = CaptureQueue::new(8);
        assert_eq!(stereo(&q, &[0; 4]), 4);
        assert_eq!(q.pop(&mut [0; 4]), 4);
        let through = q.read_cursor();
        let old = q.idle_generation();
        assert_eq!(stereo(&q, &[0, 1]), 2);
        q.certify_idle(through, old);
        assert_eq!(stereo(&q, &[0; 16]), 6);
        assert_eq!(q.stored_len(), 8);
        let mut received = [9; 8];
        assert_eq!(q.pop(&mut received), 8);
        assert_eq!(received, [0, 1, 0, 0, 0, 0, 0, 0]);

        let current = q.read_cursor();
        q.discard(usize::MAX);
        q.certify_idle(current, old);
        assert_eq!(stereo(&q, &[0; 12]), 8);
        assert_eq!(q.stored_len(), 8);
        q.discard(usize::MAX);
        let generation = q.idle_generation();
        q.certify_idle(q.read_cursor(), generation);
        assert_eq!(stereo(&q, &[0; 36]), 36);
        assert_eq!(q.stored_len(), 0);
        q.revoke_idle();
        assert_eq!(stereo(&q, &[0; 12]), 8);
        assert_eq!(q.silent_prefix(), 36);
        q.discard(usize::MAX);
        assert_eq!((q.len(), q.stored_len()), (0, 0));
    }

    #[test]
    fn a_stalled_sender_can_admit_a_whole_mono_onset_after_long_measured_silence() {
        let q = CaptureQueue::new(16);
        q.certify_idle(0, q.idle_generation());
        let total = 1024 * 14;
        for n in 0..1024 {
            assert_eq!(
                q.push_interleaved_with::<1>(&[0; 7], |start, written| {
                    assert_eq!((start, written), (n * 14, 14));
                }),
                14
            );
        }
        assert_eq!((q.silent_prefix(), q.stored_len()), (total, 0));
        let source = [1, -1, 32767, -32768, 1000, -2000, 3000, -4000];
        assert_eq!(
            q.push_interleaved_with::<1>(&source, |start, written| {
                assert_eq!((start, written), (total, 16));
            }),
            16
        );
        // A second onset cannot displace any of the full accepted first onset.
        assert_eq!(stereo(&q, &[9, -9]), 0);
        q.discard(total);
        assert_eq!(q.silent_prefix(), 0);
        let mut pcm = [0; 16];
        assert_eq!(q.pop(&mut pcm), 16);
        for (frame, sample) in pcm.chunks_exact(CHANNELS).zip(source) {
            assert_eq!(frame, [sample, sample]);
        }
    }

    #[test]
    fn discard_during_publication_retires_only_the_logically_visible_prefix() {
        let q = CaptureQueue::new(16);
        q.certify_idle(0, q.idle_generation());
        assert_eq!(stereo(&q, &[0; 24]), 24);
        // PCM for the onset and the extended gap are physically staged during
        // publish. The old logical boundary is the only visible snapshot.
        assert_eq!(
            q.push_interleaved_with::<2>(&[0, 0, 98, -37], |_, _| {
                assert_eq!(q.len(), 24);
                q.discard(usize::MAX);
                assert_eq!(q.len(), 0);
            }),
            4
        );
        let mut out = [9; 4];
        assert_eq!(q.pop(&mut out), 4);
        assert_eq!(out, [0, 0, 98, -37]);
        assert_eq!((q.len(), q.stored_len()), (0, 0));
    }

    #[test]
    fn rejected_input_never_retires_the_proof_for_an_accepted_zero_prefix() {
        let q = CaptureQueue::new(16);
        assert_eq!(stereo(&q, &[0; 16]), 16);
        let mut incoming = [0; 32 * 1024];
        incoming[4] = -1;
        assert_eq!(stereo(&q, &incoming), 0);
        let mut read = [7; 4];
        assert_eq!(q.pop(&mut read), 4);
        assert_eq!(read, [0; 4]);
        // Only the first four scalar zeroes were admitted. The one-LSB signal
        // belongs to the provider's rejected suffix; it will retry below.
        assert_eq!(stereo(&q, &incoming), 4);
        q.certify_idle(q.read_cursor(), q.idle_generation());
        assert_eq!(stereo(&q, &[0; 32]), 32);
        assert_eq!((q.stored_len(), q.len()), (16, 48));
        let mut original = [7; 48];
        assert_eq!(q.pop(&mut original), 48);
        assert_eq!(original, [0; 48]);

        assert_eq!(stereo(&q, &incoming[4..8]), 4);
        assert_eq!(q.pop(&mut read), 4);
        assert_eq!(read, [-1, 0, 0, 0]);
    }

    #[test]
    fn gap_and_timing_positions_wrap_without_reclassifying_dense_samples() {
        let q = CaptureQueue::new(8);
        let start = u64::MAX - 5;
        q.read.store(start, Ordering::Relaxed);
        q.write.store(start, Ordering::Relaxed);
        q.last_signal_end.store(start, Ordering::Relaxed);
        q.certify_idle(start as usize, q.idle_generation());
        assert_eq!(
            q.push_interleaved_with::<2>(&[0; 10], |at, _| assert_eq!(at, start as usize)),
            10
        );
        assert_eq!(
            q.push_interleaved_with::<2>(&[0, -1], |at, _| assert_eq!(at, 4)),
            2
        );
        q.discard(8);
        assert_eq!(q.silent_prefix(), 2);
        let mut out = [55; 4];
        assert_eq!(q.pop(&mut out), 4);
        assert_eq!(out, [0, 0, 0, -1]);
        assert_eq!(q.read_cursor(), 6);
    }
}
