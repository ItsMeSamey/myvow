use super::*;

const CHANGE: usize = 72_000;

// The decoder's 22 ms jitter test earns 672 frames of extra hold. Releasing it
// publishes up to six frames per 10 ms original. Let the renderer earn its
// separate splice pacing credit on ordinary speaker callbacks.
fn play_recovery(
    width: usize,
    duration: usize,
    observed_channel: usize,
    recovery_budget: usize,
    signal: impl Fn(usize) -> [i16; CHANNELS],
) -> (i16, u64, usize) {
    let ring = SampleRing::playback(BUFFER_SAMPLES);
    let playout = Playout::new();
    let mut written = 0;
    let mut publish = |count| {
        let pcm: Vec<_> = (written..written + count).flat_map(&signal).collect();
        written += count;
        assert_eq!(ring.push_with(&pcm, |_, _| {}), pcm.len());
    };
    publish(1_920);
    let mut output = vec![0; width * CHANNELS];
    let mut granted = 0;
    let mut peak = 0;
    let mut previous: Option<usize> = None;
    let mut notes = 0;
    for tick in 0..duration / width {
        let start = ring.read_cursor() / CHANNELS;
        let rendered = playout.render(&ring, &mut output, crate::PLAYOUT_TARGET_FRAMES);
        assert_eq!(rendered.samples, output.len());
        assert_eq!(rendered.dropped_frames, 0);
        playout.finish_device_buffer(&mut output, &rendered, playout.device_generation());
        if (CHANGE - 1_800..CHANGE + 4_000).contains(&start) {
            for (offset, frame) in output.chunks_exact(CHANNELS).enumerate() {
                let level = frame[observed_channel].abs();
                peak = peak.max(level);
                if level > 48 {
                    let when = tick * width + offset;
                    if previous.is_none_or(|last| when - last > 96) {
                        notes += 1;
                    }
                    previous = Some(when);
                }
            }
        }
        if (tick + 1) * width / 480 > tick * width / 480 {
            publish(480);
            if granted < recovery_budget {
                let frames = (recovery_budget - granted).min(crate::codec::SLEW_FRAMES);
                assert!(playout.add_recovery_frames_for(playout.recovery_epoch(), frames));
                granted += frames;
            }
        }
    }
    assert_eq!(granted, recovery_budget);
    (peak, playout.recovery_spliced_frames(), notes)
}

fn uncorrelated_lead(frame: usize) -> i16 {
    let mut value = (frame as u32).wrapping_add(0x9e37_79b9);
    value ^= value >> 16;
    value = value.wrapping_mul(0x21f0_aaad);
    value ^= value >> 15;
    value = value.wrapping_mul(0x735a_2d97);
    (value as i32 >> 19) as i16
}

#[test]
fn a_recovery_splice_preserves_a_soft_note_between_matching_edges() {
    use std::f64::consts::{PI, TAU};
    for (width, offset, length, floor) in [(192, 208, 288, 0), (120, 480, 480, 16)] {
        let (peak, retired, _) = play_recovery(width, 88_000, 1, 672, |frame| {
            let bed = if frame / 8 % 2 == 0 { floor } else { -floor };
            let note = frame
                .checked_sub(CHANGE + offset)
                .filter(|&i| i < length)
                .map_or(0, |i| {
                    let envelope = (PI * (i as f64 + 0.5) / length as f64).sin().powi(2);
                    (1_024.0 * envelope * (TAU * i as f64 / 32.0).sin()).round() as i16
                });
            [
                if frame < CHANGE {
                    uncorrelated_lead(frame)
                } else {
                    0
                },
                bed + note,
            ]
        });
        assert!(peak > 990, "lost the note with a {width}-frame callback");
        assert!(retired >= 600, "did not recover latency after the note");
    }
}

#[test]
fn phase_aligned_bass_retires_a_funded_recovery_period() {
    use std::f64::consts::TAU;
    for (width, period, phase) in [(96, 576, 180), (120, 600, 185)] {
        let (_, retired, _) = play_recovery(width, CHANGE + 96_000, 1, 672, |frame| {
            if frame < CHANGE {
                [uncorrelated_lead(frame), 0]
            } else {
                let sample =
                    (9_000.0 * (TAU * (frame + phase) as f64 / period as f64).sin()).round() as i16;
                [sample, -sample]
            }
        });
        assert!(retired >= period as u64, "phase-locked at {width}/{period}");
    }
}

#[test]
fn a_soft_harmonic_survives_its_steady_bed() {
    use std::f64::consts::{PI, TAU};
    let (peak, _, _) = play_recovery(192, 88_000, 1, 672, |i| {
        let bed = (1024.0 * (TAU * i as f64 / 64.0).sin()).round() as i16;
        let note = i
            .checked_sub(CHANGE + 208)
            .filter(|&t| t < 48)
            .map_or(0, |t| {
                let envelope = (PI * (t as f64 + 0.5) / 48.0).sin().powi(2);
                (256.0 * envelope * (TAU * t as f64 / 32.0).sin()).round() as i16
            });
        [
            if i < CHANGE { uncorrelated_lead(i) } else { 0 },
            bed + note,
        ]
    });
    assert!(
        peak > 1070,
        "lost the harmonic on its 1024-count bed: {peak}"
    );
}

#[test]
fn successive_soft_notes_remain_separate() {
    use std::f64::consts::{PI, TAU};
    let (peak, _, notes) = play_recovery(192, 88_000, 1, 672, |i| {
        let note = i
            .checked_sub(CHANGE + 208)
            .and_then(|t| {
                if t < 288 {
                    Some(t)
                } else {
                    t.checked_sub(672).filter(|&t| t < 288)
                }
            })
            .map_or(0, |t| {
                let envelope = (PI * (t as f64 + 0.5) / 288.0).sin().powi(2);
                (1024.0 * envelope * (TAU * t as f64 / 32.0).sin()).round() as i16
            });
        [if i < CHANGE { uncorrelated_lead(i) } else { 0 }, note]
    });
    assert!(peak > 990);
    assert_eq!(notes, 2, "the renderer combined or lost a note");
}

#[test]
#[ignore = "run in release mode for the full generated stereo PCM matrix"]
fn funded_soft_note_matrix() {
    use std::f64::consts::{PI, TAU};
    let mut traces = 0;
    for width in [120, 192] {
        for side in [0, 1] {
            for floor in [0_i16, 8, 16, 1_024] {
                for amplitude in [256, 1_024, 4_095, 8_192] {
                    for length in [48, 144, 288, 384, 480] {
                        for offset in [144, 192, 208, 224, 240, 288, 384, 480, 576] {
                            let signal = |i: usize| {
                                let bed = match floor {
                                    1_024 => (f64::from(floor) * (TAU * i as f64 / 64.0).sin())
                                        .round()
                                        as i16,
                                    16 if i / 8 % 2 == 0 => 16,
                                    16 => -16,
                                    _ => {
                                        (i32::from(uncorrelated_lead(i + 4)) * i32::from(floor)
                                            / 4_096) as i16
                                    }
                                };
                                let note = i
                                    .checked_sub(CHANGE + offset)
                                    .filter(|&t| t < length)
                                    .map_or(0, |t| {
                                        let env =
                                            (PI * (t as f64 + 0.5) / length as f64).sin().powi(2);
                                        (f64::from(amplitude) * env * (TAU * t as f64 / 32.0).sin())
                                            .round() as i16
                                    });
                                let mut frame = [0; CHANNELS];
                                frame[1 - side] = if i < CHANGE { uncorrelated_lead(i) } else { 0 };
                                frame[side] = bed + note;
                                frame
                            };
                            for budget in [0, 672] {
                                let (peak, _, _) =
                                    play_recovery(width, 88_000, side, budget, &signal);
                                assert!(peak > floor + 1,
                                    "lost note: width={width}, side={side}, floor={floor}, amplitude={amplitude}, length={length}, offset={offset}, budget={budget}");
                            }
                            traces += 1;
                        }
                    }
                }
            }
        }
    }
    assert_eq!(traces, 2_880);
}

#[test]
fn stereo_tones_defer_to_an_event_in_either_channel() {
    use std::f64::consts::{PI, TAU};
    // These pairs have no shared sample-accurate period within the funded lag.
    for (tones, width, phase) in [([110.0, 157.0], 96, 0), ([120.0, 170.0], 48, 37)] {
        let pick = |side: usize, start: usize, edit: &dyn Fn(f64, f64, usize) -> f64| {
            let ring = SampleRing::playback(BUFFER_SAMPLES);
            let samples: Vec<i16> = (0usize..2_200)
                .flat_map(|i| {
                    std::array::from_fn::<_, CHANNELS, _>(|ch| {
                        let angle = TAU * (i + phase) as f64 * tones[ch] / 48_000.0;
                        let value = if ch == side && (start..start + 48).contains(&i) {
                            let t = i - start;
                            let envelope = (PI * (t as f64 + 0.5) / 48.0).sin().powi(2);
                            edit(angle, envelope, t)
                        } else {
                            12_000.0 * angle.sin()
                        };
                        value.round() as i16
                    })
                })
                .collect();
            assert_eq!(ring.push_with(&samples, |_, _| {}), samples.len());
            ring.recovery_skip(960, width, 0)
        };
        let clean = pick(0, 0, &|angle, _, _| 12_000.0 * angle.sin())
            .expect("steady stereo should release its funded hold");
        assert!(clean > width + 48);
        let start = width + (clean - width - 48) / 2;
        for side in 0..CHANNELS {
            for edit in [
                (|angle: f64, env: f64, t: usize| {
                    12_000.0 * angle.sin() + 256.0 * env * (TAU * t as f64 / 32.0).sin()
                }) as fn(f64, f64, usize) -> f64,
                |angle, env, _| (12_000.0 + 256.0 * env) * angle.sin(),
                |angle, env, _| 12_000.0 * (angle + env * 256.0 / 12_000.0).sin(),
                |angle, _, _| -12_000.0 * angle.sin(),
            ] {
                let skip = pick(side, start, &edit);
                assert!(
                    skip.is_none_or(|lag| lag + width <= start),
                    "splice {skip:?} overlaps the unique event on channel {side}"
                );
            }
        }
    }
}
