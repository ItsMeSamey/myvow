use super::*;
use crate::ring::BufferedReader;

fn stereo_noise(seed: &mut u64, frames: usize) -> Vec<i16> {
    (0..frames * CHANNELS)
        .map(|_| {
            *seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            ((*seed >> 49) as i16 - 16_000) / 2
        })
        .collect()
}

#[test]
fn progressive_repayment_retires_114_after_a_real_shape_rejection() {
    const TARGET: usize = 960;
    const DEBT: usize = 114;
    let queue = SampleRing::playback(BUFFER_SAMPLES);
    let playout = Playout::new();
    let receipt = playout.recovery_epoch();
    let mut seed = 31;
    assert_eq!(queue.push(&stereo_noise(&mut seed, TARGET + DEBT)), (TARGET + DEBT) * CHANNELS);
    assert_eq!(
        queue.probe_recovery_skip(DEBT, RECOVERY_WINDOW, 0),
        RecoveryAttempt::ShapeRejected,
    );
    assert!(playout.add_split_recovery_frames_for(receipt, DEBT, DEBT));
    assert!(playout.learned_repayment.enabled());
    playout.set_buffered_source(receipt, true);
    let mut output = [0; 192 * CHANNELS];
    for tick in 0..3_000 {
        let frames = [96, 144, 192][tick % 3];
        let out = &mut output[..frames * CHANNELS];
        let rendered = playout.render(&queue, out, TARGET);
        assert_eq!(rendered.samples, out.len());
        assert_eq!(rendered.dropped_frames, 0);
        assert!(!rendered.underrun);
        assert_eq!(queue.push(&stereo_noise(&mut seed, frames)), out.len());
        if playout.recovery_frames() == 0 {
            break;
        }
    }
    assert_eq!(playout.recovery_frames(), 0);
    assert_eq!(playout.learned_repayment_research_state(), (0, 0, DEBT));
    assert_eq!(playout.recovery_spliced_frames(), 0);
    assert_eq!(playout.measured_frame_ledger().0, [DEBT, 0, 0]);
    assert_eq!(queue.nominal_len() / CHANNELS, TARGET);
    assert!(!playout.learned_repayment.authorized.load(Ordering::Relaxed));
}

#[test]
fn progressive_repayment_pause_retains_fraction_and_mixed_debt_hands_back_at_whole_frame() {
    const TARGET: usize = 960;
    let queue = SampleRing::playback(BUFFER_SAMPLES);
    let playout = Playout::new();
    let route = playout.recovery_epoch();
    playout.set_buffered_source(route, true);
    assert!(playout.add_split_recovery_frames_for(route, 6, 4));
    let lane = &playout.learned_repayment;
    lane.route.store(route, Ordering::Relaxed);
    lane.authorized.store(true, Ordering::Relaxed);
    lane.fraction.store(RESAMPLE_UNIT - 19, Ordering::Relaxed);
    playout.phase.store(RESAMPLE_UNIT - 19, Ordering::Relaxed);
    playout.primed.store(true, Ordering::Relaxed);
    let _ = playout.take_buffered_interruption();
    let mut seed = 376;
    queue.push(&stereo_noise(&mut seed, TARGET + 320));
    let mut large = [0; 960 * CHANNELS];
    assert_eq!(playout.render(&queue, &mut large, TARGET).samples, large.len());
    assert_eq!(playout.learned_repayment_research_state(), (RESAMPLE_UNIT - 19, 0, 0));
    queue.push(&stereo_noise(&mut seed, 960));
    let mut small = [0; 192 * CHANNELS];
    let before = queue.read_cursor();
    assert_eq!(playout.render(&queue, &mut small, TARGET).samples, small.len());
    assert_eq!((queue.read_cursor() - before) / CHANNELS, 193);
    assert_eq!(playout.learned_repayment_research_state(), (0, 0, 1));
    assert_eq!(playout.recovery_frames(), 5);
    assert_eq!(playout.measured_frame_ledger().0, [4, 0, 0]);
}

#[test]
fn progressive_repayment_unsettled_debit_survives_trim_and_retries_without_reading() {
    let playout = Playout::new();
    let route = playout.recovery_epoch();
    assert!(playout.add_split_recovery_frames_for(route, 10, 8));
    let lane = &playout.learned_repayment;
    lane.route.store(route, Ordering::Relaxed);
    lane.authorized.store(true, Ordering::Relaxed);
    lane.book(2 * RESAMPLE_UNIT + 17);
    lane.settle(|frames| {
        assert_eq!(frames, 2);
        false
    });
    let receipt = playout.recovery.load(Ordering::Acquire);
    assert!(playout.add_split_recovery_frames_for(route, 4, 4));
    playout.retire_playout_timeline(receipt, 20);
    assert_eq!(playout.recovery_frames(), 6);
    assert_eq!(playout.learned_repayment_research_state(), (0, 2, 0));
    playout.settle_learned_repayment(receipt);
    playout.settle_learned_repayment(receipt);
    assert_eq!(playout.recovery_frames(), 4);
    assert_eq!(playout.learned_repayment_research_state(), (0, 0, 2));
    lane.book(RESAMPLE_UNIT);
    playout.request_reset();
    assert!(playout.add_split_recovery_frames_for(playout.recovery_epoch(), 3, 3));
    playout.settle_learned_repayment(receipt);
    assert_eq!(playout.recovery_frames(), 3);
    playout.apply_reset();
    assert_eq!(lane.route.load(Ordering::Relaxed), NO_LEARNED_ROUTE);
    assert_eq!(playout.learned_repayment_research_state(), (0, 0, 2));
    assert!(!lane.authorized.load(Ordering::Relaxed));
}

#[test]
fn progressive_repayment_identity_tracks_stereo_at_both_clock_directions() {
    let queue = SampleRing::playback(BUFFER_SAMPLES);
    let reader = BufferedReader::new();
    let mut seed = 987;
    for rate in [RESAMPLE_UNIT - 15, RESAMPLE_UNIT, RESAMPLE_UNIT + 15] {
        let input = stereo_noise(&mut seed, 1400);
        // Distinct, perfectly linked channels make any phase-dependent
        // channel mix or divergence visible without real-media input.
        let signal: Vec<_> = input.iter().step_by(CHANNELS).flat_map(|&x| [x, -x]).collect();
        assert_eq!(queue.push(&signal), signal.len());
        let mut phase = 127;
        let mut fraction = 19;
        let mut output = [0; 192 * CHANNELS];
        for requested in [96, 192, 144] {
            let before = queue.read_cursor();
            let phase_before = phase;
            let budget = requested as u32 * LEARNED_REPAYMENT_STEP - 3;
            let (read, next) = reader.read_nominal_advance(
                &queue, &mut output[..requested * CHANNELS], &mut phase, rate,
                LEARNED_REPAYMENT_STEP, budget, fraction, 7,
            ).unwrap();
            assert_eq!(read.samples, requested * CHANNELS);
            let actual = actual_extra_advance(
                (queue.read_cursor() - before) / CHANNELS, phase_before, phase, requested, rate,
            );
            assert_eq!(actual, i64::from(budget));
            assert_eq!(next - fraction, budget);
            assert!(output[..read.samples].chunks_exact(CHANNELS).all(|p| (p[0] as i32 + p[1] as i32).abs() <= 2));
            fraction = next % RESAMPLE_UNIT;
        }
        queue.discard(usize::MAX);
        reader.invalidate_history();
    }
}

#[test]
fn progressive_repayment_tone_matches_its_slightly_faster_source_clock() {
    let queue = SampleRing::playback(BUFFER_SAMPLES);
    let reader = BufferedReader::new();
    let frequencies = [731.0, 1237.0];
    let tone = |i: f64, hz: f64| {
        (9000.0 * (std::f64::consts::TAU * i * hz / f64::from(SAMPLE_RATE)).sin()) as i16
    };
    let input: Vec<_> = (0..1200)
        .flat_map(|i| frequencies.map(|hz| tone(f64::from(i), hz)))
        .collect();
    queue.push(&input);
    let mut output = [0; 512 * CHANNELS];
    let mut phase = 0;
    let (read, extra) = reader.read_nominal_advance(
        &queue, &mut output, &mut phase, RESAMPLE_UNIT, LEARNED_REPAYMENT_STEP,
        512 * LEARNED_REPAYMENT_STEP, 0, 7,
    ).unwrap();
    assert_eq!(read.samples, output.len());
    assert_eq!(extra, 512 * LEARNED_REPAYMENT_STEP);
    let fitted = 1.0 + f64::from(LEARNED_REPAYMENT_STEP) / f64::from(RESAMPLE_UNIT);
    let mut warped = 0_i64;
    let mut ordinary = 0_i64;
    let mut peak_error = 0_i64;
    for (i, frame) in output.chunks_exact(CHANNELS).enumerate().skip(8) {
        for (channel, &sample) in frame.iter().enumerate() {
            let expected = tone(i as f64 * fitted, frequencies[channel]);
            let error = (i64::from(sample) - i64::from(expected)).abs();
            warped += error;
            peak_error = peak_error.max(error);
            ordinary += (i64::from(sample) - i64::from(input[i * CHANNELS + channel])).abs();
        }
    }
    let mean_error = warped as f64 / ((512 - 8) * CHANNELS) as f64;
    eprintln!("learned tone render: shift={:.3}ppm, mean absolute error={mean_error:.3} counts, peak={peak_error} counts",
        (fitted - 1.0) * 1_000_000.0);
    assert!(warped < ordinary / 4, "{warped} vs {ordinary}");
    assert!(mean_error < 64.0 && peak_error < 256);
}

#[test]
fn progressive_repayment_keeps_impulse_and_ramp_in_separate_channels() {
    let queue = SampleRing::playback(BUFFER_SAMPLES);
    let reader = BufferedReader::new();
    let input: Vec<_> = (0..1300)
        .flat_map(|i| [if i == 89 { 16_000 } else { 0 }, 1500 + i])
        .collect();
    queue.push(&input);
    let mut output = [0; 192 * CHANNELS];
    let mut phase = RESAMPLE_UNIT - 256;
    let (read, extra) = reader.read_nominal_advance(
        &queue, &mut output, &mut phase, RESAMPLE_UNIT, LEARNED_REPAYMENT_STEP,
        192 * LEARNED_REPAYMENT_STEP, 0, 7,
    ).unwrap();
    assert_eq!(read.samples, output.len());
    assert_eq!(extra, 192 * LEARNED_REPAYMENT_STEP);
    let mut peak = (0, 0);
    for (i, frame) in output.chunks_exact(CHANNELS).enumerate() {
        if frame[0] > peak.1 {
            peak = (i, frame[0]);
        }
        assert!((i32::from(frame[1]) - (1500 + i as i32)).abs() <= 2);
        if i.abs_diff(88) > crate::ring::BUFFERED_SUPPORT_FRAMES + 1 {
            assert_eq!(frame[0], 0);
        }
    }
    assert_eq!(peak.0, 88);
    assert!(peak.1 > 14_000);
}

#[test]
fn insufficient_or_guarded_source_does_not_count_as_shape_rejection() {
    let short = SampleRing::playback(BUFFER_SAMPLES);
    short.push(&[0; 200 * CHANNELS]);
    assert_eq!(
        short.probe_recovery_skip(114, RECOVERY_WINDOW, 0),
        RecoveryAttempt::Unavailable,
    );
    let queue = SampleRing::playback(BUFFER_SAMPLES);
    let standby = queue.prepare_standby().unwrap();
    standby.arm(queue.write_cursor(), queue.read_cursor()).unwrap();
    queue.push(&[0; 1200 * CHANNELS]);
    assert_eq!(
        queue.probe_recovery_skip(114, RECOVERY_WINDOW, 0),
        RecoveryAttempt::Unavailable,
    );
    let mut output = [0; 192 * CHANNELS];
    let mut phase = 0;
    assert!(BufferedReader::new().read_nominal_advance(
        &queue, &mut output, &mut phase, RESAMPLE_UNIT, LEARNED_REPAYMENT_STEP,
        192 * LEARNED_REPAYMENT_STEP, 0, 7,
    ).is_none());
    assert_eq!(queue.read_cursor(), 0);
}

#[test]
fn progressive_partial_exhaustion_retires_old_timeline_before_immediate_refill() {
    const TARGET: usize = 960;
    const DEBT: usize = 114;
    let queue = SampleRing::playback(BUFFER_SAMPLES);
    let playout = Playout::new();
    let route = playout.recovery_epoch();
    playout.set_buffered_source(route, true);
    assert!(playout.add_split_recovery_frames_for(route, DEBT, DEBT));
    let _ = playout.take_buffered_interruption();
    playout.recovery_credit.store(DEBT * RESAMPLE_UNIT as usize, Ordering::Relaxed);
    let mut seed = 31;
    assert_eq!(queue.push(&stereo_noise(&mut seed, TARGET + DEBT)), (TARGET + DEBT) * CHANNELS);
    assert_eq!(queue.probe_recovery_skip(DEBT, RECOVERY_WINDOW, 0), RecoveryAttempt::ShapeRejected);
    let generation = playout.device_generation();
    let mut small = [0; 192 * CHANNELS];
    let first = playout.render(&queue, &mut small, TARGET);
    playout.finish_device_buffer(&mut small, &first, generation);
    assert_eq!(first.samples, small.len());
    assert_eq!(playout.learned_repayment_research_state(), (192 * LEARNED_REPAYMENT_STEP, 0, 0));
    assert_eq!(playout.playing_route(), None);
    let mut large = [0; 960 * CHANNELS];
    let partial = playout.render(&queue, &mut large, TARGET);
    playout.finish_device_buffer(&mut large, &partial, generation);
    assert!(partial.samples > 0 && partial.samples < large.len() && partial.underrun);
    assert_eq!(partial.dropped_frames, 0);
    assert_eq!(queue.nominal_len(), 0);
    assert_eq!(playout.learned_repayment_research_state(), (0, 0, 0));
    assert_eq!(playout.learned_repayment_exhaustion_state(), (0, DEBT));
    assert_eq!(playout.recovery_frames(), 0);
    assert_eq!(playout.phase.load(Ordering::Relaxed), 0);
    assert!(!playout.learned_repayment.authorized.load(Ordering::Relaxed));
    queue.push(&stereo_noise(&mut seed, TARGET + 192));
    let resumed = playout.render(&queue, &mut small, TARGET);
    playout.finish_device_buffer(&mut small, &resumed, generation);
    assert_eq!(resumed.samples, small.len());
    assert_eq!(playout.playing_route(), Some(route));
    assert_eq!(playout.learned_repayment_research_state(), (0, 0, 0));
    assert_eq!(playout.learned_repayment_exhaustion_state(), (0, DEBT));
}

#[test]
fn settled_progressive_episode_does_not_change_a_later_trim_receipt() {
    let playout = Playout::new();
    let route = playout.recovery_epoch();
    let lane = &playout.learned_repayment;
    assert!(playout.add_split_recovery_frames_for(route, 2, 2));
    lane.route.store(route, Ordering::Relaxed);
    lane.authorized.store(true, Ordering::Relaxed);
    lane.book(2 * RESAMPLE_UNIT);
    assert!(lane.owns_timeline(route));
    playout.settle_learned_repayment(playout.recovery.load(Ordering::Acquire));
    assert_eq!(playout.learned_repayment_research_state(), (0, 0, 2));
    assert!(!lane.owns_timeline(route));

    let legacy = Playout::new();
    legacy.disable_learned_repayment_for_test();
    for candidate in [&playout, &legacy] {
        assert!(candidate.add_split_recovery_frames_for(route, 4, 4));
        let receipt = candidate.recovery.load(Ordering::Acquire);
        // The physical trim precedes a producer deposit of ordinary debt.
        // It can spend the old learned allowance, leaving the new debt.
        assert!(candidate.add_split_recovery_frames_for(route, 3, 0));
        candidate.retire_playout_timeline(receipt, 20);
        let debt = RecoveryDebt::unpack(candidate.recovery.load(Ordering::Acquire));
        assert_eq!((debt.ordinary, debt.learned), (3, 0));
    }
}

#[cfg(feature = "audio-latency")]
#[test]
fn session_timed_marker_tracks_fir_through_progressive_handoff() {
    use crate::{CaptureTiming, Config, Mode, PairingKey, Session, codec};

    const FRAMES: usize = 192;
    const MARK: usize = 80;
    const DEBT: usize = 114;
    const IMPULSE: i16 = 4_096;
    const STAMP_UNCERTAINTY_NS: u64 = 100_000;

    let session = || {
        let session = Session::start(Config {
            bind: "127.0.0.1:0".parse().unwrap(),
            mode: Mode::Host,
            key: PairingKey::generate().unwrap(),
        })
        .unwrap();
        session.shutdown();
        session.inner.connected.store(true, Ordering::Release);
        session.inner.stopped.store(false, Ordering::Release);
        session
    };
    let timed = session();
    let plain = session();
    let t = &timed.inner;
    let p = &plain.inner;
    let route = t.playout.recovery_epoch();
    let plain_route = p.playout.recovery_epoch();
    let timing_epoch = t.latency.epoch.load(Ordering::Acquire);
    let commitment = t.latency.presentation_admission(
        t.audio_evidence.link_generation.load(Ordering::Acquire),
    );
    let target = t.playout_target_frames();
    let mut seed = 31;
    let mut linked = |frames| {
        stereo_noise(&mut seed, frames).chunks_exact(CHANNELS)
            .flat_map(|pair| [pair[0], -pair[0]]).collect::<Vec<_>>()
    };
    let prefix = linked(target + DEBT);
    let publish = |shared: &crate::Shared, route, pcm: &[i16], debt, tag| {
        let state = codec::OutputState {
            buffered: true,
            interrupts_clean_playback: false,
            measured_recovery: (debt != 0).then_some((route, debt)),
            timing_recovery: 0,
        };
        assert_eq!(shared.enqueue_decoded_playback(route, pcm, debt, state, |cursor, written| {
            shared.latency.playback.store_decoded(cursor, written, pcm.len(), tag, timing_epoch, route);
        }), pcm.len());
    };
    publish(t, route, &prefix, DEBT, None);
    publish(p, plain_route, &prefix, DEBT, None);
    assert_eq!(t.playback.probe_recovery_skip(DEBT, RECOVERY_WINDOW, 0), RecoveryAttempt::ShapeRejected);

    let mut observed_advance = false;
    let mut heard_during_advance = false;
    let mut heard_after_handoff = false;
    let mut previous_mark = None;
    let mut handoff_callbacks = 0;
    let mut supplied = prefix.clone();
    for tick in 0..3_000 {
        let read_before = t.playback.read_cursor();
        let write_before = t.playback.write_cursor();
        let clock_before = t.playout.playback_clock_for_test();
        let plain_clock_before = p.playout.playback_clock_for_test();
        let before = t.playout.learned_repayment_research_state();
        let pending = t.playout.recovery_frames();
        let mut a = [0; FRAMES * CHANNELS];
        let mut b = [0; FRAMES * CHANNELS];
        let timing = timed.pull_playback_timed(&mut a);
        assert_eq!(timing.samples, a.len());
        assert_eq!(plain.pull_playback(&mut b), b.len());
        assert_eq!(t.playback.read_cursor(), p.playback.read_cursor());
        assert_eq!(t.playout.recovery_epoch(), route);
        let after = t.playout.learned_repayment_research_state();
        assert_eq!(after, p.playout.learned_repayment_research_state());
        assert!(a.chunks_exact(CHANNELS).all(|v| (i32::from(v[0]) + i32::from(v[1])).abs() <= 2));
        let advancing = before.0 != after.0 || before.2 != after.2;
        observed_advance |= advancing;
        if let Some((output, mark)) = timing.marker {
            assert_eq!(mark.epoch, timing_epoch);
            assert_eq!(mark.route_epoch, route);
            assert!(previous_mark.is_none_or(|at| at < mark.timing.time_ns));
            previous_mark = Some(mark.timing.time_ns);
            // Only the timed lane has an impulse at the exact tagged input.
            // The output delta witnesses source support independently of
            // the timestamp mapper's own interpolation arithmetic.
            let delta = i32::from(a[output * CHANNELS]) - i32::from(b[output * CHANNELS]);
            let right = i32::from(a[output * CHANNELS + 1]) - i32::from(b[output * CHANNELS + 1]);
            assert!((delta + right).abs() <= 4);
            let ns_for_frames = |frames: u64| {
                (frames * 1_000_000_000).div_ceil(u64::from(crate::SAMPLE_RATE))
            };
            let added = mark.timing.uncertainty_ns.checked_sub(STAMP_UNCERTAINTY_NS).unwrap();
            assert!([0, ns_for_frames(1), ns_for_frames(crate::ring::BUFFERED_SUPPORT_FRAMES as u64)]
                .contains(&added), "unexpected mapping error bound {added} ns");
            let interior = output > 0 && output + 1 < FRAMES;
            let witnessed_at_center = delta.abs() > 2;
            let publication_tick = ((mark.timing.time_ns - 100_000_000) / 4_000_000) as usize;
            let expected_cursor = prefix.len() + (publication_tick * FRAMES + MARK) * CHANNELS;
            assert_eq!(mark.cursor, expected_cursor, "published marker changed source coordinate");
            let (phase_after, fitted_rate) = t.playout.playback_clock_for_test();
            let nominal = i64::from(fitted_rate);
            let consumed = (t.playback.read_cursor() - read_before) / CHANNELS;
            let extra = consumed as i64 * i64::from(RESAMPLE_UNIT)
                + i64::from(phase_after) - i64::from(clock_before.0) - FRAMES as i64 * nominal;
            assert!((0..=FRAMES as i64 * i64::from(LEARNED_REPAYMENT_STEP)).contains(&extra));
            let source = ((mark.cursor - read_before) / CHANNELS) as i64 * i64::from(RESAMPLE_UNIT);
            let distance = |frame: usize| {
                let advance = (frame as i64 * i64::from(LEARNED_REPAYMENT_STEP)).min(extra);
                source.abs_diff(i64::from(clock_before.0) + frame as i64 * nominal + advance)
            };
            assert_eq!(
                distance(output),
                (0..FRAMES).map(distance).min().unwrap(),
                "marker is not at the closest supplied source coordinate (tick {tick})",
            );

            // Both FIR outputs may be limited to the same neighboring
            // extremum. In that case the marked input still changes samples
            // within its support, although its mapped center is unchanged.
            let span = crate::ring::BUFFERED_SUPPORT_FRAMES;
            let output_start = output.saturating_sub(span);
            let output_end = (output + span + 1).min(FRAMES);
            let supported = (output_start..output_end).any(|frame| {
                let i = frame * CHANNELS;
                let left = i32::from(a[i]) - i32::from(b[i]);
                let right = i32::from(a[i + 1]) - i32::from(b[i + 1]);
                left.abs() > 2 && (left + right).abs() <= 4
            });
            if interior && !supported {
                let output_window: Vec<_> = (output_start..output_end).map(|frame| {
                    let i = frame * CHANNELS;
                    (frame, [a[i], a[i + 1]], [b[i], b[i + 1]],
                        [i32::from(a[i]) - i32::from(b[i]), i32::from(a[i + 1]) - i32::from(b[i + 1])])
                }).collect();
                let source_frame = mark.cursor / CHANNELS;
                let source_start = source_frame.saturating_sub(span);
                let source_end = (source_frame + span + 1).min(supplied.len() / CHANNELS);
                let source_window: Vec<_> = (source_start..source_end).map(|frame| {
                    let i = frame * CHANNELS;
                    let mut marked = [supplied[i], supplied[i + 1]];
                    if frame == source_frame {
                        marked[0] += IMPULSE;
                        marked[1] -= IMPULSE;
                    }
                    (frame, [supplied[i], supplied[i + 1]], marked)
                }).collect();
                eprintln!(
                    "tick={tick} tag={mark:?} output={output} route={route} read={read_before}..{} write={write_before} clock={clock_before:?}->{:?} control_clock={plain_clock_before:?}->{:?} pending={pending}->{} advance={before:?}->{after:?} added_uncertainty_ns={added}",
                    t.playback.read_cursor(), t.playout.playback_clock_for_test(),
                    p.playout.playback_clock_for_test(), t.playout.recovery_frames(),
                );
                eprintln!("output frame/timed/plain/delta={output_window:?}");
                eprintln!("source frame/plain/timed={source_window:?}");
            }
            assert!(!interior || supported, "mapped interior support lacks an impulse at {output}: {delta}");
            heard_during_advance |= advancing && interior && witnessed_at_center;
            heard_after_handoff |= pending == 0 && observed_advance && interior && witnessed_at_center;
        }
        if pending == 0 && observed_advance {
            handoff_callbacks += 1;
            if handoff_callbacks == 8 {
                break;
            }
        }
        let base = linked(FRAMES);
        supplied.extend_from_slice(&base);
        let mut marked = base.clone();
        marked[MARK * CHANNELS] += IMPULSE;
        marked[MARK * CHANNELS + 1] -= IMPULSE;
        let tag = codec::AudioTag {
            frame: MARK,
            timing: CaptureTiming { time_ns: 100_000_000 + tick * 4_000_000, uncertainty_ns: STAMP_UNCERTAINTY_NS },
            commitment,
        };
        publish(t, route, &marked, 0, Some(tag));
        publish(p, plain_route, &base, 0, None);
    }
    assert!(heard_during_advance, "no tag exercised a progressive FIR read");
    assert!(heard_after_handoff, "no tag survived the ordinary callback handoff");
    assert_eq!(t.playout.learned_repayment_research_state(), (0, 0, DEBT));
    assert_eq!(t.playout.recovery_frames(), 0);
    assert_eq!(t.playout.recovery_spliced_frames(), 0);
}
