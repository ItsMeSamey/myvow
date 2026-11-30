use std::sync::atomic::{AtomicI32, AtomicU32, Ordering};

use crate::{CHANNELS, SAMPLE_RATE};

pub const PLAYBACK_GAIN_MIN_PERCENT: u32 = 100;
pub const PLAYBACK_GAIN_MAX_PERCENT: u32 = 200;

const FRACTION_BITS: u32 = 14;
const UNITY: i32 = 1 << FRACTION_BITS;
const MAX_GAIN: i32 = 51_811; // +10 dB in Q14, approximately twice the loudness.
const RAMP_FRAMES: u32 = SAMPLE_RATE * 5 / 1_000;
const MAX_STEP: i32 = ((MAX_GAIN - UNITY) as u32).div_ceil(RAMP_FRAMES) as i32;
const PEAK_LIMIT: i32 = i16::MAX as i32 * UNITY;
const LIMIT_HOLD_FRAMES: u32 = SAMPLE_RATE * 25 / 1_000;
const LIMIT_RELEASE_STEP: i32 = ((MAX_GAIN - UNITY) as u32).div_ceil(SAMPLE_RATE / 10) as i32;

pub(crate) struct PlaybackGain {
    // Zero retires this setting if a raw session is rebound to a different peer.
    target: AtomicI32,
    // Only the render callback writes these. Applied gain is zero until the first PCM.
    applied: AtomicI32,
    peak_gain: AtomicI32,
    peak_hold: AtomicU32,
}

impl PlaybackGain {
    pub(crate) fn new() -> Self {
        Self {
            target: AtomicI32::new(UNITY),
            applied: AtomicI32::new(0),
            peak_gain: AtomicI32::new(MAX_GAIN),
            peak_hold: AtomicU32::new(0),
        }
    }

    pub(crate) fn set_percent(&self, percent: u32) {
        let loudness =
            f64::from(percent.clamp(PLAYBACK_GAIN_MIN_PERCENT, PLAYBACK_GAIN_MAX_PERCENT))
                / f64::from(PLAYBACK_GAIN_MIN_PERCENT);
        // A doubling of rated loudness corresponds to about +10 dB. Compute
        // the amplitude gain on the settings thread, outside the PCM callback.
        let gain =
            (loudness.powf(std::f64::consts::LOG2_10 / 2.0) * f64::from(UNITY)).round() as i32;
        let _ = self
            .target
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |target| {
                (target != 0).then_some(gain)
            });
    }

    pub(crate) fn retire(&self) {
        self.target.store(0, Ordering::Release);
    }

    pub(crate) fn apply(&self, samples: &mut [i16]) {
        let target = self.target.load(Ordering::Acquire);
        if target == 0 || samples.len() < CHANNELS {
            return;
        }
        let applied = self.applied.load(Ordering::Relaxed);
        let mut gain = if applied == 0 { target } else { applied };
        if target == UNITY && gain == UNITY {
            if applied == 0 {
                self.applied.store(UNITY, Ordering::Relaxed);
            }
            return;
        }
        let mut peak_gain = self.peak_gain.load(Ordering::Relaxed);
        let mut peak_hold = self.peak_hold.load(Ordering::Relaxed);
        for frame in samples.chunks_exact_mut(CHANNELS) {
            gain += (target - gain).clamp(-MAX_STEP, MAX_STEP);
            if gain == UNITY {
                peak_gain = MAX_GAIN;
                peak_hold = 0;
                break;
            }

            // Limit the louder sample first, then share its gain with the
            // other channel. Holding through successive peaks avoids shaping
            // every cycle of a sustained tone into a clipped waveform.
            let peak = i32::from(frame[0]).abs().max(i32::from(frame[1]).abs());
            if peak_hold > 0 {
                peak_hold -= 1;
            } else {
                peak_gain = (peak_gain + LIMIT_RELEASE_STEP).min(MAX_GAIN);
            }
            // The stored ceiling is rounded down. A recurring peak which can
            // fit that gain, but not one more Q14 unit, still needs the hold.
            if peak * gain.min(peak_gain + 1) > PEAK_LIMIT {
                if peak_gain > UNITY && peak * peak_gain > PEAK_LIMIT {
                    peak_gain = (PEAK_LIMIT / peak).max(UNITY);
                }
                peak_hold = LIMIT_HOLD_FRAMES;
            }
            scale(frame, gain.min(peak_gain));
        }
        if applied != gain {
            self.applied.store(gain, Ordering::Relaxed);
        }
        self.peak_gain.store(peak_gain, Ordering::Relaxed);
        self.peak_hold.store(peak_hold, Ordering::Relaxed);
    }
}

fn scale(samples: &mut [i16], gain: i32) {
    if gain == UNITY {
        return;
    }
    const ROUND: i32 = UNITY / 2;
    for sample in samples {
        let scaled = (i32::from(*sample) * gain + ROUND) >> FRACTION_BITS;
        *sample = scaled as i16;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unity_is_exact_and_initial_boost_applies_to_the_first_frame() {
        let gain = PlaybackGain::new();
        let original = [i16::MIN, i16::MAX, 0, -1];
        let mut samples = original;
        gain.apply(&mut samples);
        assert_eq!(samples, original);

        let gain = PlaybackGain::new();
        gain.set_percent(150);
        let mut samples = [8_000, -8_000];
        gain.apply(&mut samples);
        assert_eq!(samples, [15_688, -15_688]);
    }

    #[test]
    fn gain_slew_is_stereo_and_independent_of_callback_size() {
        let gain = PlaybackGain::new();
        let split_gain = PlaybackGain::new();
        let frames = RAMP_FRAMES as usize + 10;
        let mut whole = [8_000, -8_000].repeat(frames);
        let mut split = whole.clone();
        for gain in [&gain, &split_gain] {
            gain.apply(&mut [8_000, -8_000]);
            gain.set_percent(200);
        }
        gain.apply(&mut whole);
        for part in split.chunks_mut(22 * CHANNELS) {
            split_gain.apply(part);
        }
        assert_eq!(whole, split);
        let mut previous = 8_000;
        for &[left, right] in whole.as_chunks::<2>().0 {
            assert!(left >= previous && left - previous <= 73);
            assert!((left + right).abs() <= 1);
            previous = left;
        }
        assert_eq!(previous, 25_298);

        gain.set_percent(150);
        gain.apply(&mut [8_000, -8_000]);
        gain.set_percent(100);
        let mut samples = [8_000, -8_000].repeat(frames);
        gain.apply(&mut samples);
        assert!(samples[0] > 25_000);
        assert_eq!(&samples[samples.len() - 2..], &[8_000, -8_000]);
    }

    #[test]
    fn peak_limiting_keeps_stereo_balance_and_recovers_boost_smoothly() {
        let gain = PlaybackGain::new();
        let split_gain = PlaybackGain::new();
        for gain in [&gain, &split_gain] {
            gain.set_percent(u32::MAX);
        }
        let frames = (LIMIT_HOLD_FRAMES + SAMPLE_RATE / 10) as usize;
        let mut whole = vec![20_000, -10_000];
        whole.extend([8_000, -4_000].repeat(frames));
        let mut split = whole.clone();
        gain.apply(&mut whole);
        for part in split.chunks_mut(23 * CHANNELS) {
            split_gain.apply(part);
        }
        assert_eq!(whole, split);
        assert_eq!(&whole[..2], &[32_766, -16_383]);

        let mut previous = whole[2];
        assert!((13_105..=13_107).contains(&previous));
        for &[left, right] in whole[2..].as_chunks::<2>().0 {
            assert!(left >= previous && left - previous <= 4);
            assert!((i32::from(left) + 2 * i32::from(right)).abs() <= 1);
            previous = left;
        }
        assert_eq!(previous, 25_298);
    }

    #[test]
    fn full_scale_and_retirement_preserve_the_dry_signal() {
        let gain = PlaybackGain::new();
        gain.set_percent(u32::MAX);
        let original = [i16::MIN, i16::MAX, i16::MAX, i16::MIN];
        let mut samples = original;
        gain.apply(&mut samples);
        assert_eq!(samples, original);

        gain.retire();
        gain.set_percent(200);
        let original = [20_000, -20_000, 0, 12_000];
        let mut samples = original;
        gain.apply(&mut samples);
        assert_eq!(samples, original);
    }

    #[test]
    fn a_full_scale_peak_allows_boost_to_recover_on_a_hot_signal() {
        let gain = PlaybackGain::new();
        gain.set_percent(200);
        let mut peak = [i16::MIN, i16::MAX];
        gain.apply(&mut peak);
        let frames = (LIMIT_HOLD_FRAMES + SAMPLE_RATE / 10) as usize;
        let mut moderate = [16_000, -8_000].repeat(frames);
        gain.apply(&mut moderate);
        assert_eq!(&moderate[..2], &[16_000, -8_000]);
        assert!(moderate[moderate.len() - 2] >= 32_760);
        assert!(
            (i32::from(moderate[moderate.len() - 2]) + 2 * i32::from(moderate[moderate.len() - 1]))
                .abs()
                <= 1
        );
    }

    #[test]
    fn sustained_bass_keeps_one_stereo_gain_across_repeated_peaks() {
        let gain = PlaybackGain::new();
        gain.set_percent(200);
        let period = SAMPLE_RATE as usize / 25;
        let amplitude = 20_000;
        let mut audio = Vec::new();
        for frame in 0..period * 5 {
            let phase = (frame % period) as f64 / period as f64 * std::f64::consts::TAU;
            let left = (phase.sin() * f64::from(amplitude)).round() as i16;
            audio.extend([left, -left / 2]);
        }
        let mut expected = audio.clone();
        scale(&mut expected, PEAK_LIMIT / amplitude);
        for callback in audio.chunks_mut(171 * CHANNELS) {
            gain.apply(callback);
        }
        let settled = period * CHANNELS;
        let largest_error = audio[settled..]
            .iter()
            .zip(&expected[settled..])
            .map(|(actual, expected)| actual.abs_diff(*expected))
            .max()
            .unwrap();
        assert_eq!(largest_error, 0);
    }
}
