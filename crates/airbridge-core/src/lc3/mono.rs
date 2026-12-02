/// Folds a 48 kHz interleaved stereo block into the constrained mono profile.
#[derive(Default, PartialEq, Eq)]
pub(crate) struct MonoMix {
    gains: Option<[i32; 2]>,
    phase_reference: Option<usize>,
}

const UNITY: i32 = 32_768;
const RAMP_FRAMES: i32 = 96; // 2 ms at 48 kHz

impl MonoMix {
    pub(crate) fn mix(&mut self, stereo: &[i16], mono: &mut [i16]) {
        assert_eq!(stereo.len(), mono.len() * 2);
        let mut power = [0i64; 2];
        let mut peak = [0i32; 2];
        let mut cross = 0i64;
        for pair in stereo.chunks_exact(2) {
            let left = i64::from(pair[0]);
            let right = i64::from(pair[1]);
            power[0] += left * left;
            power[1] += right * right;
            cross += left * right;
            peak[0] = peak[0].max(i32::from(pair[0]).abs());
            peak[1] = peak[1].max(i32::from(pair[1]).abs());
        }
        if power == [0, 0] {
            mono.fill(0);
            *self = Self::default();
            return;
        }

        // Copy a hard-panned transient from its very first sample. Ramping from
        // the previously active lane would attenuate the attack. Identical lanes
        // are also exact mono, regardless of the preceding stereo image.
        if power.contains(&0) || power[0] + power[1] == 2 * cross {
            let lane = usize::from(power[0] == 0);
            for (pair, sample) in stereo.chunks_exact(2).zip(mono) {
                *sample = pair[lane];
            }
            let mut gains = [0; 2];
            gains[lane] = UNITY;
            self.gains = Some(gains);
            self.phase_reference = None;
            return;
        }

        let target = self.balance(power, cross, peak);
        let start = self
            .gains
            .filter(|&old| {
                // A sudden change of phase can put the preceding mix in a null
                // for this block. Ramping from that null would erase the attack.
                let energy = |gains: [i32; 2]| {
                    let [left, right] = gains.map(f64::from);
                    left * left * power[0] as f64
                        + right * right * power[1] as f64
                        + 2.0 * left * right * cross as f64
                };
                energy(old) * 4.0 >= energy(target)
            })
            .map(|old| {
                // The previous block may have supported larger common gains.
                // Reserve headroom for aligned peaks in the new block during the ramp.
                let bound = i64::from(old[0].abs()) * i64::from(peak[0])
                    + i64::from(old[1].abs()) * i64::from(peak[1]);
                let limit = i64::from(UNITY) * 32_768;
                if bound > limit {
                    old.map(|g| (i64::from(g) * limit / bound) as i32)
                } else {
                    old
                }
            })
            .unwrap_or(target);
        let mut gains = target;
        for (i, (pair, sample)) in stereo.chunks_exact(2).zip(mono).enumerate() {
            if i < RAMP_FRAMES as usize {
                let elapsed = i as i32 + 1;
                gains = std::array::from_fn(|lane| {
                    (start[lane] * (RAMP_FRAMES - elapsed) + target[lane] * elapsed) / RAMP_FRAMES
                });
            }
            let mixed = i32::from(pair[0]) * gains[0] + i32::from(pair[1]) * gains[1];
            *sample =
                ((mixed + UNITY / 2) >> 15).clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
        }
        self.gains = Some(gains);
    }

    fn balance(&mut self, power: [i64; 2], cross: i64, peak: [i32; 2]) -> [i32; 2] {
        let rms = power.map(|energy| (energy as f64).sqrt());
        let correlation = cross as f64 / (rms[0] * rms[1]);
        // Equal weights preserve the recorded balance of independent sources.
        // When the lanes carry the same waveform, retain its dominant level.
        let coherence = ((correlation.abs() - 0.25) / 0.5).clamp(0.0, 1.0);
        let dominant_share = rms[0] / (rms[0] + rms[1]);
        // Both independent lanes share a gain. Their summed peaks fit within
        // the larger original peak, and the surviving lane approaches unity
        // continuously as the other lane fades to digital silence.
        let shared = f64::from(peak[0].max(peak[1])) / f64::from(peak[0] + peak[1]);
        let mut gains = [dominant_share, 1.0 - dominant_share].map(|share| {
            (f64::from(UNITY) * (shared + coherence * (share - shared))).round() as i32
        });
        // Keep both lanes for independent stereo. As cancellation becomes
        // strong, align the opposite lane to one stable phase reference.
        let protection = ((-correlation - 0.25) / 0.5).clamp(0.0, 1.0);
        if protection > 0.0 {
            let reference = self.phase_reference.get_or_insert_with(|| {
                self.gains.map_or(usize::from(power[1] > power[0]), |old| {
                    usize::from(old[1].abs() > old[0].abs())
                })
            });
            let opposite = 1 - *reference;
            gains[opposite] =
                (f64::from(gains[opposite]) * (1.0 - 2.0 * protection)).round() as i32;
        } else {
            self.phase_reference = None;
        }
        gains
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block(mix: &mut MonoMix, pair: impl Fn(usize) -> [i16; 2]) -> [i16; 480] {
        let mut stereo = [0; 960];
        for (index, out) in stereo.chunks_exact_mut(2).enumerate() {
            out.copy_from_slice(&pair(index));
        }
        let mut mono = [0; 480];
        mix.mix(&stereo, &mut mono);
        mono
    }

    #[test]
    fn centered_and_panned_inputs_preserve_the_active_lane() {
        let pulse = |i| [i16::MIN, 0, i16::MAX, -9_000][i % 4];
        let expected = std::array::from_fn(|i| pulse(i));
        for mask in [[true, true], [true, false], [false, true]] {
            let mut mix = MonoMix::default();
            assert_eq!(
                block(&mut mix, |i| mask.map(|on| if on { pulse(i) } else { 0 })),
                expected
            );
            assert_eq!(block(&mut mix, |_| [0, 0]), [0; 480]);
        }
    }

    #[test]
    fn polarity_inversion_and_changing_pan_do_not_cancel_the_carrier() {
        let mut mix = MonoMix::default();
        let tone = |i| if i % 4 < 2 { 12_000 } else { -12_000 };
        let expected = std::array::from_fn(|i| tone(i));
        assert_eq!(block(&mut mix, |i| [tone(i), tone(i)]), expected);
        for (a, b) in [(1.0, 1.0), (1.5, 1.0), (1.0, 1.5), (1.5, 1.0), (1.0, 1.0)] {
            let out = block(&mut mix, |i| {
                [
                    (f64::from(tone(i)) * a) as i16,
                    (-f64::from(tone(i)) * b) as i16,
                ]
            });
            for (i, &sample) in out.iter().enumerate() {
                assert!(i32::from(sample) * i32::from(tone(i).signum()) >= 11_998);
            }
        }
        assert_eq!(block(&mut mix, |i| [tone(i), tone(i)]), expected);
    }

    #[test]
    fn unrelated_lanes_are_both_present_and_gain_changes_are_ramped() {
        let mut mix = MonoMix::default();
        let left = |i| if i % 2 == 0 { 10_000 } else { -10_000 };
        let right = |i| if i % 4 < 2 { 10_000 } else { -10_000 };
        assert_eq!(
            block(&mut mix, |i| [left(i), right(i)]),
            std::array::from_fn(|i| (left(i) + right(i)) / 2)
        );
        let mut changed_phase = MonoMix {
            gains: mix.gains,
            phase_reference: None,
        };
        assert_eq!(
            block(&mut changed_phase, |i| [left(i), -left(i)]),
            std::array::from_fn(left)
        );
        let rising = block(&mut mix, |_| [10_000, 5_000]);
        assert!((7_500..7_520).contains(&rising[0]));
        assert!(rising.windows(2).all(|s| (0..=12).contains(&(s[1] - s[0]))));
        assert_eq!(rising[95], 8_333);
    }

    #[test]
    fn panned_attack_survives_a_side_change_and_inverted_minimum_never_wraps() {
        let mut mix = MonoMix::default();
        block(&mut mix, |_| [16_000, 0]);
        assert_eq!(
            block(&mut mix, |i| [0, if i == 0 { 16_000 } else { 0 }])[0],
            16_000
        );
        block(&mut mix, |_| [0, 0]);
        block(&mut mix, |_| [i16::MAX, i16::MAX]);
        let extreme = block(&mut mix, |_| [i16::MAX, i16::MIN]);
        assert!(extreme.iter().all(|&sample| sample >= i16::MAX - 1));
    }
    #[test]
    fn unequal_independent_lanes_preserve_the_source_balance_and_peak_headroom() {
        for swap in [false, true] {
            let input = |i| {
                let mut pair = [
                    if i % 2 == 0 { 500 } else { -500 },
                    if i % 4 < 2 { 18000 } else { -18000 },
                ];
                if swap {
                    pair.swap(0, 1);
                }
                pair
            };
            let output = block(&mut MonoMix::default(), input);
            for (i, sample) in output.into_iter().enumerate() {
                let pair = input(i);
                let expected = (f64::from(i32::from(pair[0]) + i32::from(pair[1])) * 18000.0
                    / 18500.0)
                    .round();
                assert!((f64::from(sample) - expected).abs() <= 1.0);
                assert!(sample.abs() <= 18000);
            }
        }
    }

    #[test]
    fn one_bit_dither_does_not_pump_a_continuing_hard_pan() {
        for swap in [false, true] {
            let mut mixer = MonoMix::default();
            for quiet in [0, 1, 0] {
                let out = block(&mut mixer, |i| {
                    let mut pair = [16_000, if i % 2 == 0 { quiet } else { -quiet }];
                    if swap {
                        pair.swap(0, 1);
                    }
                    pair
                });
                assert!(out.iter().all(|sample| (15998..=16000).contains(sample)));
            }
        }
    }

    #[test]
    fn a_correlated_full_scale_attack_fits_after_nearly_unity_shared_gains() {
        for sign in [-1, 1] {
            let mut mixer = MonoMix::default();
            block(&mut mixer, |i| [16000, if i % 2 == 0 { 1 } else { -1 }]);
            let out = block(&mut mixer, |i| {
                let carrier = if i % 2 == 0 { i16::MAX } else { i16::MIN };
                [
                    carrier,
                    ((i32::from(carrier) - i32::from(carrier.signum())) * sign) as i16,
                ]
            });
            // The polarity guard changes phase immediately on a null. Any
            // overflow in the subsequent mix would put samples on the wrong side.
            assert!(out
                .iter()
                .enumerate()
                .all(|(i, &v)| { (i % 2 == 0 && v >= 32764) || (i % 2 == 1 && v <= -32764) }));
        }
    }

    #[test]
    fn independent_weights_enter_the_coherent_mix_continuously() {
        let gains = |correlation: f64| {
            let power = [480 * 500 * 500, 480i64 * 18000 * 18000];
            let cross = (correlation * 480.0 * 500.0 * 18000.0).round() as i64;
            MonoMix::default().balance(power, cross, [500, 18000])
        };
        for threshold in [-0.75, -0.25, 0.25, 0.75] {
            let before = gains(threshold - 0.00001);
            let after = gains(threshold + 0.00001);
            assert!(before
                .into_iter()
                .zip(after)
                .all(|(a, b)| (a - b).abs() <= 4));
        }
    }
}
