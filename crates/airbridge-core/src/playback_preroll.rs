use crate::ring::SampleRing;
use crate::{CallbackGuard, Session, CHANNELS, PLAYOUT_TARGET_FRAMES, SAMPLE_RATE};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};

// Retain one normal priming reserve, bounded independently by PCM duration and age.
const MAX_AGE_NS: u64 = PLAYOUT_TARGET_FRAMES as u64 * 1_000_000_000 / SAMPLE_RATE as u64;

#[cfg(any(target_os = "linux", target_os = "android"))]
fn platform_now_ns() -> u64 {
    // Linux's monotonic clock pauses through suspend. Queued sound must age while asleep.
    let now = rustix::time::clock_gettime(rustix::time::ClockId::Boottime);
    now.tv_sec as u64 * 1_000_000_000 + now.tv_nsec as u64
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn platform_now_ns() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64
}

#[cfg(test)]
thread_local! { static TEST_NOW_NS: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) }; }

#[cfg(test)]
pub(crate) fn set_test_now_ns(now: Option<u64>) {
    TEST_NOW_NS.with(|clock| clock.set(now));
}

fn now_ns() -> u64 {
    #[cfg(test)]
    if let Some(now) = TEST_NOW_NS.with(|clock| clock.get()) {
        return now;
    }
    platform_now_ns()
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

/// Initial live-join authority for one actual native output stream.
/// Retire it when that stream leaves the current endpoint, even if an outer
/// preroll token survives. It never grants maintenance after source playback.
#[cfg(feature = "audio-latency")]
pub struct PlaybackStartup {
    shared: Weak<crate::Shared>,
    generation: u64,
    armed_route: Option<u64>,
    retired: bool,
}

#[cfg(feature = "audio-latency")]
impl Session {
    /// Call once for each newly activated native output stream, not each poll.
    pub fn begin_playback_startup(&self) -> PlaybackStartup {
        let shared = &self.inner;
        let _publication = shared.playback_publication.lock().unwrap();
        let generation = shared
            .playback_startup_generation
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1);
        PlaybackStartup {
            shared: Arc::downgrade(shared),
            generation,
            armed_route: None,
            retired: false,
        }
    }
}

#[cfg(feature = "audio-latency")]
impl PlaybackStartup {
    fn current(&self, shared: &crate::Shared, preroll: &PlaybackPreroll) -> bool {
        !self.retired
            && Weak::ptr_eq(&self.shared, &preroll.shared)
            && shared.playback_startup_generation.load(Ordering::Acquire) == self.generation
            && !shared.playback_source_claimed.load(Ordering::Acquire)
            && shared.connected.load(Ordering::Acquire)
            && !shared.stopped.load(Ordering::Acquire)
    }

    /// Arm only after this native stream successfully submitted a source-free
    /// initial-prime write, using that immediate same-stream read receipt.
    /// Default, conflicted and foreign timing cannot arm.
    /// A fresh valid write can renew the current stream after a peer-route reset;
    /// renewal seeds bookkeeping only and never moves the PCM cursor.
    pub fn arm(&mut self, preroll: &mut PlaybackPreroll, timing: crate::PlaybackTiming) -> bool {
        if !timing.startup_eligible || timing.samples != 0 {
            return false;
        }
        let Some(shared) = self.shared.upgrade() else {
            return false;
        };
        let Some(_read) = CallbackGuard::acquire(&shared.playback_reading) else {
            return false;
        };
        let Ok(_publication) = shared.playback_publication.try_lock() else {
            return false;
        };
        if !self.current(&shared, preroll)
            || timing.session != shared.timing_session
            || timing.route_epoch != shared.playout.recovery_epoch()
        {
            return false;
        }
        if self.armed_route == Some(timing.route_epoch)
            && preroll.window.epoch == timing.route_epoch
        {
            return true;
        }
        preroll.window = Window::new(timing.route_epoch, now_ns(), shared.playback.write_cursor());
        self.armed_route = Some(timing.route_epoch);
        true
    }

    /// Additional maintenance while a successfully primed native stream reports
    /// zero writable frames. It never renews callback grace or adopts a new route.
    /// Pre-audible PCM may be deliberately retired to keep initial playback live.
    pub fn maintain(&mut self, preroll: &mut PlaybackPreroll) -> bool {
        let now = now_ns();
        let deadline = preroll.callback_deadline_ns.load(Ordering::Relaxed);
        if deadline != 0 && now <= deadline {
            return false;
        }
        let Some(shared) = self.shared.upgrade() else {
            return false;
        };
        let Some(_read) = CallbackGuard::acquire(&shared.playback_reading) else {
            return false;
        };
        let Ok(_publication) = shared.playback_publication.try_lock() else {
            return false;
        };
        let route = shared.playout.recovery_epoch();
        if !self.current(&shared, preroll)
            || self.armed_route != Some(route)
            || preroll.window.epoch != route
            || now < preroll.window.recent.time
        {
            return false;
        }
        // This check under both ownership guards is the claim boundary. A later
        // retirement can invalidate future work, never successor-route PCM: the
        // producer/reset cannot publish it until this publication guard releases.
        let before = shared.playback.read_cursor();
        shared
            .playback
            .discard_before(shared.playback_floor.load(Ordering::Acquire));
        preroll.window.trim(&shared.playback, route, now);
        let after = shared.playback.read_cursor();
        shared
            .audio_evidence
            .render_startup_discarded_frames
            .fetch_add(
                (after.wrapping_sub(before) / CHANNELS) as u64,
                Ordering::Relaxed,
            );
        shared.latency.playback.discard_before(after);
        true
    }

    /// Retire only this stream's generation; a late old Drop cannot revoke its successor.
    pub fn retire(&mut self) {
        if !self.retired {
            if let Some(shared) = self.shared.upgrade() {
                let _publication = shared.playback_publication.lock().unwrap();
                let _ = shared.playback_startup_generation.compare_exchange(
                    self.generation,
                    self.generation.wrapping_add(1),
                    Ordering::AcqRel,
                    Ordering::Acquire,
                );
            }
            self.retired = true;
            self.armed_route = None;
        }
    }
}

#[cfg(feature = "audio-latency")]
impl Drop for PlaybackStartup {
    fn drop(&mut self) {
        self.retire();
    }
}

#[cfg(all(test, feature = "audio-latency"))]
pub(crate) fn startup_test_session() -> Session {
    let session = Session::start(crate::Config {
        bind: "127.0.0.1:0".parse().unwrap(),
        mode: crate::Mode::Host,
        key: crate::PairingKey::generate().unwrap(),
    })
    .unwrap();
    session.shutdown(); // Join workers; subsequent ingress is deterministic.
    session.inner.connected.store(true, Ordering::Release);
    session.inner.stopped.store(false, Ordering::Release);
    session
}

#[cfg(all(test, feature = "audio-latency"))]
mod startup_tests;
