//! Single-producer capture FIFO with one lossless, sparse run of stereo zeroes.
use crate::{ring::SampleRing, CHANNELS};
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

const MAX_PENDING: u64 = (isize::MAX as u64) & !1;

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
        let read = self.read.load(Ordering::Relaxed);
        let count = self.write.load(Ordering::Acquire).wrapping_sub(read) as usize;
        let count = count.min(out.len()) & !1;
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
        self.read
            .store(read.wrapping_add(count as u64), Ordering::Release);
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
        self.read
            .store(read.wrapping_add(count as u64), Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stereo(queue: &CaptureQueue, data: &[i16]) -> usize {
        queue.push_interleaved_with::<2>(data, |_, _| {})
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
