use super::*;

#[test]
fn healthy_retained_surplus_earns_multiple_bounded_probes() {
    let ring = SampleRing::new(BUFFER_SAMPLES);
    let playout = Playout::new();
    let target = 20 * FRAMES_PER_MS;
    let callback = 192;
    let initial = target + 1000;
    feed(&ring, initial);
    let epoch = playout.recovery_epoch();
    playout.set_buffered_source(epoch, true);
    playout
        .buffered_extra_spent
        .store(2 * BUFFERED_EXTRA_BUDGET, Ordering::Relaxed);
    let mut out = [0; 192 * CHANNELS];
    let mut prior = 2 * BUFFERED_EXTRA_BUDGET;
    for tick in 0..50_000 {
        let before = ring.read_cursor() / CHANNELS;
        let rendered = playout.render(&ring, &mut out, target);
        assert_eq!((rendered.samples, rendered.dropped_frames), (out.len(), 0));
        let spent = playout.buffered_extra_spent.load(Ordering::Relaxed);
        assert!(spent >= prior);
        assert!(spent <= 2 * BUFFERED_EXTRA_BUDGET + 4 * FRAMES_PER_MS as u32 * RESAMPLE_UNIT);
        if tick < 11_250 {
            assert_eq!(spent, 2 * BUFFERED_EXTRA_BUDGET);
        }
        if tick > 49_000 {
            assert_eq!(
                spent,
                2 * BUFFERED_EXTRA_BUDGET + 4 * FRAMES_PER_MS as u32 * RESAMPLE_UNIT
            );
            assert_eq!(playout.phase.load(Ordering::Relaxed), 0);
            for (offset, frame) in out.chunks_exact(CHANNELS).enumerate() {
                assert_eq!(frame, stereo(before + offset));
            }
        }
        prior = spent;
        feed(&ring, callback);
    }
    assert_eq!(ring.len() / CHANNELS, initial - 4 * FRAMES_PER_MS);
    assert!(playout.buffered_probe_limit.load(Ordering::Relaxed) < usize::MAX);
}

#[test]
fn a_short_callback_risk_keeps_probes_paused_before_requalification() {
    for adverse in [false, true] {
        let ring = SampleRing::new(BUFFER_SAMPLES);
        let playout = Playout::new();
        let target = 20 * FRAMES_PER_MS;
        feed(&ring, target + 1000);
        let epoch = playout.recovery_epoch();
        playout.set_buffered_source(epoch, true);
        playout
            .buffered_extra_spent
            .store(2 * BUFFERED_EXTRA_BUDGET, Ordering::Relaxed);
        let mut out = [0; 192 * CHANNELS];
        for tick in 0..27_000 {
            if tick == 11_600 {
                if adverse {
                    playout.interrupt_buffered_qualification();
                } else {
                    ring.discard((ring.len() / CHANNELS - (target + 192 + DEADBAND)) * CHANNELS);
                }
            }
            let prior = playout.buffered_extra_spent.load(Ordering::Relaxed);
            let rendered = playout.render(&ring, &mut out, target);
            assert_eq!((rendered.samples, rendered.dropped_frames), (out.len(), 0));
            let spent = playout.buffered_extra_spent.load(Ordering::Relaxed);
            if tick >= 11_600 {
                assert!(spent <= prior.div_ceil(RESAMPLE_UNIT) * RESAMPLE_UNIT);
            }
            feed(&ring, 192);
            if tick == 11_600 && !adverse {
                feed(&ring, target + 1000 - ring.len() / CHANNELS);
            }
        }
        assert!(playout.buffered_probe_stopped.load(Ordering::Relaxed));
        assert!(
            playout.buffered_staging_advance(epoch)
                < 2 * BUFFERED_EXTRA_BUDGET as usize / RESAMPLE_UNIT as usize + FRAMES_PER_MS
        );
        playout.request_reset();
        playout.apply_reset();
        assert!(!playout.buffered_probe_stopped.load(Ordering::Relaxed));
        assert!(!playout.buffered_probe_ready.load(Ordering::Relaxed));
    }
}

fn stereo(i: usize) -> [i16; CHANNELS] {
    const HIGH: [i16; 16] = [
        0, 7391, -5657, -3061, 8000, -3061, -5657, 7391, 0, -7391, 5657, 3061, -8000, 3061, 5657,
        -7391,
    ];
    [HIGH[i % HIGH.len()], (i % 773) as i16 * 2 - 772]
}

fn feed(ring: &SampleRing, frames: usize) {
    let start = ring.write_cursor() / CHANNELS;
    let pcm: Vec<_> = (start..start + frames).flat_map(stereo).collect();
    assert_eq!(ring.push(&pcm), pcm.len());
}

#[test]
fn retained_source_gradually_returns_two_ms_then_renders_exact_stereo() {
    let ring = SampleRing::new(BUFFER_SAMPLES);
    let playout = Playout::new();
    let target = 30 * FRAMES_PER_MS;
    let initial = target + 750;
    feed(&ring, initial);
    playout.set_buffered_source(playout.recovery_epoch(), true);
    let mut count = 0;
    for tick in 0..4_000 {
        let requested = [24, 192, 120, 240][tick % 4];
        let start = ring.read_cursor() / CHANNELS;
        let mut storage = [0; 240 * CHANNELS];
        let out = &mut storage[..requested * CHANNELS];
        let r = playout.render(&ring, out, target);
        assert_eq!((r.samples, r.dropped_frames), (out.len(), 0));
        feed(&ring, requested);
        count += requested;
        let advanced = ring.read_cursor() / CHANNELS - count;
        assert!(advanced <= BUFFERED_EXTRA_BUDGET as usize / RESAMPLE_UNIT as usize);
        if count < 2 * SAMPLE_RATE as usize {
            assert_eq!(advanced, 0);
        }
        if count > 9 * SAMPLE_RATE as usize {
            assert_eq!(advanced, 2 * FRAMES_PER_MS);
            assert_eq!(playout.phase.load(Ordering::Relaxed), 0);
            for (i, frame) in out.chunks_exact(CHANNELS).enumerate() {
                assert_eq!(frame, stereo(start + i));
            }
        }
    }
    assert_eq!(ring.len() / CHANNELS, initial - 2 * FRAMES_PER_MS);
    playout.request_reset();
    playout.apply_reset();
    assert_eq!(playout.buffered_extra_spent.load(Ordering::Relaxed), 0);
    assert_eq!(playout.buffered_surplus_frames.load(Ordering::Relaxed), 0);
}

#[test]
fn thin_or_recovering_output_can_finish_only_its_partial_frame() {
    for debt in [false, true] {
        let ring = SampleRing::new(BUFFER_SAMPLES);
        let playout = Playout::new();
        let target = 20 * FRAMES_PER_MS;
        let callback = 144;
        feed(&ring, target + 750);
        playout.set_buffered_source(playout.recovery_epoch(), true);
        let mut out = [0; 144 * CHANNELS];
        for _ in 0..1_520 {
            assert_eq!(playout.render(&ring, &mut out, target).samples, out.len());
            feed(&ring, callback);
        }
        let spent = playout.buffered_extra_spent.load(Ordering::Relaxed);
        assert!((RESAMPLE_UNIT..BUFFERED_EXTRA_BUDGET).contains(&spent));
        assert_ne!(spent % RESAMPLE_UNIT, 0);
        if debt {
            assert!(playout.add_recovery_frames_for(playout.recovery_epoch(), 1));
        } else {
            while ring.len() / CHANNELS > target + callback + DEADBAND {
                assert_eq!(playout.render(&ring, &mut out, target).samples, out.len());
            }
        }
        let before = playout.buffered_extra_spent.load(Ordering::Relaxed);
        let ceiling = before.div_ceil(RESAMPLE_UNIT) * RESAMPLE_UNIT;
        for _ in 0..300 {
            assert_eq!(playout.render(&ring, &mut out, target).samples, out.len());
            feed(&ring, callback);
            assert!(playout.buffered_extra_spent.load(Ordering::Relaxed) <= ceiling);
        }
        assert_eq!(
            playout.buffered_extra_spent.load(Ordering::Relaxed),
            ceiling
        );
        assert_eq!(playout.phase.load(Ordering::Relaxed), 0);
    }
}

#[test]
fn renewed_source_requires_forty_five_clean_seconds_after_repair_or_transient_debt() {
    let callback = 192;
    let target = 20 * FRAMES_PER_MS;
    for transient_debt in [false, true] {
        let queue = SampleRing::new(BUFFER_SAMPLES);
        let playout = Playout::new();
        let epoch = playout.recovery_epoch();
        feed(&queue, target + 900);
        playout.set_buffered_source(epoch, true);
        let mut out = [0; 192 * CHANNELS];
        for tick in 0..24_000 {
            if tick == 10_000 {
                assert_eq!(playout.buffered_staging_advance(epoch), 96);
                if transient_debt {
                    assert!(playout.add_recovery_frames_for(epoch, 48));
                    // Recovery prevents further advances. Keep the earlier staging debit.
                    assert_eq!(playout.buffered_staging_advance(epoch), 96);
                    assert_eq!(
                        playout.reuse_recovery_for_hold(
                            queue.len() / CHANNELS,
                            epoch,
                            480,
                            48,
                            target
                        ),
                        48
                    );
                } else {
                    playout.interrupt_buffered_qualification();
                }
            }
            let r = playout.render(&queue, &mut out, target);
            assert_eq!((r.samples, r.dropped_frames), (out.len(), 0));
            if (10_000..21_250).contains(&tick) {
                assert_eq!(playout.buffered_staging_advance(epoch), 96);
            }
            assert!(queue.len() / CHANNELS >= target + DEADBAND);
            feed(&queue, callback);
        }
        assert_eq!(playout.buffered_staging_advance(epoch), 192);
    }
}

#[cfg(feature = "audio-latency")]
#[test]
fn mapped_center_and_uncertainty_follow_the_fractional_endpoint() {
    let unit = RESAMPLE_UNIT;
    for rate in [unit - 13, unit, unit + 11] {
        let budget = 69;
        let spent = unit - budget;
        let read = crate::ring::ResampledRead {
            samples: 64 * CHANNELS,
            start: 128,
            available_frames: 80,
            demand_boundary: None,
        };
        let mut m = FrameMapping::from_read(&read, spent, rate, 1..61).unwrap();
        m.extra_start = spent;
        m.extra_step = 16;
        m.extra_budget = budget;
        for input in 2..60 {
            let (output, uncertainty) = m.output_for(read.start + input * CHANNELS).unwrap();
            let position = |n: usize| {
                u64::from(spent)
                    + n as u64 * u64::from(rate)
                    + (n as u64 * 16).min(u64::from(budget))
            };
            let distance = |n| position(n).abs_diff(input as u64 * u64::from(unit));
            assert_eq!(distance(output), (1..61).map(distance).min().unwrap());
            let fraction =
                (u64::from(spent) + (output as u64 * 16).min(u64::from(budget))) % u64::from(unit);
            let support = if fraction != 0 {
                crate::ring::BUFFERED_SUPPORT_FRAMES as u64
            } else {
                u64::from(distance(output) != 0)
            };
            assert_eq!(
                uncertainty,
                (support * 1_000_000_000).div_ceil(u64::from(SAMPLE_RATE))
            );
        }
    }
}

#[cfg(feature = "audio-latency")]
#[test]
fn returning_manual_advance_maps_the_actual_slowed_source_until_the_last_fraction() {
    let unit = i64::from(RESAMPLE_UNIT);
    let rate = RESAMPLE_UNIT - 7;
    let budget = 1_030;
    let read = crate::ring::ResampledRead {
        samples: 80 * CHANNELS,
        start: 320,
        available_frames: 82,
        demand_boundary: None,
    };
    // A partial final step can move the exact midpoint across the segment boundary.
    let mut edge = FrameMapping::from_read(&read, 16_548, RESAMPLE_UNIT, 0..80).unwrap();
    edge.extra_start = 164;
    edge.extra_step = -(PRIORITY_STEP as i32);
    edge.extra_budget = 164;
    assert_eq!(edge.output_for(read.start + 2 * CHANNELS).unwrap().0, 1);

    let mut mapping = FrameMapping::from_read(&read, budget, rate, 0..80).unwrap();
    mapping.extra_start = budget;
    mapping.extra_step = -(PRIORITY_STEP as i32);
    mapping.extra_budget = budget;

    let mut positions = Vec::new();
    let mut phase = i64::from(budget);
    let mut left = budget;
    for _ in 0..80 {
        positions.push((phase, left));
        let returned = left.min(PRIORITY_STEP);
        phase += i64::from(rate - returned);
        left -= returned;
    }
    for input in 1..78 {
        let cursor = read.start + input * CHANNELS;
        let (slot, uncertainty_ns) = mapping.output_for(cursor).unwrap();
        let distance = |phase: i64| phase.abs_diff(input as i64 * unit);
        assert_eq!(distance(positions[slot].0), positions.iter().map(|p| distance(p.0)).min().unwrap());
        let support = if positions[slot].1 != 0 {
            crate::ring::BUFFERED_SUPPORT_FRAMES as u64
        } else {
            u64::from(distance(positions[slot].0) != 0)
        };
        assert_eq!(uncertainty_ns, (support * 1_000_000_000).div_ceil(u64::from(SAMPLE_RATE)));
    }
}

#[test]
fn small_callbacks_keep_the_previous_large_callback_reserve_until_route_reset() {
    let q = SampleRing::new(BUFFER_SAMPLES);
    let device = Playout::new();
    let target = priority_target_frames(0);
    let mut large = [0; 480 * CHANNELS];
    let mut small = [0; 24 * CHANNELS];
    feed(&q, 1_100);
    device.set_buffered_source(device.recovery_epoch(), true);
    let first = device.render(&q, &mut large, target);
    assert_eq!(first.samples, large.len());
    feed(&q, 480);
    for _ in 0..80 {
        let r = device.render(&q, &mut small, target);
        assert_eq!((r.samples, r.dropped_frames), (small.len(), 0));
        feed(&q, 24);
    }
    assert_eq!(device.priority_advance.load(Ordering::Relaxed), 0);
    device.request_reset();
    device.apply_reset();
    device.set_buffered_source(device.recovery_epoch(), true);
    // The first callback consumes the route interruption. The next clean
    // callback can act on the smaller demand of this new route.
    for _ in 0..2 {
        let fresh = device.render(&q, &mut small, target);
        assert_eq!(fresh.samples, small.len());
        feed(&q, 24);
    }
    assert!(device.priority_advance.load(Ordering::Relaxed) > 0);
}

#[test]
fn user_can_restore_priority_headroom_while_an_independent_repair_allowance_is_pending() {
    let q = SampleRing::new(BUFFER_SAMPLES);
    let device = Playout::new();
    let epoch = device.recovery_epoch();
    let callback = 192;
    let mut out = [0; 192 * CHANNELS];
    feed(&q, 1_900);
    device.set_buffered_source(epoch, true);
    for _ in 0..550 {
        let read = device.render(&q, &mut out, priority_target_frames(0));
        assert_eq!((read.samples, read.dropped_frames), (out.len(), 0));
        feed(&q, callback);
    }
    let initial = device.priority_advance.load(Ordering::Relaxed);
    assert!(initial >= 400 * RESAMPLE_UNIT);
    let repair = crate::ring::RECOVERY_MIN_SKIP - 1;
    assert!(device.add_recovery_frames_for(epoch, repair));
    for _ in 0..550 {
        let read = device.render(&q, &mut out, priority_target_frames(100));
        assert_eq!((read.samples, read.dropped_frames), (out.len(), 0));
        assert_eq!(device.recovery_frames(), repair);
        feed(&q, callback);
    }
    assert_eq!(device.priority_advance.load(Ordering::Relaxed), 0);
    assert_eq!(device.recovery_spliced_frames(), 0);
}

#[test]
fn thin_callbacks_keep_fractional_audio_clear_until_the_ring_empties() {
    const CALLBACK: usize = 120;
    let ring = SampleRing::new(BUFFER_SAMPLES);
    let playout = Playout::new();
    let target = 20 * FRAMES_PER_MS;
    let mut buffer = [0; CALLBACK * CHANNELS];
    // Start at the middle of a source frame, as after a partially completed
    // catch-up. Supply exactly one extra physical frame for every callback.
    feed(&ring, CALLBACK + 1);
    playout.set_buffered_source(playout.recovery_epoch(), true);
    playout.primed.store(true, Ordering::Relaxed);
    playout.started.store(true, Ordering::Relaxed);
    let spent = RESAMPLE_UNIT / 2;
    playout.phase.store(spent, Ordering::Relaxed);
    playout.buffered_extra_spent.store(spent, Ordering::Relaxed);
    let mut energy = 0_i64;
    for _ in 0..400 {
        assert_eq!(
            playout.render(&ring, &mut buffer, target).samples,
            buffer.len()
        );
        for frame in buffer.chunks_exact(CHANNELS) {
            energy += i64::from(frame[0]).pow(2);
        }
        feed(&ring, CALLBACK);
    }
    assert_eq!(playout.buffered_extra_spent.load(Ordering::Relaxed), spent);
    // The 15 kHz channel must retain over 95% of its original RMS amplitude.
    assert!(energy > (400 * CALLBACK) as i64 * 32_000_000 * 95 * 95 / 10_000);
    let mut last = [0; (CALLBACK + 1) * CHANNELS];
    assert_eq!(playout.render(&ring, &mut last, target).samples, last.len());
    assert_eq!(ring.len(), 0);
    assert_eq!(playout.phase.load(Ordering::Relaxed), 0);
    assert_eq!(
        playout.buffered_extra_spent.load(Ordering::Relaxed) % RESAMPLE_UNIT,
        0
    );
}

#[test]
fn measured_floor_caps_probes_and_reset_cancels_pending_allowance() {
    let ring = SampleRing::new(BUFFER_SAMPLES);
    let playout = Playout::new();
    let target = 20 * FRAMES_PER_MS;
    let floor =
        target + maximum_source_frames(192) + DEADBAND + crate::ring::BUFFERED_SUPPORT_FRAMES;
    feed(&ring, floor + 24);
    let epoch = playout.recovery_epoch();
    playout.set_buffered_source(epoch, true);
    playout
        .buffered_extra_spent
        .store(2 * BUFFERED_EXTRA_BUDGET, Ordering::Relaxed);
    let mut out = [0; 192 * CHANNELS];
    for _ in 0..30_000 {
        let r = playout.render(&ring, &mut out, target);
        assert_eq!((r.samples, r.dropped_frames), (out.len(), 0));
        assert!(
            playout.buffered_extra_spent.load(Ordering::Relaxed)
                <= 2 * BUFFERED_EXTRA_BUDGET + 24 * RESAMPLE_UNIT
        );
        feed(&ring, 192);
    }
    assert_eq!(
        playout.buffered_extra_spent.load(Ordering::Relaxed),
        2 * BUFFERED_EXTRA_BUDGET + 24 * RESAMPLE_UNIT
    );
    assert_eq!(ring.len() / CHANNELS, floor);
    playout
        .buffered_probe_goal
        .store(usize::MAX, Ordering::Relaxed);
    playout.request_reset();
    playout.apply_reset();
    assert_eq!(playout.buffered_probe_goal.load(Ordering::Relaxed), 0);
    assert_eq!(playout.buffered_surplus_frames.load(Ordering::Relaxed), 0);
    assert_eq!(playout.buffered_staging_advance(epoch), 0);
    assert_ne!(playout.recovery_epoch(), epoch);
}

#[test]
fn large_observed_surplus_keeps_a_complete_block_of_staging_room() {
    let playout = Playout::new();
    let target = 20 * FRAMES_PER_MS;
    let spent = 2 * BUFFERED_EXTRA_BUDGET;
    playout.buffered_probe(true, BUFFER_SAMPLES / CHANNELS, 192, target, spent);
    playout
        .buffered_surplus_frames
        .store(SAMPLE_RATE as usize * 45 - 192, Ordering::Relaxed);
    playout.buffered_probe(true, BUFFER_SAMPLES / CHANNELS, 192, target, spent);
    let maximum_advance =
        playout.buffered_probe_limit.load(Ordering::Relaxed) / RESAMPLE_UNIT as usize;
    assert_eq!(
        maximum_advance,
        BACKLOG_HEADROOM - crate::codec::SLEW_FRAMES
    );
    // Decoder OUTPUT_CEILING is the maximum block target plus BACKLOG_HEADROOM.
    assert_eq!(
        target + BACKLOG_HEADROOM - maximum_advance,
        target + crate::codec::SLEW_FRAMES
    );
}

#[test]
fn debt_free_risk_requalifies_only_after_a_whole_long_clean_window() {
    let ring = SampleRing::new(BUFFER_SAMPLES);
    let playout = Playout::new();
    let target = 20 * FRAMES_PER_MS;
    feed(&ring, target + 1000);
    let epoch = playout.recovery_epoch();
    playout.set_buffered_source(epoch, true);
    playout
        .buffered_extra_spent
        .store(2 * BUFFERED_EXTRA_BUDGET, Ordering::Relaxed);
    let mut out = [0; 192 * CHANNELS];
    let mut ceiling = 0;
    let mut limit = 0;
    for tick in 0..50_000 {
        if tick == 11_600 {
            ceiling = playout
                .buffered_extra_spent
                .load(Ordering::Relaxed)
                .div_ceil(RESAMPLE_UNIT)
                * RESAMPLE_UNIT;
            limit = playout.buffered_probe_limit.load(Ordering::Relaxed);
            playout.interrupt_buffered_qualification();
        }
        let r = playout.render(&ring, &mut out, target);
        assert_eq!((r.samples, r.dropped_frames), (out.len(), 0));
        let spent = playout.buffered_extra_spent.load(Ordering::Relaxed);
        if (11_600..41_600).contains(&tick) {
            assert!(spent <= ceiling);
        }
        if tick > 45_000 {
            assert_eq!(spent, ceiling + (FRAMES_PER_MS / 2) as u32 * RESAMPLE_UNIT);
        }
        if tick >= 11_600 {
            assert!(playout.buffered_probe_limit.load(Ordering::Relaxed) <= limit);
        }
        assert_eq!(playout.recovery_frames(), 0);
        feed(&ring, 192);
    }
    assert!(!playout.buffered_probe_stopped.load(Ordering::Relaxed));
    assert_eq!(playout.buffered_probe_risks.load(Ordering::Relaxed), 1);
}

#[test]
fn risk_before_requalification_restarts_and_backs_off_without_raising_lifetime_cap() {
    let playout = Playout::new();
    let target = 20 * FRAMES_PER_MS;
    let spent = 2 * BUFFERED_EXTRA_BUDGET;
    let capacity = target + 1000;
    playout.buffered_probe(true, capacity, 192, target, spent);
    playout
        .buffered_probe_limit
        .store(300 * RESAMPLE_UNIT as usize, Ordering::Relaxed);
    playout.buffered_probe(false, capacity, 192, target, spent);
    for risk in 1usize..=4 {
        let seconds = 120 * (1usize << (risk - 1).min(2));
        playout
            .buffered_surplus_frames
            .store(SAMPLE_RATE as usize * seconds - 192, Ordering::Relaxed);
        assert!(playout
            .buffered_probe(false, capacity, 192, target, spent)
            .is_none());
        assert_eq!(playout.buffered_surplus_frames.load(Ordering::Relaxed), 0);
        assert!(playout.buffered_probe_stopped.load(Ordering::Relaxed));
        assert_eq!(
            playout.buffered_probe_limit.load(Ordering::Relaxed),
            300 * RESAMPLE_UNIT as usize
        );
    }
    assert_eq!(playout.buffered_probe_risks.load(Ordering::Relaxed), 3);
}
