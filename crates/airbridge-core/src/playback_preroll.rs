use crate::ring::SampleRing;
use crate::{CallbackGuard, Session, CHANNELS, PLAYOUT_TARGET_FRAMES, SAMPLE_RATE};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};

// Retain one normal priming reserve, bounded independently by PCM duration and age.
const MAX_AGE_NS: u64 = PLAYOUT_TARGET_FRAMES as u64 * 1_000_000_000 / SAMPLE_RATE as u64;

#[cfg(any(target_os = "linux", target_os = "android"))]
fn now_ns() -> u64 {
    // Linux's monotonic clock pauses through suspend. Queued sound must age while asleep.
    let now = rustix::time::clock_gettime(rustix::time::ClockId::Boottime);
    now.tv_sec as u64 * 1_000_000_000 + now.tv_nsec as u64
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn now_ns() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64
}

#[derive(Clone, Copy)]
struct Mark {
    time: u64,
    write: usize,
}

#[derive(Clone, Copy)]
struct Window {
    epoch: u64,
    previous: Mark,
    recent: Mark,
}

impl Window {
    fn new(epoch: u64, time: u64, write: usize) -> Self {
        let mark = Mark { time, write };
        Self {
            epoch,
            previous: mark,
            recent: mark,
        }
    }

    fn trim(&mut self, ring: &SampleRing, epoch: u64, now: u64) {
        let write = ring.write_cursor();
        if self.epoch != epoch || now < self.recent.time {
            *self = Self::new(epoch, now, write);
        }
        if now - self.recent.time >= MAX_AGE_NS / 2 {
            self.previous = self.recent;
            self.recent = Mark { time: now, write };
        }
        // Samples following this cursor were published during the eligible interval.
        // After a long scheduling gap, neither old cursor proves freshness.
        let oldest = if now - self.previous.time <= MAX_AGE_NS {
            self.previous.write
        } else {
            self.recent.write
        };
        let keep = write
            .wrapping_sub(oldest)
            .min(PLAYOUT_TARGET_FRAMES * CHANNELS);
        ring.discard_before(write.wrapping_sub(keep));
    }
}

/// A short PCM reserve for one selected speaker while its native stream opens.
/// Maintain it on the output worker and immediately before the first device write.
/// Dropping it releases only the book-keeping; the fresh reserve stays playable.
pub struct PlaybackPreroll {
    shared: Weak<crate::Shared>,
    window: Window,
    callback_deadline_ns: AtomicU64,
}

impl Session {
    pub fn begin_playback_preroll(&self) -> PlaybackPreroll {
        let now = now_ns();
        self.reset_playback();
        let shared = &self.inner;
        let window = Window::new(
            shared.playout.recovery_epoch(),
            now,
            shared.playback_floor.load(Ordering::Acquire),
        );
        PlaybackPreroll {
            shared: Arc::downgrade(shared),
            window,
            callback_deadline_ns: AtomicU64::new(0),
        }
    }
}

impl PlaybackPreroll {
    /// Returns false if another reader owns the PCM cursor or the session ended.
    /// A first speaker callback must stay silent and retry when this returns false.
    pub fn maintain(&mut self) -> bool {
        Self::trim(&self.shared, &mut self.window)
    }

    /// Check freshness at the first actual write, including a slow native device start.
    pub fn finish(&self) -> bool {
        Self::trim(&self.shared, &mut self.window.clone())
    }

    /// Call on serial device callbacks until the renderer first supplies PCM.
    /// Regular callbacks let the renderer prime a short clip. A stalled start
    /// must prove that retained samples are still fresh before they can play.
    pub fn prepare_callback(&self, frames: usize) -> bool {
        let now = now_ns();
        let deadline = self.callback_deadline_ns.load(Ordering::Relaxed);
        if (deadline == 0 || now > deadline) && !self.finish() {
            self.callback_deadline_ns.store(0, Ordering::Relaxed);
            return false;
        }
        let duration = (frames as u64).saturating_mul(1_000_000_000) / u64::from(SAMPLE_RATE);
        self.callback_deadline_ns.store(
            now.saturating_add(duration).saturating_add(MAX_AGE_NS),
            Ordering::Relaxed,
        );
        true
    }

    fn trim(engine: &Weak<crate::Shared>, window: &mut Window) -> bool {
        let Some(shared) = engine.upgrade() else {
            return false;
        };
        let Some(_guard) = CallbackGuard::acquire(&shared.playback_reading) else {
            return false;
        };
        shared
            .playback
            .discard_before(shared.playback_floor.load(Ordering::Acquire));
        window.trim(&shared.playback, shared.playout.recovery_epoch(), now_ns());
        #[cfg(feature = "audio-latency")]
        shared
            .latency
            .playback
            .discard_before(shared.playback.read_cursor());
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::playout::{Playout, BUFFER_SAMPLES};

    fn pcm(pair: [i16; CHANNELS], frames: usize) -> Vec<i16> {
        pair.repeat(frames)
    }

    fn put(ring: &SampleRing, input: &[i16]) {
        assert_eq!(ring.push_with(input, |_, _| {}), input.len());
    }

    #[test]
    fn a_fast_open_renders_post_boundary_stereo_on_its_first_pull() {
        let ring = SampleRing::new(BUFFER_SAMPLES);
        put(&ring, &pcm([-1111, -1111], 240));
        let mut window = Window::new(9, 0, ring.write_cursor());
        let playout = Playout::new();
        playout.request_reset();
        let sound = pcm([2300, -3100], PLAYOUT_TARGET_FRAMES);
        let half = sound.len() / 2;
        put(&ring, &sound[..half]);
        window.trim(&ring, 9, 8_000_000);
        put(&ring, &sound[half..]);
        window.trim(&ring, 9, 16_000_000);
        playout.apply_reset();
        let mut output = vec![0; sound.len()];
        assert_eq!(
            playout
                .render(&ring, &mut output, PLAYOUT_TARGET_FRAMES)
                .samples,
            sound.len()
        );
        assert_eq!(output, sound);
    }

    #[test]
    fn stale_pcm_expires_during_a_long_open_even_with_no_new_audio() {
        let ring = SampleRing::new(BUFFER_SAMPLES);
        let mut window = Window::new(1, 0, ring.write_cursor());
        put(&ring, &pcm([1900, -2800], 480));
        window.trim(&ring, 1, 8_000_000);
        for time in [12_000_000, 18_000_000, 25_000_000] {
            window.trim(&ring, 1, time);
        }
        assert_eq!(ring.len(), 0, "old sub-prime audio cannot play upon reopen");
        put(&ring, &pcm([1100, 1200], 960));
        window.trim(&ring, 1, 86_400_000_000_000);
        assert_eq!(
            ring.len(),
            0,
            "a suspended worker cannot establish freshness"
        );
        let sound = pcm([3400, -2700], 960);
        put(&ring, &sound);
        window.trim(&ring, 1, 86_400_002_000_000);
        let mut out = vec![0; sound.len()];
        assert_eq!(ring.pop(&mut out), out.len());
        assert_eq!(out, sound);
    }

    #[test]
    fn preroll_caps_a_published_burst_and_a_new_generation_cannot_replay_it() {
        let ring = SampleRing::new(BUFFER_SAMPLES);
        let mut window = Window::new(10, 0, 0);
        put(&ring, &pcm([430, -981], 960));
        let newest = pcm([2112, -3570], PLAYOUT_TARGET_FRAMES);
        put(&ring, &newest);
        window.trim(&ring, 10, 1_000_000);
        assert_eq!(ring.len(), newest.len());
        let mut peek = vec![0; newest.len()];
        assert_eq!(ring.pop(&mut peek), peek.len());
        assert_eq!(peek, newest);
        put(&ring, &newest);
        window.trim(&ring, 11, 2_000_000);
        assert_eq!(ring.len(), 0);
    }
}
