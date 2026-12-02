use std::sync::atomic::{fence, AtomicU64, Ordering};
use std::sync::Mutex;

const MAX_SAMPLE_AGE_NS: u64 = 250_000_000;
const MAX_COUNTER_BRACKET_NS: u64 = 5_000_000;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct DeviceConfig {
    pub(super) performance_mode: i32,
    pub(super) sharing_mode: i32,
    pub(super) burst_frames: i32,
    pub(super) capacity_frames: i32,
    pub(super) callback_frames: Option<i32>,
}

#[derive(Clone, Copy)]
pub(super) struct DeviceCounters {
    pub(super) read_before: i64,
    pub(super) written: i64,
    pub(super) read_after: i64,
    pub(super) xrun_before: i32,
    pub(super) xrun_after: i32,
    pub(super) started_ns: u64,
    pub(super) finished_ns: u64,
}

impl DeviceCounters {
    pub(super) fn timely(&self) -> bool {
        self.started_ns != 0
            && self
                .finished_ns
                .checked_sub(self.started_ns)
                .is_some_and(|span| span <= MAX_COUNTER_BRACKET_NS)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct DeviceSample {
    route: u64,
    observed_ns: u64,
    config: DeviceConfig,
    buffer_frames: i32,
    queue_frames: Option<(u32, u32)>,
    cursors_advancing: bool,
    pub(super) xruns: Option<u32>,
    pub(super) shortfall: Option<OutputShortfallSample>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct OutputShortfallSample {
    since_ns: u64,
    scope: (u64, u64),
    frames: u64,
}

impl OutputShortfallSample {
    fn age(self, scope: (u64, u64), now_ns: u64) -> Option<u64> {
        let age = now_ns.checked_sub(self.since_ns)?;
        (self.frames != 0 && self.since_ns != 0 && self.scope == scope && age <= MAX_SAMPLE_AGE_NS)
            .then_some(age)
    }

    fn missing(self) -> u32 {
        (self.frames >> 32) as u32 - self.frames as u32
    }
}

/// The stream worker supplies a conservative monotonic window bound. The one
/// serial output callback publishes its worst pair without calling the clock.
#[derive(Default)]
pub(super) struct OutputShortfallWindow {
    since_ns: AtomicU64,
    sequence: AtomicU64,
    sample_since_ns: AtomicU64,
    link: AtomicU64,
    epoch: AtomicU64,
    frames: AtomicU64,
}

impl OutputShortfallWindow {
    pub(super) fn begin(&self, since_ns: u64) {
        self.since_ns.store(since_ns, Ordering::Release);
    }

    pub(super) fn window_start(&self) -> u64 {
        self.since_ns.load(Ordering::Acquire)
    }

    pub(super) fn record(&self, since_ns: u64, scope: (u64, u64), requested: u32, furnished: u32) {
        if since_ns == 0 || requested <= furnished {
            return;
        }
        let current = self.load();
        if current.since_ns == since_ns
            && current.scope == scope
            && current.missing() >= requested - furnished
        {
            return;
        }
        self.sequence.fetch_add(1, Ordering::Relaxed);
        fence(Ordering::Release);
        self.sample_since_ns.store(since_ns, Ordering::Relaxed);
        self.link.store(scope.0, Ordering::Relaxed);
        self.epoch.store(scope.1, Ordering::Relaxed);
        self.frames.store(
            u64::from(requested) << 32 | u64::from(furnished),
            Ordering::Relaxed,
        );
        self.sequence.fetch_add(1, Ordering::Release);
    }

    fn load(&self) -> OutputShortfallSample {
        OutputShortfallSample {
            since_ns: self.sample_since_ns.load(Ordering::Relaxed),
            scope: (
                self.link.load(Ordering::Relaxed),
                self.epoch.load(Ordering::Relaxed),
            ),
            frames: self.frames.load(Ordering::Relaxed),
        }
    }

    pub(super) fn snapshot(&self, scope: (u64, u64), now_ns: u64) -> Option<OutputShortfallSample> {
        let sequence = self.sequence.load(Ordering::Acquire);
        if !sequence.is_multiple_of(2) {
            return None;
        }
        let sample = self.load();
        fence(Ordering::Acquire);
        if self.sequence.load(Ordering::Relaxed) != sequence {
            return None;
        }
        sample.age(scope, now_ns).map(|_| sample)
    }
}

#[derive(Default)]
pub(super) struct DeviceSampler {
    last_read: i64,
    last_written: i64,
    last_xruns: u32,
    cursor_reset: bool,
    xrun_reset: bool,
}

impl DeviceSampler {
    pub(super) fn observe(
        &mut self,
        route: u64,
        config: DeviceConfig,
        buffer_frames: i32,
        counters: DeviceCounters,
    ) -> DeviceSample {
        if let (Ok(before), Ok(after)) = (
            u32::try_from(counters.xrun_before),
            u32::try_from(counters.xrun_after),
        ) {
            self.xrun_reset |= before < self.last_xruns || after < before;
            if !self.xrun_reset {
                self.last_xruns = after;
            }
        }
        let xruns = (!self.xrun_reset && counters.xrun_before >= 0 && counters.xrun_after >= 0)
            .then_some(self.last_xruns);
        // Bracket the write cursor with reads because either endpoint can
        // advance between calls.
        let positions_known =
            counters.read_before >= 0 && counters.read_after >= 0 && counters.written >= 0;
        if positions_known {
            self.cursor_reset |= counters.read_before < self.last_read
                || counters.read_after < counters.read_before
                || counters.written < self.last_written;
        }
        let forward = positions_known && !self.cursor_reset;
        let cursors_advancing =
            forward && counters.read_after > self.last_read && counters.written > self.last_written;
        if forward {
            self.last_read = counters.read_after;
            self.last_written = counters.written;
        }
        let queue_frames = if forward
            && counters.read_after <= counters.written
            && xruns.is_some()
            && counters.xrun_before == counters.xrun_after
            && counters.timely()
        {
            u32::try_from(counters.written - counters.read_after)
                .ok()
                .zip(u32::try_from(counters.written - counters.read_before).ok())
        } else {
            None
        };
        DeviceSample {
            route,
            observed_ns: counters.started_ns,
            config,
            buffer_frames,
            queue_frames,
            cursors_advancing,
            xruns,
            shortfall: None,
        }
    }
}

#[derive(Clone, Copy)]
struct OutputPoll {
    time_ns: u64,
    frames: u64,
    last_short: u64,
    xruns: u32,
}

struct OwnedBuffer {
    floor: i32,
    size: i32,
    // A device xrun after a downstep restores the last size known to work.
    trial: Option<BufferTrial>,
}

#[derive(Clone, Copy)]
struct BufferTrial {
    previous_size: i32,
    starting_xruns: u32,
    settled: bool,
}

/// Tune the device buffer on the stream worker, using fully supplied callback
/// intervals to distinguish device underruns from a shortage of decoded audio.
pub(super) struct OutputBufferTuner {
    opened_frames: i32,
    previous: Option<OutputPoll>,
    last_underrun_ns: Option<u64>,
    growth_limited: bool,
    owned: Option<OwnedBuffer>,
    clean_since_ns: Option<u64>,
    lowering_blocked: bool,
}

impl OutputBufferTuner {
    pub(super) fn new(opened_frames: i32) -> Self {
        Self {
            opened_frames,
            previous: None,
            last_underrun_ns: None,
            growth_limited: false,
            owned: None,
            clean_since_ns: None,
            lowering_blocked: false,
        }
    }

    pub(super) fn observe(
        &mut self,
        sample: DeviceSample,
        // Completed frames and the end of the most recent incompletely supplied callback.
        progress: Option<(u64, u64)>,
        protection: u8,
        mut resize: impl FnMut(i32) -> i32,
    ) -> Option<i32> {
        let now = sample.observed_ns;
        if sample.buffer_frames > 0
            && self
                .owned
                .as_ref()
                .is_some_and(|owned| owned.size != sample.buffer_frames)
        {
            // An external resize invalidates the amount that this tuner owns.
            self.owned = None;
            self.clean_since_ns = None;
        }
        let current = progress
            .zip(sample.xruns)
            .map(|((frames, last_short), xruns)| OutputPoll {
                time_ns: now,
                frames,
                last_short,
                xruns,
            });
        if let Some((trial, poll)) = self
            .owned
            .as_ref()
            .and_then(|owned| owned.trial)
            .zip(current)
        {
            let underrun = poll.xruns > trial.starting_xruns;
            if sample.buffer_frames > 0 && (underrun || (protection >= 100 && !trial.settled)) {
                self.lowering_blocked |= underrun;
                self.clean_since_ns = None;
                self.previous = current;
                self.last_underrun_ns = None;
                let actual = resize(trial.previous_size);
                if let Some(owned) = self.owned.as_mut() {
                    owned.trial = None;
                    if actual > sample.buffer_frames && actual <= trial.previous_size {
                        owned.size = actual;
                    } else {
                        self.owned = None;
                    }
                }
                // Keep a vendor that rounds upward within the growth budget.
                // Otherwise try to recover the size that was just read back.
                let limit = self.growth_limit(sample).min(sample.config.capacity_frames);
                if actual > limit || (actual > 0 && actual < sample.buffer_frames) {
                    self.growth_limited = true;
                    self.lowering_blocked = true;
                    let restored = resize(sample.buffer_frames);
                    return Some(if restored > 0 { restored } else { actual });
                }
                return (actual > 0).then_some(actual);
            }
        }
        let previous = std::mem::replace(&mut self.previous, current);
        let eligible = current.zip(previous).filter(|(current, prev)| {
            now > prev.time_ns
                && now - prev.time_ns <= MAX_SAMPLE_AGE_NS
                && current.frames > prev.frames
                // Isolated pulls separated by long silence do not establish active playback.
                && current.frames - prev.frames >= (now - prev.time_ns) * u64::from(airbridge_core::SAMPLE_RATE) / 2_000_000_000
                && current.last_short <= prev.frames
                && current.xruns >= prev.xruns
        });
        let Some((current, previous)) = eligible else {
            self.last_underrun_ns = None;
            self.clean_since_ns = None;
            return None;
        };
        if current.xruns == previous.xruns {
            return self.release_headroom(
                sample,
                protection,
                previous.time_ns,
                current.xruns,
                resize,
            );
        }
        self.clean_since_ns = None;
        if self.growth_limited {
            return None;
        }
        if self
            .last_underrun_ns
            .take()
            .is_none_or(|last| now - last > 1_000_000_000)
        {
            self.last_underrun_ns = Some(now);
            return None;
        }

        // Limit requested headroom to two additional bursts or 10 ms at the
        // negotiated 48 kHz, whichever is less. The platform chooses the actual size.
        let burst = sample.config.burst_frames;
        let delay_limit = self.growth_limit(sample);
        let limit = delay_limit.min(sample.config.capacity_frames);
        let size = sample.buffer_frames;
        let next = size.saturating_add(burst);
        if burst <= 0 || self.opened_frames <= 0 || size <= 0 || size >= limit || next > delay_limit
        {
            return None;
        }
        let actual = resize(next.min(limit));
        if actual > 0 && (actual < size || actual > limit) {
            // A vendor can round a request. Restore the previously supported size.
            self.growth_limited = true;
            self.lowering_blocked = true;
            let restored = resize(size);
            return Some(if restored > 0 { restored } else { actual });
        }
        // Some devices clamp below their advertised capacity or reject runtime changes.
        // A successful no-change response caps upward requests. It leaves
        // previously accepted, still-owned growth eligible for a clean downstep.
        self.growth_limited = actual <= size;
        self.lowering_blocked |= actual <= 0;
        if actual > size {
            let floor = self
                .owned
                .as_ref()
                .map_or(size.max(self.opened_frames), |owned| owned.floor);
            self.owned = Some(OwnedBuffer {
                floor,
                size: actual,
                trial: None,
            });
        }
        (actual > 0).then_some(actual)
    }

    fn growth_limit(&self, sample: DeviceSample) -> i32 {
        let extra = sample
            .config
            .burst_frames
            .saturating_mul(2)
            .min(airbridge_core::SAMPLE_RATE as i32 / 100);
        self.opened_frames.saturating_add(extra)
    }

    pub(super) fn qualifying_reduction(&self, protection: u8) -> bool {
        protection < 100
            && !self.lowering_blocked
            && self
                .owned
                .as_ref()
                .is_some_and(|owned| owned.size > owned.floor)
    }

    fn release_headroom(
        &mut self,
        sample: DeviceSample,
        protection: u8,
        interval_start: u64,
        xruns: u32,
        mut resize: impl FnMut(i32) -> i32,
    ) -> Option<i32> {
        let owned = self.owned.as_mut()?;
        let size = sample.buffer_frames;
        let burst = sample.config.burst_frames;
        if self.lowering_blocked
            || size != owned.size
            || size < owned.floor
            || size > sample.config.capacity_frames
            || burst <= 0
        {
            self.clean_since_ns = None;
            return None;
        }
        let next = size.saturating_sub(burst).max(owned.floor);
        // An elevated buffer can be hiding short scheduling stalls. Even while
        // xrun-free, keep enough PCM for one burst after giving this headroom back.
        let required = (size - next).saturating_add(burst);
        let slack = sample
            .queue_frames
            .is_some_and(|(low, _)| i64::from(low) >= i64::from(required));
        if !sample.cursors_advancing || !slack {
            self.clean_since_ns = None;
            return None;
        }
        let clean_since = *self.clean_since_ns.get_or_insert(interval_start);
        let clean = sample.observed_ns - clean_since;
        if clean >= 15_000_000_000 {
            if let Some(trial) = &mut owned.trial {
                // Restoring maximum protection only cancels an unfinished probe.
                // A real xrun can still retract a settled reduction immediately.
                trial.settled = true;
            }
        }
        // At the trial sampling cadence a full sweep past a 4 ms scheduling
        // trough recurring once per second takes about 31 seconds.
        let wait_ns = (32_000 + 600 * u64::from(protection)) * 1_000_000;
        if size == next || protection >= 100 || clean < wait_ns {
            return None;
        }
        self.clean_since_ns = None;
        let actual = resize(next);
        if actual >= next && actual < size {
            owned.size = actual;
            owned.trial = Some(BufferTrial {
                previous_size: size,
                starting_xruns: xruns,
                settled: false,
            });
            return Some(actual);
        }
        self.lowering_blocked = true;
        if actual > 0 && actual != size {
            self.owned = None;
            let restored = resize(size);
            return Some(if restored > 0 { restored } else { actual });
        }
        (actual > 0).then_some(actual)
    }
}

/// The stream worker and diagnostic reader are the only users of this mutex.
/// An error callback invalidates its route with one atomic operation.
#[derive(Default)]
pub(super) struct DeviceSampleCache {
    sample: Mutex<Option<DeviceSample>>,
    failed_route: AtomicU64,
}

impl DeviceSampleCache {
    pub(super) fn publish(&self, sample: DeviceSample) {
        if let Ok(mut cached) = self.sample.try_lock() {
            *cached = Some(sample);
        }
    }

    pub(super) fn fail_route(&self, route: u64) {
        self.failed_route.fetch_max(route, Ordering::Release);
    }

    pub(super) fn route_live(&self, sample: DeviceSample) -> bool {
        sample.route > self.failed_route.load(Ordering::Acquire)
    }

    pub(super) fn snapshot(&self, now_ns: u64) -> Option<(DeviceSample, u64)> {
        let sample = (*self.sample.try_lock().ok()?)?;
        let age = now_ns.checked_sub(sample.observed_ns)?;
        (self.route_live(sample) && sample.observed_ns != 0 && age <= MAX_SAMPLE_AGE_NS)
            .then_some((sample, age))
    }
}

impl DeviceSample {
    pub(super) fn append_shortfall(self, scope: (u64, u64), now_ns: u64, out: &mut String) {
        use std::fmt::Write;

        let Some(sample) = self.shortfall else { return };
        let Some(age) = sample.age(scope, now_ns) else {
            return;
        };
        let requested = sample.frames >> 32;
        let furnished = sample.frames as u32;
        let _ = write!(
            out,
            " aaudio_output_shortfall_requested_frames={requested} \
             aaudio_output_shortfall_furnished_frames={furnished} \
             aaudio_output_shortfall_link_generation={} aaudio_output_shortfall_age_upper_us={}",
            sample.scope.0,
            age.div_ceil(1_000),
        );
    }

    /// Queue bounds are route-local occupancy inferred from AAudio cursors.
    pub(super) fn append(self, prefix: &str, age_ns: u64, out: &mut String) {
        use std::fmt::Write;

        let (queue_low, queue_high) = self
            .queue_frames
            .map_or((-1, -1), |(low, high)| (i64::from(low), i64::from(high)));
        let DeviceConfig {
            performance_mode,
            sharing_mode,
            burst_frames,
            capacity_frames,
            callback_frames,
        } = self.config;
        let route = self.route;
        let buffer_frames = self.buffer_frames;
        let xruns = self.xruns.map_or(-1, i64::from);
        let age_us = age_ns / 1_000;
        let _ = write!(
            out,
            " {prefix}_route={route} {prefix}_performance_mode={performance_mode} \
             {prefix}_sharing_mode={sharing_mode} {prefix}_burst_frames={burst_frames} \
             {prefix}_capacity_frames={capacity_frames} {prefix}_buffer_frames={buffer_frames} \
             {prefix}_queue_lower_frames={queue_low} {prefix}_queue_upper_frames={queue_high} \
             {prefix}_xruns={xruns} {prefix}_sample_age_us={age_us}"
        );
        if let Some(frames) = callback_frames {
            // AAUDIO_UNSPECIFIED is zero. A negative readback is unknown.
            let _ = write!(out, " {prefix}_callback_frames={}", frames.max(-1));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn counters() -> DeviceCounters {
        DeviceCounters {
            read_before: 80,
            written: 160,
            read_after: 96,
            xrun_before: 3,
            xrun_after: 3,
            started_ns: 100_000_000,
            finished_ns: 101_000_000,
        }
    }

    fn speaker_sample(window: u32, xruns: Option<u32>) -> DeviceSample {
        DeviceSample {
            route: 1,
            observed_ns: (u64::from(window) + 1) * 125_000_000,
            config: DeviceConfig {
                burst_frames: 192,
                capacity_frames: 1_536,
                callback_frames: Some(0),
                ..DeviceConfig::default()
            },
            buffer_frames: 384,
            queue_frames: None,
            cursors_advancing: true,
            xruns,
            shortfall: None,
        }
    }

    #[test]
    fn hardware_growth_requires_recent_repeated_underruns_and_sustained_full_pcm() {
        for fault in [
            "partial", "sparse", "unknown", "overlap", "stalled", "rollback", "isolated",
        ] {
            let mut tuner = OutputBufferTuner::new(384);
            let mut frames = 0;
            let mut last_short = 0;
            for window in 0..4 {
                frames += if fault == "sparse" && window == 2 {
                    192
                } else {
                    6_000
                };
                if fault == "partial" && window == 2 {
                    last_short = frames - 100;
                }
                let mut xruns = Some(if window == 0 {
                    7
                } else if window < 3 || fault == "isolated" {
                    8
                } else {
                    9
                });
                if window == 2 && fault == "unknown" {
                    xruns = None;
                }
                if window == 2 && fault == "rollback" {
                    xruns = Some(0);
                }
                let mut sample = speaker_sample(window, xruns);
                if window >= 2 && fault == "stalled" {
                    sample.observed_ns += MAX_SAMPLE_AGE_NS;
                }
                let progress =
                    (!(window == 2 && fault == "overlap")).then_some((frames, last_short));
                assert_eq!(
                    tuner.observe(sample, progress, 100, |_| panic!("{fault}")),
                    None
                );
            }
        }
        for (second_window, expected) in [(9, Some(576)), (10, None)] {
            let mut tuner = OutputBufferTuner::new(384);
            for window in 0..=second_window {
                let xruns = u32::from(window >= 1) + u32::from(window == second_window);
                let actual = tuner.observe(
                    speaker_sample(window, Some(xruns)),
                    Some((6_000 * u64::from(window), 0)),
                    100,
                    |n| n,
                );
                assert_eq!(
                    actual,
                    if window == second_window {
                        expected
                    } else {
                        None
                    }
                );
            }
        }
    }

    #[test]
    fn buffer_requests_follow_actual_size_and_respect_device_and_latency_limits() {
        for (opened, burst, capacity, clamp, expected) in [
            (384, 192, 1536, 1536, vec![576, 768]),
            (384, 192, 520, 1536, vec![520]),
            (384, 192, 1536, 384, vec![576]),
            (384, 192, 1536, -1, vec![576]),
            (1920, 960, 8000, 8000, vec![]),
            (0, 192, 1536, 1536, vec![]),
            (384, 0, 1536, 1536, vec![]),
        ] {
            let mut tuner = OutputBufferTuner::new(opened);
            let mut buffer_frames = opened;
            let mut calls = vec![];
            for window in 0..12 {
                let mut sample = speaker_sample(window, Some(window));
                sample.buffer_frames = buffer_frames;
                sample.config.burst_frames = burst;
                sample.config.capacity_frames = capacity;
                if let Some(actual) = tuner.observe(
                    sample,
                    Some((6_000 * u64::from(window), 0)),
                    100,
                    |request| {
                        calls.push(request);
                        request.min(clamp)
                    },
                ) {
                    buffer_frames = actual;
                }
            }
            assert_eq!(calls, expected);
        }
    }

    #[test]
    fn an_out_of_range_resize_restores_the_previous_size_and_reports_the_actual_result() {
        for (rounded, restored, reported) in [(1400, 384, 384), (128, 384, 384), (1400, -1, 1400)] {
            let mut tuner = OutputBufferTuner::new(384);
            let mut calls = vec![];
            for window in 0..8 {
                let result = tuner.observe(
                    speaker_sample(window, Some(window)),
                    Some((6_000 * u64::from(window), 0)),
                    100,
                    |requested| {
                        calls.push(requested);
                        if requested == 384 {
                            restored
                        } else {
                            rounded
                        }
                    },
                );
                assert_eq!(result, (window == 2).then_some(reported));
            }
            assert_eq!(calls, [576, 384]);
        }
    }

    #[test]
    fn priority_releases_only_verified_device_growth_after_clean_running_output() {
        for (priority, first, second) in [(0, 260, 516), (50, 500, 996), (100, 1100, 1101)] {
            let mut tuner = OutputBufferTuner::new(384);
            let mut size = 384;
            for window in 0..=1000 {
                let mut sample = speaker_sample(window, Some(window.min(4)));
                sample.buffer_frames = size;
                sample.queue_frames = Some((size as u32, size as u32));
                let result = tuner.observe(
                    sample,
                    Some((6_000 * u64::from(window), 0)),
                    priority,
                    |n| n,
                );
                let expected = match window {
                    2 => Some(576),
                    4 => Some(768),
                    i if i == first => Some(576),
                    i if i == second => Some(384),
                    _ => None,
                };
                assert_eq!(result, expected, "priority={priority} window={window}");
                size = result.unwrap_or(size);
            }
        }
    }

    #[test]
    fn upward_clamp_preserves_qualified_release_of_prior_growth() {
        for clamped_size in [576, -1] {
            let mut tuner = OutputBufferTuner::new(384);
            let mut size = 384;
            let mut requests = Vec::new();
            for window in 0..=600 {
                let xruns = window.min(4) + u32::from(window >= 261);
                let mut sample = speaker_sample(window, Some(xruns));
                sample.buffer_frames = size;
                sample.queue_frames = Some((size as u32, size as u32));
                let result = tuner.observe(sample, Some((6_000 * u64::from(window), 0)), 0, |n| {
                    requests.push((window, n));
                    if n == 768 { clamped_size } else { n }
                });
                size = result.unwrap_or(size);
                if window == 4 {
                    assert_eq!(size, 576);
                    assert_eq!(tuner.qualifying_reduction(0), clamped_size == 576);
                    assert!(!tuner.qualifying_reduction(100));
                }
            }
            let mut expected = vec![(2, 576), (4, 768)];
            if clamped_size == 576 {
                // 32 s of clean output qualify the trial. The next xrun restores it.
                expected.extend([(260, 384), (261, 576)]);
            }
            assert_eq!(requests, expected);
            assert_eq!(size, 576);
        }
    }

    #[test]
    fn live_downstep_uses_prior_clean_output_and_an_xrun_restores_it_once() {
        let mut tuner = OutputBufferTuner::new(384);
        let mut size = 384;
        for window in 0..=700 {
            let xruns = window.min(2) + u32::from(window >= 301);
            let mut sample = speaker_sample(window, Some(xruns));
            sample.buffer_frames = size;
            sample.queue_frames = Some((size as u32, size as u32));
            let progress = (window != 301).then_some((6_000 * u64::from(window), 0));
            let result = tuner.observe(sample, progress, if window < 300 { 100 } else { 0 }, |n| n);
            assert_eq!(
                result,
                match window {
                    2 | 302 => Some(576),
                    300 => Some(384),
                    _ => None,
                },
                "window={window}"
            );
            size = result.unwrap_or(size);
        }
    }

    #[test]
    fn maximum_protection_retracts_only_unfinished_native_probes() {
        for (switch, later_xrun, expected_restore) in [
            (286, false, Some(286)), // 3.5 clean seconds since release
            (400, false, None),      // settled at the lower size
            (400, true, Some(450)),  // a genuine xrun still retracts it
        ] {
            let mut tuner = OutputBufferTuner::new(384);
            let mut size = 384;
            for window in 0..=500 {
                let xruns = window.min(2) + u32::from(later_xrun && window >= 450);
                let mut sample = speaker_sample(window, Some(xruns));
                sample.buffer_frames = size;
                sample.queue_frames = Some((size as u32, size as u32));
                let result = tuner.observe(
                    sample,
                    Some((6_000 * u64::from(window), 0)),
                    if window < switch { 0 } else { 100 },
                    |n| n,
                );
                let expected = if window == 2 || Some(window) == expected_restore {
                    Some(576)
                } else if window == 258 {
                    Some(384)
                } else {
                    None
                };
                assert_eq!(result, expected, "{switch} {later_xrun} {window}");
                size = result.unwrap_or(size);
            }
        }
    }

    #[test]
    fn thin_stale_or_externally_resized_buffers_cannot_qualify_for_reduction() {
        for reason in [
            "thin",
            "stalled cursor",
            "unknown queue",
            "external",
            "partial",
        ] {
            let mut tuner = OutputBufferTuner::new(384);
            let mut size = 384;
            let mut last_short = 0;
            for window in 0..=400 {
                if window == 10 && reason == "external" {
                    size = 620;
                }
                let frames = 6_000 * u64::from(window);
                let invalid = window > 2 && window % 8 == 2;
                let mut sample = speaker_sample(window, Some(window.min(2)));
                sample.buffer_frames = size;
                sample.queue_frames = match (reason, invalid) {
                    ("thin", true) => Some((383, 576)),
                    ("unknown queue", true) => None,
                    _ => Some((size as u32, size as u32)),
                };
                sample.cursors_advancing = !(invalid && reason == "stalled cursor");
                if invalid && reason == "partial" {
                    last_short = frames;
                }
                let result = tuner.observe(sample, Some((frames, last_short)), 0, |n| n);
                assert_eq!(result, (window == 2).then_some(576), "{reason} {window}");
                size = result.unwrap_or(size);
            }
        }
    }

    #[test]
    fn a_clamped_or_rejected_downstep_never_repeats() {
        for (answer, calls) in [
            (576, vec![576, 384]),
            (-1, vec![576, 384]),
            (256, vec![576, 384, 576]),
            (1_024, vec![576, 384, 576]),
        ] {
            let mut tuner = OutputBufferTuner::new(384);
            let mut size = 384;
            let mut requests = vec![];
            for window in 0..=400 {
                let mut sample = speaker_sample(window, Some(window.min(2)));
                sample.buffer_frames = size;
                sample.queue_frames = Some((size as u32, size as u32));
                let result = tuner.observe(sample, Some((6_000 * u64::from(window), 0)), 0, |n| {
                    requests.push(n);
                    if n == 384 {
                        answer
                    } else {
                        n
                    }
                });
                size = result.unwrap_or(size);
            }
            assert_eq!((requests, size), (calls, 576));
        }
    }

    #[test]
    fn queue_bounds_use_bracketed_stream_positions() {
        let sample = DeviceSampler::default().observe(7, DeviceConfig::default(), 384, counters());
        assert_eq!(sample.queue_frames, Some((64, 80)));
        assert_eq!(sample.xruns, Some(3));
    }

    #[test]
    fn advancing_underruns_are_reported_without_an_invalid_queue() {
        let mut values = counters();
        values.xrun_after += 1;
        let sample = DeviceSampler::default().observe(7, DeviceConfig::default(), 384, values);
        assert_eq!(sample.queue_frames, None);
        assert_eq!(sample.xruns, Some(4));
    }

    #[test]
    fn stalls_rollbacks_and_impossible_positions_do_not_report_queue() {
        let mut values = counters();
        values.finished_ns += MAX_COUNTER_BRACKET_NS;
        assert_eq!(
            DeviceSampler::default()
                .observe(7, DeviceConfig::default(), 384, values)
                .queue_frames,
            None
        );
        let mut values = counters();
        values.read_after = values.written + 1;
        assert_eq!(
            DeviceSampler::default()
                .observe(7, DeviceConfig::default(), 384, values)
                .queue_frames,
            None
        );
        let mut sampler = DeviceSampler::default();
        sampler.observe(7, DeviceConfig::default(), 384, counters());
        let mut values = counters();
        values.xrun_after = 2;
        values.xrun_before = 2;
        values.read_before = 0;
        let sample = sampler.observe(7, DeviceConfig::default(), 384, values);
        assert_eq!(sample.queue_frames, None);
        assert_eq!(sample.xruns, None);
        let mut values = counters();
        values.xrun_before = 5;
        values.xrun_after = 5;
        values.read_before = 100;
        values.read_after = 110;
        let sample = sampler.observe(7, DeviceConfig::default(), 384, values);
        assert_eq!(sample.queue_frames, None);
        assert_eq!(sample.xruns, None);
    }

    #[test]
    fn route_cache_rejects_stale_faulted_and_replaced_samples() {
        let cache = DeviceSampleCache::default();
        let sample = DeviceSampler::default().observe(7, DeviceConfig::default(), 384, counters());
        cache.publish(sample);
        assert_eq!(cache.snapshot(102_000_000), Some((sample, 2_000_000)));
        assert_eq!(cache.snapshot(90_000_000), None);
        assert_eq!(cache.snapshot(351_000_000), None);
        cache.fail_route(7);
        assert_eq!(cache.snapshot(102_000_000), None);
        let replacement =
            DeviceSampler::default().observe(8, DeviceConfig::default(), 384, counters());
        cache.publish(replacement);
        assert_eq!(cache.snapshot(102_000_000), Some((replacement, 2_000_000)));
    }

    #[test]
    fn shortfall_window_keeps_one_coherent_worst_variable_callback() {
        let window = OutputShortfallWindow::default();
        let scope = (5, 8);
        window.record(window.window_start(), scope, 512, 0);
        assert_eq!(window.snapshot(scope, 110_000_000), None);
        window.begin(100_000_000);
        let start = window.window_start();
        window.record(start, scope, 192, 192);
        assert_eq!(window.snapshot(scope, 110_000_000), None);
        window.record(start, scope, 384, 300);
        window.record(start, scope, 192, 180);
        window.record(start, scope, 120, 0);
        let worst = window.snapshot(scope, 110_000_000).unwrap();
        assert_eq!(worst.frames >> 32, 120);
        assert_eq!(worst.frames as u32, 0);
        window.begin(200_000_000);
        window.record(window.window_start(), scope, 192, 180);
        let next = window.snapshot(scope, 210_000_000).unwrap();
        assert_eq!(next.frames >> 32, 192);
        assert_eq!(next.frames as u32, 180);
    }

    #[test]
    fn shortfall_requires_matching_live_scope_and_conservative_freshness() {
        let window = OutputShortfallWindow::default();
        let scope = (5, 8);
        window.begin(100_000_000);
        let callback_started = window.window_start();
        window.begin(200_000_000);
        // A callback can finish after the worker starts a new window.
        window.record(callback_started, scope, 384, 200);
        assert_eq!(window.snapshot((6, 8), 110_000_000), None);
        assert_eq!(window.snapshot((5, 9), 110_000_000), None);
        assert_eq!(window.snapshot(scope, 99_999_999), None);
        let sample = window.snapshot(scope, 350_000_000).unwrap();
        assert_eq!(window.snapshot(scope, 350_000_001), None);

        let mut device =
            DeviceSampler::default().observe(7, DeviceConfig::default(), 384, counters());
        device.shortfall = Some(sample);
        let mut row = String::new();
        device.append_shortfall(scope, 100_000_001, &mut row);
        assert_eq!(
            row,
            " aaudio_output_shortfall_requested_frames=384 \
            aaudio_output_shortfall_furnished_frames=200 aaudio_output_shortfall_link_generation=5 \
            aaudio_output_shortfall_age_upper_us=1"
        );
        row.clear();
        device.append_shortfall((6, 8), 110_000_000, &mut row);
        device.append_shortfall(scope, 350_000_001, &mut row);
        assert!(row.is_empty());
    }

    #[test]
    fn formatted_sample_is_stage_specific_and_numeric() {
        let config = DeviceConfig {
            performance_mode: 12,
            sharing_mode: 1,
            burst_frames: 192,
            capacity_frames: 1536,
            callback_frames: None,
        };
        let sample = DeviceSampler::default().observe(7, config, 384, counters());
        let mut out = String::new();
        sample.append("aaudio_input", 9_000, &mut out);
        assert!(out.contains("aaudio_input_performance_mode=12"));
        assert!(out.contains("aaudio_input_burst_frames=192"));
        assert!(out.contains("aaudio_input_queue_lower_frames=64"));
        assert!(out.contains("aaudio_input_queue_upper_frames=80"));
        assert!(out.contains("aaudio_input_sample_age_us=9"));
        assert!(!out.contains("callback_frames"));
        assert!(out.split_ascii_whitespace().all(|field| {
            field.starts_with("aaudio_input_")
                && field.split_once('=').unwrap().1.parse::<i64>().is_ok()
        }));
    }

    #[test]
    fn output_callback_readback_distinguishes_fixed_variable_and_unknown() {
        for (readback, expected) in [(240, 240), (0, 0), (-898, -1)] {
            let config = DeviceConfig {
                burst_frames: 192,
                capacity_frames: 1536,
                callback_frames: Some(readback),
                ..DeviceConfig::default()
            };
            let sample = DeviceSampler::default().observe(7, config, 384, counters());
            let mut out = String::new();
            sample.append("aaudio_output", 9_000, &mut out);
            let expected = format!("aaudio_output_callback_frames={expected}");
            assert!(out.split_ascii_whitespace().any(|field| field == expected));
            assert!(out.contains("aaudio_output_burst_frames=192 "));
            assert!(out.contains("aaudio_output_buffer_frames=384 "));
            assert!(out.contains("aaudio_output_capacity_frames=1536 "));
        }
    }
}
