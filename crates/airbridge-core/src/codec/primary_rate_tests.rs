use super::*;

#[test]
fn a_clean_delay_step_recovers_quality_and_a_new_step_still_reduces_it() {
    let mut control = RateControl::default();
    control.observe(0, Some((0, 8_000)));
    // The first step can undershoot the later steady band.
    control.observe(0, Some((350, 28_500)));
    assert!(control.rate.bitrate < START_RATE);

    // A small amount of jitter and 1% media loss should still allow this path
    // to establish its new delay floor and return to stereo-quality bitrate.
    for i in 2..=160 {
        let jitter = [29_000, 31_000, 30_000][(i % 3) as usize];
        control.observe(10, Some((350 * i, jitter)));
    }
    let recovered = control.rate.bitrate;
    assert!(
        recovered >= START_RATE,
        "stable path retained {recovered} bps"
    );

    control.observe(0, Some((350 * 161, 55_000)));
    assert!(control.rate.bitrate < recovered);
}

#[test]
fn repeated_observations_and_a_continuously_growing_queue_do_not_raise_the_floor() {
    let mut control = RateControl::default();
    control.observe(0, Some((0, 8_000)));
    control.observe(0, Some((350, 30_000)));
    for _ in 0..160 {
        control.observe(0, Some((350, 30_000)));
    }
    let before_new_delay = control.rate.bitrate;
    control.observe(0, Some((700, 37_000)));
    assert!(
        control.rate.bitrate < before_new_delay,
        "repeating one 30 ms reading incorrectly established a new floor"
    );

    // The delay difference in one 350 ms interval is only half a millisecond.
    // Across a candidate window this is continuous queue growth, not jitter.
    for i in 1..=80 {
        control.observe(0, Some((700 + 350 * i, 37_000 + 500 * i)));
    }
    assert_eq!(control.rate.bitrate, MIN_RATE);
}

#[test]
fn a_bounded_elevated_rtt_holds_after_the_initial_and_peak_cuts() {
    let mut control = RateControl::default();
    control.observe(0, Some((0, 6_000)));
    control.observe(0, Some((350, 30_000)));
    assert_eq!(control.rate.bitrate, 51_000);
    control.observe(0, Some((700, 42_000)));
    assert_eq!(control.rate.bitrate, 40_000);

    for probe in 3..=160 {
        let rtt = if probe % 2 == 0 { 42_000 } else { 30_000 };
        control.observe(0, Some((350 * probe, rtt)));
        assert_eq!(control.rate.bitrate, 40_000, "probe {probe}");
    }

    // A slow rise after the recurring peak still exhausts the rate budget.
    for probe in 1..=80 {
        control.observe(0, Some((350 * (160 + probe), 42_000 + 500 * probe)));
    }
    assert_eq!(control.rate.bitrate, MIN_RATE);
}

#[test]
fn a_previous_spike_does_not_pay_for_a_longer_climb_below_it() {
    let mut control = RateControl::default();
    for (probe, (rtt, expected)) in [
        (6_000, 64_000),
        (30_000, 51_000),
        (36_000, 40_000),
        (150_000, 32_000), // the spike also pays for the second upward step
        (30_000, 32_000),
        (36_000, 32_000),
        (42_000, 32_000), // another two-step climb is already paid
        (48_000, 25_000), // the third step shows a longer climb
        (54_000, 24_000),
    ]
    .into_iter()
    .enumerate()
    {
        control.observe(0, Some((350 * probe as u64, rtt)));
        assert_eq!(control.rate.bitrate, expected, "probe {probe}");
    }
}

#[test]
fn a_repeated_multistep_rise_below_a_paid_spike_stays_paid() {
    let mut control = RateControl::default();
    for (probe, (rtt, expected)) in [
        (6_000, 64_000),
        (150_000, 51_000),
        (30_000, 51_000),
        (36_000, 51_000),
        (42_000, 40_000), // the first two-step climb is new evidence
    ]
    .into_iter()
    .enumerate()
    {
        control.observe(0, Some((350 * probe as u64, rtt)));
        assert_eq!(control.rate.bitrate, expected, "probe {probe}");
    }
    for probe in 5..=160 {
        let rtt = [30_000, 36_000, 42_000][(probe as usize - 5) % 3];
        control.observe(0, Some((350 * probe, rtt)));
        assert_eq!(control.rate.bitrate, 40_000, "probe {probe}");
    }
}

#[test]
fn a_slow_rtt_climb_below_a_paid_spike_still_cuts() {
    let mut control = RateControl::default();
    control.observe(0, Some((0, 6_000)));
    control.observe(0, Some((350, 150_000)));
    assert_eq!(control.rate.bitrate, 51_000);
    for probe in 0..=80 {
        control.observe(0, Some((350 * (2 + probe), 30_000 + 500 * probe)));
    }
    assert_eq!(control.rate.bitrate, MIN_RATE);
}

#[test]
fn small_peak_drift_does_not_count_as_multiple_material_rises() {
    let mut control = RateControl::default();
    control.observe(0, Some((0, 6_000)));
    control.observe(0, Some((350, 30_000)));
    control.observe(0, Some((700, 34_100)));
    assert_eq!(control.rate.bitrate, 40_000);
    for wave in 1..=4 {
        let low = 30_000 + 100 * wave;
        let high = low + 4_100;
        control.observe(0, Some((350 * (2 * wave + 1), low)));
        control.observe(0, Some((350 * (2 * wave + 2), high)));
        assert_eq!(control.rate.bitrate, 40_000, "wave {wave}");
    }
}

#[test]
fn a_higher_trough_cuts_without_forgetting_the_paid_peak() {
    let mut control = RateControl::default();
    for (probe, (rtt, expected)) in [
        (6_000, 64_000),
        (50_000, 51_000),
        (30_000, 51_000),
        (50_000, 51_000), // first complete swing measures the trough
        (34_000, 51_000),
        (50_000, 51_000), // exactly four milliseconds of trough growth
        (35_000, 51_000),
        (42_000, 40_000), // changed trough even with a lower peak
        (30_000, 40_000),
        (50_000, 40_000), // the same peak remains paid
        (35_000, 40_000),
        (50_000, 40_000), // the lower dip did not rearm the trough
        (35_000, 40_000),
        (54_000, 40_000), // exactly four milliseconds of peak growth
        (35_000, 40_000),
        (55_000, 32_000), // genuine higher peak
    ]
    .into_iter()
    .enumerate()
    {
        control.observe(0, Some((350 * probe as u64, rtt)));
        assert_eq!(control.rate.bitrate, expected, "probe {probe}");
    }
}

#[test]
fn a_probe_gap_breaks_trough_evidence_and_keeps_paid_rate() {
    let mut control = RateControl::default();
    control.observe(0, Some((0, 6_000)));
    control.observe(0, Some((350, 30_000)));
    control.observe(0, Some((700, 42_000)));
    control.observe(0, Some((1_050, 30_000)));

    for sample in [
        Some((0, 6_000)),
        Some((1_050, 6_000)),
        Some((1_050, 30_000)),
        None,
    ] {
        control.observe(0, sample);
        assert_eq!(control.rate.bitrate, 40_000);
    }

    for (at, rtt, expected) in [
        (2_100, 42_000, 40_000), // returning peak after a gap
        (3_150, 36_000, 40_000),
        (3_500, 42_000, 40_000), // elapsed gap obscures the preceding fall
        (3_850, 36_000, 40_000),
        (4_200, 42_000, 32_000), // fresh fall and rise establish the higher trough
        (5_250, 48_000, 25_000), // a fresh higher peak still cuts after a gap
    ] {
        control.observe(0, Some((at, rtt)));
        assert_eq!(control.rate.bitrate, expected, "probe at {at} ms");
    }
}

#[test]
fn fresh_loss_still_reduces_rate_when_feedback_reuses_paid_rtt() {
    let mut control = RateControl::default();
    control.observe(0, Some((0, 6_000)));
    control.observe(0, Some((350, 30_000)));
    control.observe(0, Some((700, 42_000)));
    control.observe(0, Some((1_050, 30_000)));
    control.observe(0, Some((1_400, 42_000)));
    assert_eq!(control.rate.bitrate, 40_000);

    control.observe(100, Some((1_400, 42_000)));
    assert_eq!(control.rate.bitrate, 32_000);
    control.observe(0, Some((1_400, 42_000)));
    assert_eq!(control.rate.bitrate, 32_000);
    control.observe(0, Some((1_750, 42_000)));
    assert_eq!(control.rate.bitrate, 25_000);
}

#[test]
fn a_target_change_keeps_the_paid_delay_and_clear_rtt_rearms_it() {
    let mut control = RateControl::default();
    control.observe(0, Some((0, 6_000)));
    control.observe(0, Some((350, 30_000)));
    control.observe(0, Some((700, 42_000)));
    assert_eq!(control.rate.bitrate, 40_000);

    control.select_bitrate(30);
    let reduced = control.rate.bitrate;
    assert!(reduced < 40_000);
    control.select_bitrate(160);
    assert_eq!(control.rate.bitrate, reduced);
    control.observe(0, Some((1_050, 30_000)));
    control.observe(0, Some((1_400, 42_000)));
    assert_eq!(control.rate.bitrate, reduced);

    control.observe(0, Some((1_750, 6_000)));
    control.observe(0, Some((2_100, 42_000)));
    assert_eq!(control.rate.bitrate, 27_000);
}

#[test]
fn stable_delay_cannot_override_sustained_real_media_loss() {
    for loss in [300, 750] {
        let mut control = RateControl::default();
        control.observe(0, Some((0, 8_000)));
        for i in 1..=160 {
            control.observe(loss, Some((350 * i, 30_000)));
            if i >= 8 {
                assert_eq!(control.rate.bitrate, MIN_RATE, "loss={loss}, sample={i}");
            }
        }
    }
}

#[test]
fn clean_feedback_selects_full_stereo_and_recovers_it_after_congestion() {
    let mut control = RateControl::default();
    let mut tick = 0;
    for (loss, format, target_bps, primary_bps) in [
        (0, PrimaryFormat::Lc3Stereo10, MAX_RATE, 160_000),
        (300, PrimaryFormat::Lc3Mono10, MIN_RATE, 20_800),
        (0, PrimaryFormat::Lc3Stereo10, MAX_RATE, 160_000),
    ] {
        for _ in 0..240 {
            control.observe(loss, Some((tick, 8_000)));
            tick += 350;
        }
        let target = control.rate.bitrate;
        assert_eq!(target, target_bps);
        let encoding = control.rate.primary_encoding(100);
        assert_eq!(encoding.format, format);
        assert_eq!(encoding.bitrate(), primary_bps);
    }
}

#[test]
fn manual_primary_starts_at_requested_quality_and_retains_congestion_backoff() {
    use crate::{OpusSignal, SendChannels, SendCodec};
    let mut control = RateControl::default();
    control.select_bitrate(160);
    let plan = |rate| {
        PrimaryEncoding::selected(
            rate,
            100,
            SendCodec::Lc3,
            160,
            SendChannels::Stereo,
            OpusSignal::Music,
        )
    };
    assert_eq!(plan(control.rate).bitrate(), 160_000);
    for i in 0..8 {
        control.observe(300, Some((i * 350, 8_000)));
    }
    assert_eq!(plan(control.rate).format, PrimaryFormat::Lc3Mono10);
    assert!(plan(control.rate).bitrate() < 32_000);
    for i in 8..400 {
        control.observe(0, Some((i * 350, 8_000)));
    }
    assert_eq!(plan(control.rate).bitrate(), 160_000);
}

#[test]
fn raising_a_target_during_pressure_preserves_the_reduced_link_budget() {
    let mut control = RateControl::default();
    for tick in 0..240 {
        control.observe(0, Some((tick * 350, 8_000)));
    }
    assert_eq!(control.rate.bitrate, MAX_RATE);
    control.observe(100, Some((240 * 350, 8_000)));
    let reduced = control.rate.bitrate;
    assert!(reduced > START_RATE && reduced < MAX_RATE);
    control.select_bitrate(160);
    assert_eq!(control.rate.bitrate, reduced);
}

#[test]
fn sparse_single_omissions_do_not_pin_a_manual_target_at_the_floor() {
    let mut control = RateControl::default();
    control.select_bitrate(160);
    let target = control.rate.bitrate;
    control.observe(0, Some((0, 8_000)));
    control.observe(200, Some((250, 8_000)));
    assert!(control.rate.bitrate < target);
    // One lost 10 ms packet every two seconds is 0.5% overall.
    for tick in 2..=200 {
        let loss = if tick % 8 == 0 { 40 } else { 0 };
        control.observe(loss, Some((tick * 250, 8_000)));
    }
    assert_eq!(control.rate.bitrate, target);
    let mut native = PrimaryEncoder::new().unwrap();
    let mut payload = [0; MAX_PACKET];
    let pcm: [i16; FRAME_SAMPLES] = std::array::from_fn(|i| {
        // Distinct 300 Hz and 900 Hz tones on the two source channels.
        let hz = if i % 2 == 0 { 300.0 } else { 900.0 };
        (12000.0 * (std::f64::consts::TAU * hz * (i / 2) as f64 / 48000.0).sin()) as i16
    });
    let mut encode = |rate| {
        let plan = PrimaryEncoding::selected(rate, 100, crate::SendCodec::Lc3, 160,
            crate::SendChannels::Auto, crate::OpusSignal::Music);
        (plan.format, native.encode(&pcm, plan, &mut payload).unwrap())
    };
    assert_eq!(encode(control.rate), (PrimaryFormat::Lc3Stereo10, 200));
    for tick in 201..=225 {
        control.observe(40, Some((tick * 250, 8_000)));
    }
    assert_eq!(control.rate.bitrate, MIN_RATE);
    assert_eq!(encode(control.rate), (PrimaryFormat::Lc3Mono10, 26));
}

#[test]
fn isolated_loss_requires_a_level_measured_path() {
    for rtt in [None, Some((250, 45_000))] {
        let mut control = RateControl::default();
        control.observe(0, Some((0, 8_000)));
        control.observe(40, rtt);
        assert!(control.rate.bitrate < START_RATE);
    }
}

#[test]
fn isolated_loss_waiver_requires_four_distinct_measured_clean_reports() {
    for arm in 0..4 {
        let mut control = RateControl::default();
        for i in 0..4 {
            let sample = match arm {
                0 => continue, // first report on a cold path
                1 => None,
                2 => Some((0, 80_000)), // repeated reading
                _ => Some((i * 250, 80_000)),
            };
            control.observe(0, sample);
        }
        control.observe(40, Some((1000, 80_000)));
        assert_eq!(control.rate.bitrate == START_RATE, arm == 3);
    }
}

#[test]
fn missing_delay_holds_rate_and_breaks_the_clean_recovery_streak() {
    let mut control = RateControl::default();
    let count = 8u64;
    for _ in 0..count {
        control.observe(0, None);
    }
    assert_eq!(control.rate.bitrate, START_RATE);

    control.observe(180, None);
    let reduced = control.rate.bitrate;
    assert_eq!(reduced, 38_000);
    for tick in 1..count {
        control.observe(0, Some((250 * tick, 8_000)));
    }
    control.observe(0, None);
    for tick in count + 1..2 * count {
        control.observe(0, Some((250 * tick, 8_000)));
    }
    assert_eq!(control.rate.bitrate, reduced);
    control.observe(0, Some((500 * count, 8_000)));
    assert_eq!(control.rate.bitrate, reduced + 4_000);
}

#[test]
fn a_missing_probe_cannot_clear_or_advance_a_measured_delay_step() {
    let mut control = RateControl::default();
    control.observe(0, Some((0, 8_000)));
    control.observe(0, Some((250, 30_000)));
    let reduced = control.rate.bitrate;
    assert_eq!(reduced, 51_000);
    control.observe(0, None);

    // A genuine return inside the freshness window continues the measured plateau.
    for time in [750, 1_000, 1_250, 1_500, 1_750] {
        control.observe(0, Some((time, 30_000)));
        assert_eq!(control.rate.bitrate, reduced);
    }
    // The sixth real elevated reading supplied the first clean recovery report.
    for tick in 1..8u64 {
        control.observe(0, Some((1_750 + 250 * tick, 30_000)));
    }
    assert_eq!(control.rate.bitrate, reduced + 4_000);
}
