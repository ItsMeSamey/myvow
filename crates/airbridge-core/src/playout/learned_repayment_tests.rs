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
    playout.settle_learned_repayment(playout.recovery.load(Ordering::Acquire));
    assert_eq!(playout.learned_repayment_research_state(), (0, 0, 2));
    assert!(!lane.authorized.load(Ordering::Relaxed));

    assert!(playout.add_split_recovery_frames_for(route, 4, 4));
    let receipt = playout.recovery.load(Ordering::Acquire);
    assert!(playout.add_split_recovery_frames_for(route, 3, 0));
    playout.retire_playout_timeline(receipt, 20);
    assert_eq!(playout.recovery_frames(), 7);
}
