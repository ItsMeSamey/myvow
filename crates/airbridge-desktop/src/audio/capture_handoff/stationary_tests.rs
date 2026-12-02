use super::fixture_provenance as proof;
use super::{align::Boundary, exact, frame_ns, CaptureTiming, History, CHANNELS};

const RATE: usize = 48_000;
const PERIOD: usize = 1_200; // Eleven complete 440 Hz cycles.
const RAW_END: usize = 4_800;
const TAP_END: usize = 7_400;
const T0: u64 = 10_000_000_000;
const RAW_ORIGIN: usize = 1_500;
const TAP_ORIGIN: usize = 900;
const ERROR: u64 = 6_250_000; // 300 frames in each recording.
const MARK: [i16; 2] = [26_401, -29_991];

fn tone(i: usize) -> [i16; 2] {
    let phase = std::f64::consts::TAU * 440.0 * (i % PERIOD) as f64 / RATE as f64;
    [
        (phase.sin() * 12_000.0).round() as i16,
        ((phase + 0.73).sin() * 7_000.0).round() as i16,
    ]
}

fn recorded(
    count: usize,
    origin: usize,
    uncertainty: Option<u64>,
    sample: impl Fn(usize) -> [i16; CHANNELS],
) -> History {
    let mut result = History::default();
    let mut first = 0;
    while first < count {
        // These regular native packets end with one short final peek. Its
        // first sample directly times the frontier, independently of the
        // uncertainty added while projecting a position within a packet.
        let stop = if first + 1 == count {
            count
        } else {
            (first + 120).min(count - 1)
        };
        let pcm: Vec<i16> = (first..stop).flat_map(&sample).collect();
        let stamp = uncertainty.map(|uncertainty_ns| CaptureTiming {
            time_ns: T0 + frame_ns(origin + first),
            uncertainty_ns,
        });
        result.push(&pcm, stamp, &proof(&pcm));
        // Replay each native admission at the end of its captured packet with
        // 8 ms of delivery delay, allowing wider intervals in the negative case.
        let delay = 8_000_000.max(uncertainty.unwrap_or(0) + 1_000_000);
        result.blocks.back_mut().unwrap().observed_ns = T0 + frame_ns(origin + stop) + delay;
        first = stop;
    }
    result
}

fn at_end() -> u64 {
    T0 + frame_ns(TAP_ORIGIN + TAP_END) + 9_000_000
}

fn sparse(n: usize, origin: usize, e: u64, sample: impl Fn(usize) -> [i16; 2]) -> History {
    let mut h = recorded(n, origin, Some(e), sample);
    for b in &mut h.blocks {
        if b.start % 480 != 0 && b.end != h.received {
            b.stamp = None;
        }
    }
    h
}
fn cut(raw: &History, tap: &History, now: u64) -> Option<usize> {
    match exact::boundary(raw, tap, now) {
        Some(Boundary::Covered(n)) => Some(n),
        _ => None,
    }
}

#[test]
fn a_unique_phase_keeps_the_immediate_stereo_transient_on_stationary_programs() {
    let n = 6000;
    let t = n + 240;
    let origin = 1500;
    let e = 5_000_000;
    let at = T0 + frame_ns(origin + t + 24) + 9_000_000;
    for (shift, complex) in [(0, false), (24, false), (24, true)] {
        let signal = |i| {
            let mut p = tone(i);
            if complex {
                let k = i % PERIOD;
                p[0] = ((k as i32 * 1769) % 22001 - 11000) as i16;
                p[1] = ((k as i32 * 701) % 14009 - 7000) as i16;
            } else if i % 4800 == 700 {
                p[1] += 1;
            }
            p
        };
        let mut h = super::CaptureHandoff {
            sent: sparse(n, origin, e, signal),
            isolated: sparse(t, origin + shift, e, |i| {
                if i + shift == n {
                    MARK
                } else {
                    signal(i + shift)
                }
            }),
            ..Default::default()
        };
        assert_eq!(cut(&h.sent, &h.isolated, at), Some(n - shift));
        let mut output = Vec::new();
        assert!(h.take_suffix(at, |pcm, _, _| {
            output.extend_from_slice(pcm);
            pcm.len()
        }));
        assert_eq!(&output[..2], &MARK);
        assert_eq!(output.chunks_exact(2).filter(|p| *p == MARK).count(), 1);
    }
}

#[test]
fn early_identity_or_one_conversion_tie_cannot_choose_between_whole_cycles() {
    for delta in [0, 1, 2, 2000] {
        let wave = |i| {
            let mut p = tone(i);
            if i == RAW_END - 1900 {
                p[1] += delta;
            }
            p
        };
        let raw = sparse(RAW_END, RAW_ORIGIN, ERROR, wave);
        let tap = sparse(TAP_END, TAP_ORIGIN, ERROR, wave);
        assert!(cut(&raw, &tap, at_end()).is_none());
    }
}

#[test]
fn missing_native_evidence_or_a_changed_stereo_lane_vetoes_the_cut() {
    let n = 6000;
    let t = n + 240;
    let origin = 1500;
    let e = 5_000_000;
    let raw = sparse(n, origin, e, tone);
    let at = T0 + frame_ns(origin + t) + 9_000_000;
    for mode in 0..6 {
        let mut tap = sparse(t, origin, e, |i| {
            let mut p = tone(i);
            if mode == 5 && i + 2 == n {
                p[1] += 1;
            }
            p
        });
        for (i, b) in tap.blocks.iter_mut().enumerate() {
            match mode {
                0 => b.stamp = None,
                1 if i > 0 => b.stamp = None,
                2 => b.observed_ns = at,
                3 if b.start > 960 && b.start < 2400 => b.stamp = None,
                4 => {
                    if let Some(s) = b.stamp.as_mut() {
                        s.time_ns -= 1_000_000_000
                    }
                }
                _ => {}
            }
        }
        assert!(cut(&raw, &tap, at).is_none(), "mode {mode}");
    }
    let mut h = super::CaptureHandoff {
        sent: raw,
        isolated: sparse(t, origin, e, tone),
        ..Default::default()
    };
    h.reset_isolated();
    h.record_isolated(&MARK, None, &proof(&MARK));
    assert!(!h.take_suffix(at, |_, _, _| panic!("retired source generation")));
}

#[test]
fn an_older_disturbance_cannot_eliminate_a_shifted_rivals_recent_window() {
    let n = 7680;
    let signal = |i: usize| {
        let phase = std::f64::consts::TAU * (i % 400) as f64 / 400.0;
        [
            (12000.0 * phase.sin()).round() as i16,
            (7000.0 * phase.cos()).round() as i16,
        ]
    };
    let direct = |i| {
        let mut p = signal(i);
        p[1] += match i {
            3300 => 9,
            3500 => 1,
            _ => 0,
        };
        p
    };
    let at = T0 + frame_ns(1150 + n) + 9_000_000;
    for (radius, expected) in [(175, None), (100, Some(n))] {
        let raw = recorded(n, 1000, Some(frame_ns(radius)), signal);
        let tap = recorded(n, 1150, Some(frame_ns(radius)), direct);
        // At lag -400 the older common window includes the nine-LSB event.
        // The rival's newest 80 ms covers direct[3440..7280]; its terminal
        // 2.5 ms is identical and only a one-LSB tie differs earlier.
        let differences = |range: std::ops::Range<usize>| {
            range
                .map(|i| raw.sample(i + 400)[1].abs_diff(tap.sample(i)[1]))
                .max()
        };
        assert_eq!(differences(3240..7080), Some(9));
        assert_eq!(differences(3440..7280), Some(1));
        assert_eq!(differences(7160..7280), Some(0));
        // The narrower clock corridor excludes lag -400 and still contains zero.
        assert_eq!(cut(&raw, &tap, at), expected);
    }
}

#[test]
fn revised_native_centers_still_bound_one_observed_stereo_phase() {
    let n = 7680;
    let origin = 1500;
    let now = T0 + frame_ns(origin + n + 240) + 9_000_000;
    let mut raw = sparse(n, origin, 5_500_000, tone);
    let tap = sparse(n + 240, origin, 5_500_000, |i| {
        if i == n {
            MARK
        } else {
            tone(i)
        }
    });
    // Millisecond midpoint revisions from a PA capture. The uncertainty
    // intervals still admit the original fixed-rate timeline at every read.
    let revisions = [
        (0, 92),
        (480, 99),
        (1440, 119),
        (2400, 102),
        (3360, 100),
        (4320, -346),
        (5280, 156),
        (5760, 2087),
        (6720, 0),
    ];
    for b in &mut raw.blocks {
        if let Some(s) = b.stamp.as_mut() {
            let (_, us) = revisions
                .iter()
                .rev()
                .find(|(at, _)| *at <= b.start)
                .unwrap();
            s.time_ns = s.time_ns.checked_add_signed(us * 1000).unwrap();
        }
    }
    let cut_at = cut(&raw, &tap, now).expect("one measured stereo phase");
    assert_eq!(tap.sample(cut_at), MARK);

    // The tip alone permits this phase. An earlier, precise measurement
    // in each FIFO places that phase outside their joint source-time bounds.
    let mut shifted = tap;
    for h in [&mut raw, &mut shifted] {
        let b = h.blocks.iter_mut().find(|b| b.start == 2400).unwrap();
        let s = b.stamp.as_mut().unwrap();
        s.uncertainty_ns = frame_ns(1);
        if h.received > n as u64 {
            s.time_ns += frame_ns(80);
        }
    }
    assert!(cut(&raw, &shifted, now).is_none());
}

#[test]
fn accumulated_missing_frames_in_a_repeated_flat_ending_do_not_establish_a_cut() {
    let n = 7200usize;
    let origin = 1500;
    let signal = |i: usize| {
        if i == n + 100 {
            MARK
        } else if i % PERIOD >= 650 || i % PERIOD < 100 {
            [0, 0]
        } else {
            tone(i)
        }
    };
    let lost = |i: usize| i.saturating_sub(n - 400).div_ceil(10).min(40);
    let raw = sparse(n, origin, 5_500_000, signal);
    let mut tap = sparse(n + 240, origin, 5_500_000, |i| signal(i + lost(i)));
    for b in &mut tap.blocks {
        if let Some(s) = b.stamp.as_mut() {
            s.time_ns += frame_ns(lost(b.start as usize));
        }
        b.observed_ns += frame_ns(lost(b.end as usize));
    }
    let now = T0 + frame_ns(origin + n + 280) + 9_000_000;
    assert_eq!(tap.sample(n + 60), MARK);
    assert!((0..n).all(|i| raw.sample(i) == tap.sample(i)));
    assert!(cut(&raw, &tap, now).is_none());
}

#[test]
fn an_early_monitor_read_cannot_remove_a_clock_feasible_whole_cycle() {
    let n = 6000;
    let origin = 1500;
    let wave = |i: usize| tone((i % 400) * 3);
    let mut raw = recorded(n, origin, Some(frame_ns(300)), wave);
    let mut tap = recorded(n, origin, Some(frame_ns(300)), wave);
    for h in [&mut raw, &mut tap] {
        for b in &mut h.blocks {
            b.observed_ns = T0 + frame_ns(origin + b.end as usize);
        }
    }
    // Capping the final upper bound at its early read would exclude both
    // identical whole-cycle alternatives, +/-400, permitted by native timing.
    assert!(cut(&raw, &tap, T0 + frame_ns(origin + n)).is_none());
}

#[test]
fn a_revised_source_clock_needs_a_timed_terminal_observation() {
    let n = 6000;
    let origin = 1500;
    let now = T0 + frame_ns(origin + n + 240) + 9_000_000;
    let mut raw = sparse(n, origin, 5_500_000, tone);
    let tap = sparse(n + 240, origin, 5_500_000, tone);
    raw.blocks
        .iter_mut()
        .find(|b| b.start == 2400)
        .unwrap()
        .stamp
        .as_mut()
        .unwrap()
        .time_ns -= 2_087_000;
    assert_eq!(cut(&raw, &tap, now), Some(n));
    raw.blocks.back_mut().unwrap().stamp = None;
    assert!(cut(&raw, &tap, now).is_none());
}

#[test]
fn precise_older_marks_cannot_remove_a_late_equivalent_phase() {
    let n = 7200;
    let origin = 1500;
    let wave = |i: usize| {
        let phase = i % PERIOD;
        tone(if (680..800).contains(&phase) {
            phase + 400
        } else {
            phase
        })
    };
    let mut raw = recorded(n, origin, Some(frame_ns(50)), wave);
    let mut tap = recorded(n, origin, Some(frame_ns(50)), wave);
    for h in [&mut raw, &mut tap] {
        for b in &mut h.blocks {
            b.observed_ns = T0 + frame_ns(origin + b.end as usize);
            if b.end == n as u64 {
                b.stamp.as_mut().unwrap().uncertainty_ns = frame_ns(500);
            }
        }
    }
    raw.blocks[15].stamp.as_mut().unwrap().time_ns -= frame_ns(10);
    // The earlier precise observations agree on a constant registration, but
    // cannot rule out a later loss. A native terminal upper permits the rival
    // 400 frames earlier, whose last 120 stereo frames are identical.
    assert!((n - 120..n).all(|i| wave(i) == wave(i - 400)));
    assert!(cut(&raw, &tap, T0 + frame_ns(origin + n)).is_none());
}

#[test]
fn two_adjacent_repeated_units_can_hide_a_short_native_omission() {
    let n = 6000;
    let origin = 1500;
    for unit in [48, 2] {
        let wave = |i: usize| {
            if i == n + unit {
                return MARK;
            }
            let mut phase = (i % PERIOD) as i32;
            if phase < unit as i32 {
                phase += PERIOD as i32 - unit as i32;
            }
            [
                ((phase * 1769) % 22001 - 11000) as i16,
                ((phase * 701) % 14009 - 7000) as i16,
            ]
        };
        let mut raw = sparse(n, origin, 5_500_000, wave);
        if unit == 2 {
            raw.blocks
                .iter_mut()
                .find(|b| b.start == 2400)
                .unwrap()
                .stamp
                .as_mut()
                .unwrap()
                .time_ns -= frame_ns(96);
        }
        let mut tap = sparse(n + 240, origin, 5_500_000, |i| {
            wave(i + usize::from(i >= n - unit) * unit)
        });
        for b in &mut tap.blocks {
            if b.start >= (n - unit) as u64 {
                if let Some(s) = b.stamp.as_mut() {
                    s.time_ns += frame_ns(unit);
                }
                b.observed_ns += frame_ns(unit);
            }
        }
        let now = T0 + frame_ns(origin + n + 288) + 9_000_000;
        assert!((0..n).all(|i| raw.sample(i) == tap.sample(i)));
        assert!((1..n).all(|i| raw.sample(i - 1) != raw.sample(i)));
        assert_eq!(tap.sample(n - unit), wave(n));
        assert_eq!(tap.sample(n), MARK);
        assert!(cut(&raw, &tap, now).is_none());
    }
}
