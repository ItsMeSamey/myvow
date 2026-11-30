use super::*;
use std::f64::consts::TAU;

fn stereo(slot: usize, hz: [f64; 2]) -> [i16; FRAMES * 2] {
    std::array::from_fn(|sample| {
        let time = (slot * FRAMES + sample / 2) as f64 / f64::from(PCM_HZ);
        (12_000.0 * (TAU * hz[sample % 2] * time).sin()).round() as i16
    })
}

fn energy(block: &[i16], lane: usize, range: std::ops::Range<usize>) -> i64 {
    range.map(|i| i64::from(block[i * 2 + lane]).pow(2)).sum()
}

fn component(pcm: &[i16], lane: usize, hz: f64) -> f64 {
    let (mut re, mut im) = (0.0, 0.0);
    for (i, frame) in pcm.chunks_exact(2).enumerate() {
        let angle = TAU * hz * i as f64 / f64::from(PCM_HZ);
        re += f64::from(frame[lane]) * angle.cos();
        im += f64::from(frame[lane]) * angle.sin();
    }
    re.hypot(im)
}

#[test]
fn native_lookahead_is_expressed_in_output_pcm_frames() {
    unsafe extern "C" {
        fn lc3_delay_samples(dt_us: i32, sr_hz: i32) -> i32;
    }
    // SAFETY: the query takes standard numeric frame and PCM-rate parameters.
    assert_eq!(
        unsafe { lc3_delay_samples(FRAME_US, PCM_HZ) } as usize,
        DELAY_FRAMES
    );
}

#[test]
fn checkpoint_preserves_stereo_noise_state_and_reuses_both_arenas() {
    let mut live = Decoder::new().unwrap();
    let mut shadow = Decoder::new().unwrap();
    let addresses = shadow.contexts.lanes.each_ref().map(|lane| lane.as_ptr());
    // The pinned two-rate implementation always allocates for 48 kHz output.
    for lane in &shadow.contexts.lanes {
        assert_eq!(size_of_val(&**lane), 9_072);
    }
    let mut encoder = Encoder::new().unwrap();
    let mut pcm = [0; FRAMES * 2];
    for frame in 0..8 {
        let mut bits = [0; 80];
        assert!(encoder.encode(2, &stereo(frame, [700.0, 2_100.0]), &mut bits));
        if frame == 7 {
            bits[40..].fill(0xff);
            assert_eq!(
                live.decode(2, Some(&bits), &mut pcm),
                DecodeResult::PartialStereo
            );
        } else {
            assert_eq!(
                live.decode(2, Some(&bits), &mut pcm),
                DecodeResult::Original
            );
        }
    }
    assert_eq!(live.advanced_noise_lane, Some(1));
    shadow.coherent_units = 2;
    live.copy_state_to(&mut shadow);
    assert_eq!(live.advanced_noise_lane, shadow.advanced_noise_lane);
    assert_eq!(live.coherent_units, shadow.coherent_units);
    assert_eq!(live.contexts.profile, shadow.contexts.profile);
    assert_eq!(
        shadow.contexts.lanes.each_ref().map(|lane| lane.as_ptr()),
        addresses
    );
}

#[test]
fn stereo_retains_distinct_channels_and_constrained_mono_remains_audible() {
    let mut encoder = Encoder::new().unwrap();
    let mut decoder = Decoder::new().unwrap();
    let mut out = [0; FRAMES * 2];
    for (channels, bytes) in [(2, 81), (1, 30), (1, 24)] {
        for frame in 0..8 {
            let mut input = stereo(frame, [700.0, 2_100.0]);
            if channels == 1 {
                for pair in input.chunks_exact_mut(2) {
                    pair[1] = -pair[0];
                }
            }
            let mut encoded = vec![0; bytes];
            assert!(encoder.encode(channels, &input, &mut encoded));
            assert_eq!(
                decoder.decode(channels, Some(&encoded), &mut out),
                DecodeResult::Original
            );
        }
        if channels == 2 {
            for (lane, own, other) in [(0, 700.0, 2_100.0), (1, 2_100.0, 700.0)] {
                assert!(component(&out, lane, own) > 5.0 * component(&out, lane, other));
            }
        } else {
            assert!(out.chunks_exact(2).all(|pair| pair[0] == pair[1]));
            assert!(energy(&out, 0, 0..FRAMES) > FRAMES as i64 * 1_000 * 1_000);
        }
    }
}

#[test]
fn invalid_dimensions_do_not_advance_or_write_a_frame() {
    let mut encoder = Encoder::new().unwrap();
    let mut decoder = Decoder::new().unwrap();
    let mut reference = Decoder::new().unwrap();
    let mut expected = [0; FRAMES * 2];
    let mut actual = [0; FRAMES * 2];
    for frame in 0..8 {
        let mut bits = [0; 80];
        assert!(encoder.encode(2, &stereo(frame, [700.0, 2_100.0]), &mut bits));
        if frame == 4 {
            actual.fill(1357);
            assert_eq!(
                decoder.decode(2, Some(&bits[..39]), &mut actual),
                DecodeResult::Invalid
            );
            assert_eq!(
                decoder.decode(0, Some(&bits), &mut actual),
                DecodeResult::Invalid
            );
            assert_eq!(
                decoder.decode(2, Some(&bits), &mut actual[..479]),
                DecodeResult::Invalid
            );
            assert!(actual.iter().all(|&s| s == 1357));
        }
        assert_eq!(
            reference.decode(2, Some(&bits), &mut expected),
            DecodeResult::Original
        );
        assert_eq!(
            decoder.decode(2, Some(&bits), &mut actual),
            DecodeResult::Original
        );
        assert_eq!(actual, expected);
    }
}

#[test]
fn native_decode_distinguishes_partial_stereo_from_full_concealment() {
    let mut decoder = Decoder::new().unwrap();
    let mut actual = [0; FRAMES * 2];
    // liblc3 accepts a zero-filled lane but rejects the all-ones syntax.
    let mut bits = [0; 80];
    assert_eq!(
        decoder.decode(2, Some(&bits), &mut actual),
        DecodeResult::Original
    );
    for lane in 0..2 {
        bits.fill(0);
        bits[lane * 40..(lane + 1) * 40].fill(255);
        assert_eq!(
            decoder.decode(2, Some(&bits), &mut actual),
            DecodeResult::PartialStereo
        );
    }
    bits.fill(255);
    assert_eq!(
        decoder.decode(2, Some(&bits), &mut actual),
        DecodeResult::Concealed
    );
    assert_eq!(
        decoder.decode(2, None, &mut actual),
        DecodeResult::Concealed
    );
    assert_eq!(
        decoder.decode(1, Some(&bits[..40]), &mut actual),
        DecodeResult::Concealed
    );
}

#[test]
fn original_validation_uses_the_coded_rate_and_checks_every_lane() {
    let mut encoder = Encoder::new().unwrap();
    let mut decoder = Decoder::new().unwrap();
    let mut reference = Decoder::new().unwrap();
    let mut actual = [0; FRAMES * 2];
    let mut expected = [0; FRAMES * 2];

    for (slot, (channels, bytes)) in [(1, 20), (1, 29), (2, 59), (2, 60), (2, 81), (1, 30)]
        .into_iter()
        .enumerate()
    {
        let mut bits = vec![0; bytes];
        assert!(encoder.encode(channels, &stereo(slot, [700.0, 2_100.0]), &mut bits));
        assert!(valid_original(channels, &bits));
        for channel in 0..channels {
            let mut damaged = bits.clone();
            damaged[bytes * channel / channels..bytes * (channel + 1) / channels].fill(0xff);
            assert!(!valid_original(channels, &damaged));
        }
        assert!(!valid_original(channels, &bits[..20 * channels - 1]));
        assert_eq!(
            decoder.decode(channels, Some(&bits), &mut actual),
            DecodeResult::Original
        );
        assert_eq!(
            reference.decode(channels, Some(&bits), &mut expected),
            DecodeResult::Original
        );
        assert_eq!(actual, expected);
    }
    assert!(!valid_original(1, &[]));
    assert!(!valid_original(0, &[0; 80]));
    assert!(!valid_original(3, &[0; 80]));
}

#[test]
fn original_validation_matches_native_decode_on_truncated_payloads() {
    let mut encoder = Encoder::new().unwrap();
    let mut decoder = Decoder::new().unwrap();
    let mut out = [0; FRAMES * 2];
    for (channels, bytes) in [(1, 80), (2, 121)] {
        let mut bits = vec![0; bytes];
        assert!(encoder.encode(channels, &stereo(0, [630.0, 1_180.0]), &mut bits));
        for len in 20 * channels..bytes {
            let payload = &bits[..len];
            assert_eq!(
                valid_original(channels, payload),
                decoder.decode(channels, Some(payload), &mut out) == DecodeResult::Original,
                "{channels} channels, {len} bytes"
            );
        }
    }
}

#[test]
fn centered_stereo_stays_centered_after_one_channel_had_to_conceal() {
    for damaged_lane in 0..2 {
        let mut encoder = Encoder::new().unwrap();
        let mut decoder = Decoder::new().unwrap();
        let mut reference = Decoder::new().unwrap();
        let mut out = [0; FRAMES * 2];
        let mut original = [0; FRAMES * 2];
        for slot in 0..=35 {
            let mut bits = [0; 160];
            assert!(encoder.encode(2, &stereo(slot, [1000.0; 2]), &mut bits));
            assert_eq!(
                reference.decode(2, Some(&bits), &mut original),
                DecodeResult::Original
            );
            if slot == 9 {
                bits[80 * damaged_lane..80 * (damaged_lane + 1)].fill(0xff);
            }
            let result = decoder.decode(2, (slot != 34).then_some(&bits[..]), &mut out);
            assert_eq!(
                result,
                if slot == 9 {
                    DecodeResult::PartialStereo
                } else if slot == 34 {
                    DecodeResult::Concealed
                } else {
                    DecodeResult::Original
                }
            );
            if slot == 9 {
                let healthy = 1 - damaged_lane;
                assert!(out
                    .iter()
                    .skip(healthy)
                    .step_by(2)
                    .eq(original.iter().skip(healthy).step_by(2)));
            }
            if slot >= 33 {
                let side_peak = out
                    .chunks_exact(2)
                    .map(|frame| (i32::from(frame[0]) - i32::from(frame[1])).abs())
                    .max()
                    .unwrap();
                assert!(energy(&out, 0, 0..FRAMES) > FRAMES as i64 * 1000 * 1000);
                assert!(side_peak <= 2, "slot {slot}, peak L-R {side_peak}");
            }
        }
    }
}

#[test]
fn unrelated_stereo_keeps_each_native_lanes_concealment() {
    let mut encoder = Encoder::new().unwrap();
    let mut stereo_decoder = Decoder::new().unwrap();
    let mut independent = [Decoder::new().unwrap(), Decoder::new().unwrap()];
    for slot in 0..22 {
        let mut bits = [0; 160];
        assert!(encoder.encode(2, &stereo(slot, [533.0, 1217.0]), &mut bits));
        if slot == 8 {
            bits[80..].fill(0xff);
        }
        let mut actual = [0; FRAMES * 2];
        let result = stereo_decoder.decode(2, (slot != 20).then_some(&bits[..]), &mut actual);
        assert_eq!(
            result,
            if slot == 8 {
                DecodeResult::PartialStereo
            } else if slot == 20 {
                DecodeResult::Concealed
            } else {
                DecodeResult::Original
            }
        );
        for (lane, decoder) in independent.iter_mut().enumerate() {
            let mut expected = [0; FRAMES * 2];
            let payload = &bits[80 * lane..80 * (lane + 1)];
            decoder.decode(1, (slot != 20).then_some(payload), &mut expected);
            assert!(actual
                .iter()
                .skip(lane)
                .step_by(2)
                .eq(expected.iter().step_by(2)));
        }
    }
}

#[test]
fn timely_repair_of_a_missing_unit_uses_the_same_decoder_history() {
    let mut encoder = Encoder::new().unwrap();
    let mut reference = Decoder::new().unwrap();
    let mut repaired = Decoder::new().unwrap();
    let mut expected = [0; FRAMES * 2];
    let mut actual = [0; FRAMES * 2];
    let mut retained = None;
    for frame in 0..9 {
        let mut bits = [0; 80];
        assert!(encoder.encode(2, &stereo(frame, [830.0, 2_150.0]), &mut bits));
        assert_eq!(
            reference.decode(2, Some(&bits), &mut expected),
            DecodeResult::Original
        );
        if frame == 5 {
            retained = Some((bits, expected));
            continue;
        }
        if let Some((previous, previous_pcm)) = retained.take() {
            assert_eq!(
                repaired.decode(2, Some(&previous), &mut actual),
                DecodeResult::Original
            );
            assert_eq!(actual, previous_pcm);
        }
        assert_eq!(
            repaired.decode(2, Some(&bits), &mut actual),
            DecodeResult::Original
        );
        assert_eq!(actual, expected);
    }
}

#[test]
fn active_mono_stereo_transition_preserves_continuous_centered_program() {
    for mono_bytes in [30, 24] {
        for lose_first_new_frame in [false, true] {
            let mut encoder = Encoder::new().unwrap();
            let mut decoder = Decoder::new().unwrap();
            let mut out = [0; FRAMES * 2];
            let mut last_channels = 2;
            for frame in 0..24 {
                let (channels, bytes) = if (8..16).contains(&frame) {
                    (1, mono_bytes)
                } else {
                    (2, 80)
                };
                let mut bits = vec![0; bytes];
                assert!(encoder.encode(channels, &stereo(frame, [1000.0, 1000.0]), &mut bits));
                let lost = lose_first_new_frame && (frame == 8 || frame == 16);
                let result = if lost {
                    decoder.decode(last_channels, None, &mut out)
                } else {
                    last_channels = channels;
                    decoder.decode(channels, Some(&bits), &mut out)
                };
                assert_eq!(
                    result,
                    if lost {
                        DecodeResult::Concealed
                    } else {
                        DecodeResult::Original
                    }
                );
                if matches!(frame, 8 | 9 | 16 | 17) && !lost {
                    // Both 2 ms windows span two complete cycles of the same source tone.
                    for lane in 0..2 {
                        let prefix = energy(&out, lane, 0..96);
                        let body = energy(&out, lane, 240..336);
                        assert!(
                            prefix * 10 > body,
                            "missing overlap at slot {frame}, lane {lane}"
                        );
                        if !lose_first_new_frame {
                            // The windows are five cycles apart. A clean handoff preserves
                            // their phase and level, as well as furnishing nonzero samples.
                            let dot: f64 = (0..96)
                                .map(|i| {
                                    f64::from(out[2 * i + lane])
                                        * f64::from(out[2 * (240 + i) + lane])
                                })
                                .sum();
                            let correlation = dot / ((prefix as f64) * (body as f64)).sqrt();
                            assert!(
                                correlation > 0.95,
                                "phase discontinuity at slot {frame}, lane {lane}"
                            );
                            assert!(
                                prefix * 2 >= body && prefix <= body * 2,
                                "level discontinuity at slot {frame}, lane {lane}"
                            );
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn explicit_reset_discards_the_previous_program() {
    let mut encoder = Encoder::new().unwrap();
    let mut decoder = Decoder::new().unwrap();
    let mut bits = [0; 80];
    let mut out = [0; FRAMES * 2];
    for frame in 0..8 {
        assert!(encoder.encode(2, &stereo(frame, [700.0, 2_100.0]), &mut bits));
        assert_eq!(
            decoder.decode(2, Some(&bits), &mut out),
            DecodeResult::Original
        );
    }

    encoder.reset();
    decoder.reset();
    assert!(encoder.encode(2, &[0; FRAMES * 2], &mut bits));
    assert_eq!(
        decoder.decode(2, Some(&bits), &mut out),
        DecodeResult::Original
    );
    assert!(out.iter().all(|s| s.unsigned_abs() < 8));
}

#[test]
fn entering_mono_preserves_the_retiring_right_channels_overlap() {
    for mono_bytes in [30, 26] {
        let mut encoder = Encoder::new().unwrap();
        let mut decoder = Decoder::new().unwrap();
        let mut out = [0; FRAMES * 2];
        let mut previous_step = 0;
        let mut last_right = 0i32;
        for slot in 0..9 {
            let mut input = stereo(slot, [437.0, 437.0]);
            for frame in input.chunks_exact_mut(2) {
                frame[1] = -frame[0];
            }
            let (channels, bytes) = if slot < 8 { (2, 80) } else { (1, mono_bytes) };
            let mut bits = vec![0; bytes];
            assert!(encoder.encode(channels, &input, &mut bits));
            assert_eq!(
                decoder.decode(channels, Some(&bits), &mut out),
                DecodeResult::Original
            );
            let mut largest_step = 0;
            for frame in out.chunks_exact(2) {
                let right = i32::from(frame[1]);
                largest_step = largest_step.max((right - last_right).abs());
                last_right = right;
            }
            if slot == 8 {
                assert!(
                    largest_step < 4 * previous_step,
                    "right-channel sample step {previous_step} -> {largest_step}"
                );
                assert!(out
                    .chunks_exact(2)
                    .skip(FRAMES - 24)
                    .all(|frame| frame[0] == frame[1]));
            }
            previous_step = largest_step;
        }
    }
}
