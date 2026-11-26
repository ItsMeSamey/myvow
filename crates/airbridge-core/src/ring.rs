use std::sync::atomic::{AtomicI16, AtomicUsize, Ordering};

#[repr(align(64))]
struct Cursor(AtomicUsize);

/// One producer and one consumer; neither waits for the other or allocates.
pub(crate) struct SampleRing {
    samples: Box<[AtomicI16]>,
    mask: usize,
    read: Cursor,
    write: Cursor,
}

impl SampleRing {
    pub(crate) fn new(capacity: usize) -> Self {
        assert!(capacity.is_power_of_two());
        Self {
            samples: (0..capacity).map(|_| AtomicI16::new(0)).collect(),
            mask: capacity - 1,
            read: Cursor(AtomicUsize::new(0)),
            write: Cursor(AtomicUsize::new(0)),
        }
    }

    pub(crate) fn len(&self) -> usize {
        let read = self.read.0.load(Ordering::Acquire);
        self.write.0.load(Ordering::Acquire).wrapping_sub(read)
    }

    pub(crate) fn push(&self, input: &[i16]) -> usize {
        let start = self.write.0.load(Ordering::Relaxed);
        let read = self.read.0.load(Ordering::Acquire);
        let free = self.samples.len() - start.wrapping_sub(read);
        let count = input.len().min(free) & !1;
        for (index, sample) in input[..count].iter().enumerate() {
            self.samples[start.wrapping_add(index) & self.mask].store(*sample, Ordering::Relaxed);
        }
        self.write
            .0
            .store(start.wrapping_add(count), Ordering::Release);
        count
    }

    pub(crate) fn pop(&self, output: &mut [i16]) -> usize {
        let start = self.read.0.load(Ordering::Relaxed);
        let write = self.write.0.load(Ordering::Acquire);
        let count = output.len().min(write.wrapping_sub(start)) & !1;
        for (index, sample) in output[..count].iter_mut().enumerate() {
            *sample = self.samples[start.wrapping_add(index) & self.mask].load(Ordering::Relaxed);
        }
        self.read
            .0
            .store(start.wrapping_add(count), Ordering::Release);
        count
    }

    pub(crate) fn write_cursor(&self) -> usize {
        self.write.0.load(Ordering::Acquire)
    }

    pub(crate) fn discard_before(&self, floor: usize) {
        let start = self.read.0.load(Ordering::Relaxed);
        let distance = floor.wrapping_sub(start);
        if distance <= self.samples.len() {
            self.discard(distance);
        }
    }

    pub(crate) fn discard(&self, wanted: usize) {
        let start = self.read.0.load(Ordering::Relaxed);
        let write = self.write.0.load(Ordering::Acquire);
        let count = wanted.min(write.wrapping_sub(start)) & !1;
        self.read
            .0
            .store(start.wrapping_add(count), Ordering::Release);
    }
}
