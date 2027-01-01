mod buffered_slew;
mod demand;
pub(crate) use demand::DemandCallbackEntry;
#[cfg(test)]
mod demand_tests;
pub(crate) use buffered_slew::BufferedReader;
pub(crate) use buffered_slew::BUFFERED_SUPPORT_FRAMES;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicI16, AtomicUsize, Ordering};

use crate::CHANNELS;
use crate::standby::{ReadScope, Standby};

pub(crate) const RESAMPLE_UNIT: u32 = 1 << 15;
pub(crate) const RECOVERY_MIN_SKIP: usize = 84;
pub(crate) const RECOVERY_MAX_SKIP: usize = 960;
pub(crate) const RECOVERY_WINDOW: usize = 144;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum RecoveryAttempt {
    Unavailable,
    ShapeRejected,
    Skipped(usize),
}

#[derive(Clone, Copy)]
enum SpliceCheck {
    Unavailable,
    Accept,
    DifferentContent,
    Reject,
}
const RECOVERY_STRIDE: usize = 4;
const RECOVERY_LAG_STRIDE: usize = 12;

#[repr(align(64))]
struct Cursor(AtomicUsize);

/// One producer and one consumer; neither waits for the other or allocates.
pub(crate) struct SampleRing {
    samples: Box<[AtomicI16]>,
    mask: usize,
    standby: Option<OnceLock<Box<Standby>>>,
    demand: OnceLock<Box<demand::DemandTail>>,
    read: Cursor,
    write: Cursor,
}

// Take the published write bound before snapshotting the optional overlays.
// A fallback is armed before its PCM becomes visible in the normal FIFO.
struct RingRead<'a> {
    ring: &'a SampleRing,
    overlay: Option<ReadScope<'a>>,
}

impl RingRead<'_> {
    #[inline]
    fn sample(&self, cursor: usize) -> i16 {
        if let Some(overlay) = &self.overlay {
            if let Some(sample) = overlay.sample(cursor) {
                #[cfg(test)]
                crate::tests::primary_return_blackout::observed_playback_operand(self.ring, cursor, true, false);
                return sample;
            }
        }
        self.ring.raw_sample(cursor)
    }

    fn interpolated(&self, start: usize, frame: usize, channel: usize, phase: u32) -> i64 {
        let index = start.wrapping_add(frame * CHANNELS + channel);
        let first = i32::from(self.sample(index));
        if phase == 0 {
            return i64::from(first);
        }
        let second = i32::from(self.sample(index.wrapping_add(CHANNELS)));
        i64::from(first + (second - first) * phase as i32 / RESAMPLE_UNIT as i32)
    }
}

pub(crate) struct ResampledRead {
    pub(crate) samples: usize,
    #[cfg(feature = "audio-latency")]
    pub(crate) demand_boundary: Option<(usize, usize)>,
    #[cfg(feature = "audio-latency")]
    pub(crate) start: usize,
    #[cfg(feature = "audio-latency")]
    pub(crate) available_frames: usize,
}

impl SampleRing {
    pub(crate) fn new(capacity: usize) -> Self {
        assert!(capacity.is_power_of_two());
        Self {
            samples: (0..capacity).map(|_| AtomicI16::new(0)).collect(),
            mask: capacity - 1,
            standby: None,
            demand: OnceLock::new(),
            read: Cursor(AtomicUsize::new(0)),
            write: Cursor(AtomicUsize::new(0)),
        }
    }

    pub(crate) fn playback(capacity: usize) -> Self {
        Self {
            standby: Some(OnceLock::new()),
            ..Self::new(capacity)
        }
    }

    pub(crate) fn standby(&self) -> Option<&Standby> {
        self.standby.as_ref()?.get().map(Box::as_ref)
    }

    /// Only the decoder worker calls this after checking that the missing
    /// source can still be staged. The callback only looks up published state.
    pub(crate) fn prepare_standby(&self) -> Option<&Standby> {
        Some(
            self.standby
                .as_ref()?
                .get_or_init(|| Box::new(Standby::new()))
                .as_ref(),
        )
    }

    #[inline]
    fn raw_sample(&self, cursor: usize) -> i16 {
        #[cfg(test)]
        crate::tests::primary_return_blackout::observed_playback_operand(self, cursor, false, false);
        self.samples[cursor & self.mask].load(Ordering::Relaxed)
    }

    fn reader(&self, start: usize, count: usize) -> RingRead<'_> {
        RingRead {
            ring: self,
            overlay: self
                .standby()
                .and_then(|slot| slot.read_scope(start, count)),
        }
    }

    pub(crate) fn len(&self) -> usize {
        let read = self.read.0.load(Ordering::Acquire);
        self.write.0.load(Ordering::Acquire).wrapping_sub(read)
    }

    #[cfg(test)]
    pub(crate) fn push(&self, input: &[i16]) -> usize {
        self.push_with(input, |_, _| {})
    }

    pub(crate) fn push_with(&self, input: &[i16], publish: impl FnOnce(usize, usize)) -> usize {
        self.push_interleaved_with::<CHANNELS>(input, publish)
    }

    pub(crate) fn push_interleaved_with<const INPUT_CHANNELS: usize>(
        &self,
        input: &[i16],
        publish: impl FnOnce(usize, usize),
    ) -> usize {
        const { assert!(INPUT_CHANNELS == 1 || INPUT_CHANNELS == CHANNELS) };
        let samples_per_input = CHANNELS / INPUT_CHANNELS;
        let start = self.write.0.load(Ordering::Relaxed);
        let read = self.read.0.load(Ordering::Acquire);
        // Retire consumed overlays before reusing any physical ring storage.
        // This also bounds their lifetime across a full hardware cursor wrap.
        if let Some(gate) = self.standby() {
            gate.retire_before(read);
        }
        let free = self.samples.len() - start.wrapping_sub(read);
        let count = (input.len() * samples_per_input).min(free) & !1;
        for (index, sample) in input[..count / samples_per_input].iter().enumerate() {
            let position = start.wrapping_add(index * samples_per_input);
            self.samples[position & self.mask].store(*sample, Ordering::Relaxed);
            if INPUT_CHANNELS == 1 {
                self.samples[position.wrapping_add(1) & self.mask]
                    .store(*sample, Ordering::Relaxed);
            }
        }
        publish(start, count);
        if let Some(cue) = self.demand.get() {
            cue.on_write(read, start.wrapping_add(count));
        }
        self.write
            .0
            .store(start.wrapping_add(count), Ordering::Release);
        count
    }

    pub(crate) fn pop(&self, output: &mut [i16]) -> usize {
        let start = self.read.0.load(Ordering::Relaxed);
        let write = self.nominal_write_cursor();
        self.pop_from(output, start, write.wrapping_sub(start))
    }

    fn pop_from(&self, output: &mut [i16], start: usize, available: usize) -> usize {
        self.pop_from_with_support::<false>(output, start, available, |_, _, _, _| {})
    }

    fn pop_from_with_support<const TRACE: bool>(&self, output: &mut [i16], start: usize, available: usize, mut support: impl FnMut(usize, usize, usize, bool)) -> usize {
        let count = output.len().min(available) & !1;
        fn copy(output: &mut [i16], start: usize, sample: impl Fn(usize) -> i16) {
            for (index, out) in output.iter_mut().enumerate() {
                *out = sample(start.wrapping_add(index));
            }
        }
        let input = self.reader(start, count);
        if input.overlay.is_some() {
            copy(&mut output[..count], start, |cursor| input.sample(cursor));
        } else {
            copy(&mut output[..count], start, |cursor| {
                self.raw_sample(cursor)
            });
            if TRACE { support(start, count, 0, false); }
        }
        self.read
            .0
            .store(start.wrapping_add(count), Ordering::Release);
        count
    }

    /// Fractional stereo-frame reads for the playout clock. Only the consumer advances phase.
    pub(crate) fn pop_resampled(
        &self,
        output: &mut [i16],
        phase: &mut u32,
        step: u32,
    ) -> ResampledRead {
        self.pop_resampled_with_support::<false>(output, phase, step, |_, _, _, _| {})
    }

    pub(crate) fn pop_resampled_with_support<const TRACE: bool>(
        &self,
        output: &mut [i16],
        phase: &mut u32,
        step: u32,
        mut support: impl FnMut(usize, usize, usize, bool),
    ) -> ResampledRead {
        let start = self.read.0.load(Ordering::Relaxed);
        let plan = self.demand_read_plan(start, output.len() / CHANNELS, *phase, step, 0, 0);
        let available_samples = plan.usable_frames * CHANNELS;
        let available = available_samples / CHANNELS;
        let mut read = ResampledRead {
            samples: 0,
            #[cfg(feature = "audio-latency")]
            demand_boundary: (plan.usable_frames > plan.nominal_frames)
                .then_some((plan.nominal_frames, plan.first_extra_output)),
            #[cfg(feature = "audio-latency")]
            start,
            #[cfg(feature = "audio-latency")]
            available_frames: available,
        };
        if step == RESAMPLE_UNIT && *phase == 0 {
            read.samples = self.pop_from_with_support::<TRACE>(output, start, available_samples, |start, count, frame, right| {
                if plan.usable_frames == plan.nominal_frames { support(start, count, frame, right); }
            });
            return read;
        }
        let input = self.reader(start, available_samples);
        let unit = u64::from(RESAMPLE_UNIT);
        let mut position = u64::from(*phase);
        for frame in output.as_chunks_mut::<CHANNELS>().0 {
            let left = (position / unit) as usize;
            if left >= available {
                break;
            }
            // Keep fractional taps inside ordinary PCM until the first output
            // that actually needs the prepared source.
            let visible = if read.samples / CHANNELS < plan.first_extra_output {
                plan.nominal_frames
            } else { available };
            if left >= visible { break; }
            let right = (left + 1).min(visible - 1);
            let weight = (position % unit) as i32;
            for (channel, sample) in frame.iter_mut().enumerate() {
                let index = |frame: usize| start.wrapping_add(frame * CHANNELS + channel);
                let first = i32::from(input.sample(index(left)));
                *sample = if weight == 0 {
                    first as i16
                } else {
                    let second = i32::from(input.sample(index(right)));
                    (first + (second - first) * weight / RESAMPLE_UNIT as i32) as i16
                };
            }
            // Only actual ordinary loads with nonzero weight qualify.
            if TRACE && input.overlay.is_none() && plan.usable_frames == plan.nominal_frames {
                let frame = read.samples / CHANNELS;
                support(start.wrapping_add(left * CHANNELS), CHANNELS, frame, false);
                if weight != 0 && right != left {
                    support(start.wrapping_add(right * CHANNELS), CHANNELS, frame, true);
                }
            }
            position += u64::from(step);
            read.samples += CHANNELS;
        }
        let advanced = ((position / unit) as usize).min(available);
        *phase = if advanced == available {
            0
        } else {
            (position % unit) as u32
        };
        self.read
            .0
            .store(start.wrapping_add(advanced * CHANNELS), Ordering::Release);
        read
    }

    #[cfg(test)]
    pub(crate) fn recovery_skip(&self, limit: usize, blend: usize, phase: u32) -> Option<usize> {
        match self.probe_recovery_skip(limit, blend, phase) {
            RecoveryAttempt::Skipped(frames) => Some(frames),
            _ => None,
        }
    }

    /// Match both channels against the same buffered waveform offset. The
    /// caller reserves one full callback plus the selected skip before reading.
    pub(crate) fn probe_recovery_skip(&self, limit: usize, blend: usize, phase: u32) -> RecoveryAttempt {
        debug_assert!((2..=RECOVERY_WINDOW).contains(&blend));
        if limit < RECOVERY_MIN_SKIP {
            return RecoveryAttempt::Unavailable;
        }
        let start = self.read.0.load(Ordering::Relaxed);
        let available = self.nominal_write_cursor().wrapping_sub(start) / CHANNELS;
        let limit = limit
            .min(RECOVERY_MAX_SKIP)
            .min(available.saturating_sub(RECOVERY_WINDOW + usize::from(phase != 0)));
        if limit < RECOVERY_MIN_SKIP {
            return RecoveryAttempt::Unavailable;
        }

        // Correlation inspects future samples without committing them to an
        // output. Leave late-original selection to the actual render read.
        let scan = (limit + RECOVERY_WINDOW + usize::from(phase != 0)) * CHANNELS;
        if self
            .standby()
            .is_some_and(|slot| slot.intersects(start, scan))
        {
            return RecoveryAttempt::Unavailable;
        }

        let reference: [[i64; CHANNELS]; RECOVERY_WINDOW / RECOVERY_STRIDE] =
            std::array::from_fn(|frame| {
                std::array::from_fn(|channel| {
                    i64::from(self.sample_at(start, frame * RECOVERY_STRIDE, channel))
                })
            });
        // The reference channel energies are identical for every candidate lag.
        let reference_energy = std::array::from_fn(|c| {
            1 + reference.iter().map(|frame| frame[c] * frame[c]).sum::<i64>()
        });
        let score = |skip: usize| {
            let mut errors = [0; CHANNELS];
            let mut energy = reference_energy;
            for (index, frame) in reference.iter().enumerate() {
                for (channel, &a) in frame.iter().enumerate() {
                    let b =
                        i64::from(self.sample_at(start, index * RECOVERY_STRIDE + skip, channel));
                    errors[channel] += (a - b) * (a - b);
                    energy[channel] += b * b;
                }
            }
            let (unsafe_match, total) = waveform_mismatch(errors, energy);
            (unsafe_match, total, errors.iter().sum::<i64>())
        };
        // Keep the best pure waveform match as well as the match favored for
        // greater latency recovery. The latter can be a few frames off-period.
        let mut pure = (true, i64::MAX, i64::MAX, std::cmp::Reverse(0));
        let mut rank = |skip| {
            let (unsafe_match, error, squared_error) = score(skip);
            pure = pure.min((unsafe_match, error, squared_error, std::cmp::Reverse(skip)));
            (unsafe_match, error + 2 * (limit - skip) as i64)
        };
        let mut best = RECOVERY_MIN_SKIP;
        let mut best_score = rank(best);
        for skip in ((RECOVERY_MIN_SKIP + RECOVERY_LAG_STRIDE)..=limit).step_by(RECOVERY_LAG_STRIDE)
        {
            let candidate = rank(skip);
            if candidate < best_score {
                best = skip;
                best_score = candidate;
            }
        }
        for skip in
            best.saturating_sub(RECOVERY_LAG_STRIDE - 1)
                .max(RECOVERY_MIN_SKIP)..=(best + RECOVERY_LAG_STRIDE - 1).min(limit)
        {
            let candidate = rank(skip);
            if candidate < best_score {
                best = skip;
                best_score = candidate;
            }
        }
        if best_score.0 {
            return RecoveryAttempt::ShapeRejected;
        }

        let primary = self.check_recovery_splice(start, best, blend, phase, available);
        match primary {
            SpliceCheck::Accept => return RecoveryAttempt::Skipped(best),
            SpliceCheck::Reject => return RecoveryAttempt::ShapeRejected,
            SpliceCheck::Unavailable | SpliceCheck::DifferentContent => {}
        }
        let center = pure.3 .0;
        let first = center
            .saturating_sub(RECOVERY_LAG_STRIDE - 1)
            .max(RECOVERY_MIN_SKIP);
        let last = (center + RECOVERY_LAG_STRIDE - 1).min(limit);
        let Some(alternative) = (first..=last).min_by_key(|&n| (score(n), std::cmp::Reverse(n))) else {
            return RecoveryAttempt::Unavailable;
        };
        let rejected = if matches!(primary, SpliceCheck::Unavailable) {
            RecoveryAttempt::Unavailable
        } else {
            RecoveryAttempt::ShapeRejected
        };
        if alternative == best || score(alternative).0 {
            return rejected;
        }
        match self.check_recovery_splice(start, alternative, blend, phase, available) {
            SpliceCheck::Accept => RecoveryAttempt::Skipped(alternative),
            SpliceCheck::Unavailable => RecoveryAttempt::Unavailable,
            SpliceCheck::Reject | SpliceCheck::DifferentContent => rejected,
        }
    }

    fn check_recovery_splice(
        &self,
        start: usize,
        best: usize,
        blend: usize,
        phase: u32,
        available: usize,
    ) -> SpliceCheck {
        // The search samples every fourth frame. Two signals can share every
        // sampled zero crossing and still cancel in the audible crossfade.
        // Confirm the chosen overlap at the exact phase and length we will play.
        let mut errors = [0_i64; CHANNELS];
        let mut energies = [1_i64; CHANNELS];
        for frame in 0..blend {
            for channel in 0..CHANNELS {
                let a = self.interpolated_sample_at(start, frame, channel, phase);
                let b = self.interpolated_sample_at(start, frame + best, channel, phase);
                errors[channel] += (a - b) * (a - b);
                energies[channel] += a * a + b * b;
            }
        }
        if waveform_mismatch(errors, energies).0 {
            return SpliceCheck::Reject;
        }

        // Matching decimated frames can skip an isolated impact. Veto it
        // against the full-rate samples before authorizing a splice.
        let mut peaks = [0_i64; CHANNELS];
        let mut energies = [0_i64; CHANNELS];
        let inspected = best + RECOVERY_WINDOW;
        let mut scan = |frames: std::ops::Range<usize>| {
            let mut energy = [0_i64; CHANNELS];
            for frame in frames {
                for channel in 0..CHANNELS {
                    let value = i64::from(self.sample_at(start, frame, channel));
                    let square = value * value;
                    peaks[channel] = peaks[channel].max(square);
                    energy[channel] += square;
                }
            }
            for channel in 0..CHANNELS {
                energies[channel] += energy[channel];
            }
            energy
        };
        if best > blend {
            // Protect discrete events between quiet edges, even if a second
            // similar event occurs in the following waveform period.
            let before = scan(0..blend);
            let middle = scan(blend..best);
            let after = scan(best..best + blend);
            if (0..CHANNELS).any(|ch| {
                middle[ch] * (2 * blend) as i64
                    > 64 * (before[ch] + after[ch]) * (best - blend) as i64
            }) {
                return SpliceCheck::DifferentContent;
            }
            // Bass can cross zero at both edges. Confirm non-silent omitted
            // material repeats in committed PCM. Local comparisons keep a loud
            // bed in another window or channel from masking a missing note.
            if middle != [0; CHANNELS] {
                let end = 2 * best + usize::from(phase != 0);
                if end > available
                    || self
                        .standby()
                        .is_some_and(|s| s.intersects(start, end * CHANNELS))
                {
                    return SpliceCheck::Unavailable;
                }
                let mut stationary = [false; CHANNELS];
                for begin in (0..best).step_by(24) {
                    let mut errors = [0_i64; CHANNELS];
                    let mut energy = [0_i64; CHANNELS];
                    for frame in begin..(begin + 24).min(best) {
                        for channel in 0..CHANNELS {
                            let a = i64::from(self.sample_at(start, frame, channel));
                            let b = i64::from(self.sample_at(start, best + frame, channel));
                            errors[channel] += (a - b) * (a - b);
                            energy[channel] += a * a + b * b;
                        }
                    }
                    for channel in 0..CHANNELS {
                        if !stationary[channel] && 512 * errors[channel] > energy[channel] {
                            // Independent channel pitches need not share a short repeat period.
                            if !self.steady_tone_across_splice(start, best, blend, channel) {
                                return SpliceCheck::DifferentContent;
                            }
                            stationary[channel] = true;
                        }
                    }
                }
            }
            scan(best + blend..inspected);
        } else {
            scan(0..inspected);
        }
        let impact = peaks
            .into_iter()
            .zip(energies)
            .any(|(peak, energy)| peak >= 4_096 * 4_096 && peak * inspected as i64 > energy * 16);
        if impact {
            SpliceCheck::Reject
        } else {
            SpliceCheck::Accept
        }
    }

    fn steady_tone_across_splice(
        &self,
        start: usize,
        skip: usize,
        blend: usize,
        channel: usize,
    ) -> bool {
        // A sampled sinusoid obeys next + previous = 2*cos(step)*middle.
        // Spaced taps resolve low bass above integer quantization noise.
        const TAP: usize = 12;
        if blend <= 2 * TAP {
            return false;
        }
        let value = |frame| f64::from(self.sample_at(start, frame, channel));
        let mut energy = 0.0;
        let mut correlation = 0.0;
        // Train on both retained shoulders, excluding all omitted audio.
        for edge in [0, skip] {
            for offset in TAP..blend - TAP {
                let frame = edge + offset;
                let mid = value(frame);
                energy += mid * mid;
                correlation += mid * (value(frame - TAP) + value(frame + TAP));
            }
        }
        // A nearly silent or near-DC edge cannot distinguish a tone reliably.
        if energy < (2 * (blend - 2 * TAP) * 64 * 64) as f64 {
            return false;
        }
        let coefficient = correlation / energy;
        if coefficient.abs() >= 1.999 {
            return false;
        }
        let mut previous: [f64; TAP] = std::array::from_fn(value);
        let mut current: [f64; TAP] = std::array::from_fn(|i| value(i + TAP));
        // Carry the original phase through the omission. Updating the predictor
        // from interior source samples would let it learn a temporarily added note.
        for frame in 2 * TAP..skip + blend {
            let i = frame % TAP;
            let next = coefficient * current[i] - previous[i];
            // A fixed 12-count tolerance covers integer-PCM quantization and
            // prediction drift without scaling with the bed signal level.
            if (next - value(frame)).abs() > 12.0 {
                return false;
            }
            previous[i] = current[i];
            current[i] = next;
        }
        true
    }

    pub(crate) fn pop_recovery(
        &self,
        output: &mut [i16],
        phase: u32,
        skip: usize,
    ) -> ResampledRead {
        let start = self.read.0.load(Ordering::Relaxed);
        let requested = output.len() / CHANNELS;
        debug_assert!(requested >= 2);
        debug_assert!(self.len() / CHANNELS > requested + skip);
        let blend = requested.min(RECOVERY_WINDOW);
        let unit = i64::from(RESAMPLE_UNIT);
        let visible = (requested + skip + usize::from(phase != 0)) * CHANNELS;
        let input = self.reader(start, visible);
        let sample = |frame, channel| input.interpolated(start, frame, channel, phase);
        for (index, frame) in output.as_chunks_mut::<CHANNELS>().0.iter_mut().enumerate() {
            if index < blend {
                let time = index as i64 * unit / (blend - 1) as i64;
                let gain = (time * time / unit) * (3 * unit - 2 * time) / unit;
                for (channel, value) in frame.iter_mut().enumerate() {
                    *value = if gain == 0 {
                        sample(index, channel) as i16
                    } else if gain == unit {
                        sample(index + skip, channel) as i16
                    } else {
                        let a = sample(index, channel);
                        let b = sample(index + skip, channel);
                        ((a * (unit - gain) + b * gain) / unit) as i16
                    };
                }
            } else {
                for (channel, value) in frame.iter_mut().enumerate() {
                    *value = sample(index + skip, channel) as i16;
                }
            }
        }
        let consumed = (requested + skip) * CHANNELS;
        // A long splice can skip a whole source between its audible ranges.
        // Close any such source before the reader releases its physical cells.
        if let Some(gate) = self.standby() {
            let _ = gate.read_window(start, consumed);
        }
        self.read
            .0
            .store(start.wrapping_add(consumed), Ordering::Release);
        // After the crossfade, output index i reads input skip + i at unity
        // rate, with the same fractional phase throughout the callback.
        ResampledRead {
            samples: requested * CHANNELS,
            #[cfg(feature = "audio-latency")]
            demand_boundary: None,
            #[cfg(feature = "audio-latency")]
            start: start.wrapping_add(skip * CHANNELS),
            #[cfg(feature = "audio-latency")]
            available_frames: requested + usize::from(phase != 0),
        }
    }

    fn sample_at(&self, cursor: usize, frame: usize, channel: usize) -> i16 {
        self.samples[cursor.wrapping_add(frame * CHANNELS + channel) & self.mask]
            .load(Ordering::Relaxed)
    }

    fn interpolated_sample_at(
        &self,
        start: usize,
        frame: usize,
        channel: usize,
        phase: u32,
    ) -> i64 {
        let first = i32::from(self.sample_at(start, frame, channel));
        if phase == 0 {
            return i64::from(first);
        }
        let second = i32::from(self.sample_at(start, frame + 1, channel));
        i64::from(first + (second - first) * phase as i32 / RESAMPLE_UNIT as i32)
    }

    pub(crate) fn write_cursor(&self) -> usize {
        self.write.0.load(Ordering::Acquire)
    }

    pub(crate) fn read_cursor(&self) -> usize {
        self.read.0.load(Ordering::Acquire)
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
        if let Some(gate) = self.standby() {
            // Once part of this source has been discarded, it cannot become
            // a newly rendered original, even before the writer next runs.
            let _ = gate.read_window(start, count);
        }
        self.read
            .0
            .store(start.wrapping_add(count), Ordering::Release);
    }
}

fn waveform_mismatch(errors: [i64; CHANNELS], energies: [i64; CHANNELS]) -> (bool, i64) {
    let mismatch: [i64; CHANNELS] = std::array::from_fn(|c| 10_000 * errors[c] / energies[c]);
    let total = mismatch.iter().sum::<i64>();
    (
        total > 1_700 || mismatch.iter().any(|&value| value > 1_250),
        total,
    )
}

#[cfg(test)]
mod standby_tests;
