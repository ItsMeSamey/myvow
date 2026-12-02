// Match an earlier part of the two recordings when the most recent direct
// sample is too close to the last published sample to disambiguate their clocks.
use super::{similarity, History, CHANNELS, PACKET_FRAMES, SAMPLE_RATE, WINDOW};

const NS_PER_SEC: i128 = 1_000_000_000;
const MAX_LAGS: i64 = 4096;
const MAX_NEAR_MATCHES: usize = 24;
const MAX_PENDING: usize = PACKET_FRAMES * 4;

pub(super) enum Boundary {
    Covered(usize),
    Pending(usize),
}

fn origin(history: &History, now_ns: u64) -> Option<(usize, i128, i128)> {
    let mut interval = (i128::MIN, i128::MAX);
    let mut first = None;
    let mut centers = (i128::MAX, i128::MIN);
    for (start, end, stamp) in history.spans() {
        let Some((lower, upper)) = history.capture_bounds(start, now_ns) else {
            // A new capture may not yet have clock observations. Those leading
            // samples can never participate in an alignment.
            if first.is_none() {
                continue;
            }
            return None;
        };
        // Check observation freshness at both ends. Use integer rational units
        // to avoid accumulating fractional nanoseconds across native fragments.
        let (_, last_upper) = history.capture_bounds(end - 1, now_ns)?;
        let offset = start as i128 * NS_PER_SEC;
        let scale = i128::from(SAMPLE_RATE);
        let observed = i128::from(stamp?.time_ns) * scale - offset;
        // Overlapping uncertainty intervals allow a hidden skipped cycle.
        // When native time advances by a different frame count, reacquire an
        // independent waveform witness entirely after that clock correction.
        centers = (centers.0.min(observed), centers.1.max(observed));
        if centers.1 - centers.0 > NS_PER_SEC + scale {
            first = Some(start);
            interval = (i128::MIN, i128::MAX);
            centers = (observed, observed);
        }
        first.get_or_insert(start);
        // Native timestamps are in whole ns and can be rounded down by 1 ns.
        interval.0 = interval.0.max((i128::from(lower) - 1) * scale - offset);
        interval.1 = interval
            .1
            .min((i128::from(upper) + 1) * scale - offset)
            .min((i128::from(last_upper) + 1) * scale - (end - 1) as i128 * NS_PER_SEC);
        if interval.0 > interval.1 {
            return None;
        }
    }
    Some((first?, interval.0, interval.1))
}

pub(super) fn interior(sent: &History, tap: &History, now_ns: u64) -> Option<Boundary> {
    let r = i64::try_from(sent.len()).ok()?;
    let t = i64::try_from(tap.len()).ok()?;
    if r < WINDOW as i64 || t < WINDOW as i64 {
        return None;
    }
    let (raw_first, raw_lo, raw_hi) = origin(sent, now_ns)?;
    let (tap_first, tap_lo, tap_hi) = origin(tap, now_ns)?;
    // With equal sample rates, tap[i+d] is the simultaneous sample for raw[i].
    let low: i64 = (-((tap_hi - raw_lo).div_euclid(NS_PER_SEC)))
        .try_into()
        .ok()?;
    let high: i64 = (raw_hi - tap_lo).div_euclid(NS_PER_SEC).try_into().ok()?;
    if high < low || high - low > MAX_LAGS {
        return None;
    }
    per_lag(sent, tap, raw_first, tap_first, low, high)
}

// Every candidate is tested only on audio recorded by both providers in the
// current timing epochs. Each hypothesized lag predicts its own sample pairs.
fn per_lag(
    sent: &History,
    tap: &History,
    raw_first: usize,
    tap_first: usize,
    low: i64,
    high: i64,
) -> Option<Boundary> {
    let r = sent.len() as i64;
    let t = tap.len() as i64;
    let mut candidates = [0i64; MAX_NEAR_MATCHES];
    let mut size = 0;
    let span = |lag: i64| {
        let first = (raw_first as i64).max(tap_first as i64 - lag);
        let end = r.min(t - lag);
        if end - first < (SAMPLE_RATE / 500) as i64 {
            None
        } else {
            let n = ((end - first) as usize).min(WINDOW);
            Some((first as usize, end as usize - n, end as usize, n))
        }
    };
    for lag in low..=high {
        let (_, start, _, n) = span(lag)?;
        let other = (start as i64 + lag) as usize;
        // Inspect all pairs for short comparisons. Sparse samples can
        // miss an isolated transient or understate a competitor.
        let stride = if n < PACKET_FRAMES {
            1
        } else {
            (n / 24).max(1)
        };
        match super::compare(sent, start, tap, other, n, stride) {
            Some(q) if q < 0.993 => continue,
            _ => {
                if size == candidates.len() {
                    return None;
                }
                candidates[size] = lag;
                size += 1;
            }
        }
    }
    let mut best = None;
    let mut scores = [0.0; MAX_NEAR_MATCHES];
    for (i, &lag) in candidates[..size].iter().enumerate() {
        let (_, start, _, n) = span(lag)?;
        let other = (start as i64 + lag) as usize;
        let mut score = None::<f64>;
        for chunk in 0..3 {
            let k = n * chunk / 3;
            let end = n * (chunk + 1) / 3;
            if let Some(q) = super::compare(sent, start + k, tap, other + k, end - k, 1) {
                score = Some(score.unwrap_or(1.0).min(q));
            }
        }
        // Quiet/flat pairs provide no information to eliminate the alternative.
        let q = score?;
        scores[i] = q;
        if q >= 0.9975 && best.is_none_or(|(prev, _)| q > prev) {
            best = Some((q, lag));
        }
    }
    let (q, lag) = best?;
    if candidates[..size]
        .iter()
        .zip(scores)
        .any(|(&d, s)| d != lag && s >= q - 0.0005)
    {
        return None;
    }
    let cut = usize::try_from(r + lag).ok()?;
    let (first, start, end, n) = span(lag)?;
    let other = (start as i64 + lag) as usize;
    if n < PACKET_FRAMES && !(0..n).all(|k| sent.sample(start + k) == tap.sample(other + k)) {
        return None;
    }
    if cut == 0
        || cut.saturating_sub(tap.len()) > MAX_PENDING
        || !verified_tail(sent, tap, first, end, lag)
    {
        return None;
    }
    if cut > tap.len() {
        Some(Boundary::Pending(cut - tap.len()))
    } else {
        Some(Boundary::Covered(cut))
    }
}

fn verified_tail(sent: &History, tap: &History, from: usize, end: usize, lag: i64) -> bool {
    if end <= from {
        return true;
    }
    // Overlapping windows cover even a short partial last native block.
    let size = WINDOW / 3;
    let mut last = from;
    while last < end {
        last = (last + size).min(end);
        let begin = last.saturating_sub(size).max(from);
        let other = (begin as i64 + lag) as usize;
        if similarity(sent, begin, tap, other, last - begin, 1) < 0.9975 {
            // A silent pair has no clock information of its own. Preserve the
            // known alignment only across actual quiet samples on both sides.
            if !(0..last - begin).all(|i| {
                (0..CHANNELS).all(|ch| {
                    sent.sample(begin + i)[ch].unsigned_abs() <= 1
                        && tap.sample(other + i)[ch].unsigned_abs() <= 1
                })
            }) {
                return false;
            }
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::super::fixture_provenance as proof;
    use super::super::{frame_ns, CaptureHandoff, CaptureTiming};
    use super::*;
    const BASE: u64 = 10_000_000_000;
    fn signal(n: usize) -> Vec<i16> {
        let mut seed = 17u32;
        (0..n * CHANNELS)
            .map(|_| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (seed >> 16) as i16
            })
            .collect()
    }
    fn mark(n: usize, uncertainty_ns: u64) -> Option<CaptureTiming> {
        Some(CaptureTiming {
            time_ns: BASE + frame_ns(n),
            uncertainty_ns,
        })
    }
    #[test]
    fn an_older_stereo_witness_selects_the_exact_cut_at_an_uncertain_frontier() {
        let src = signal(8400);
        for lag in [0, 123, 953] {
            let mut h = CaptureHandoff::default();
            for i in (0..8000).step_by(100) {
                h.record_sent(
                    &src[i * 2..(i + 100) * 2],
                    mark(i, 5_000_000),
                    &proof(&src[i * 2..(i + 100) * 2]),
                );
            }
            for i in (lag..8120).step_by(120) {
                h.record_isolated(
                    &src[i * 2..(i + 120).min(8120) * 2],
                    mark(i, 6_000_000),
                    &proof(&src[i * 2..(i + 120).min(8120) * 2]),
                );
            }
            let mut out = Vec::new();
            assert!(h.take_suffix(BASE + frame_ns(8200), |p, _, _| {
                out.extend_from_slice(p);
                p.len()
            }));
            assert_eq!(out, src[16000..16240]);
        }
    }
    #[test]
    fn hold_only_verified_missing_frames_and_recheck_the_frontier_after_arrival() {
        let src = signal(6800);
        for missing in [1, 119, 120, 121, 241] {
            let mut h = CaptureHandoff::default();
            h.record_sent(&src[..12800], mark(0, 5_000_000), &proof(&src[..12800]));
            h.record_isolated(
                &src[240..(6400 - missing) * 2],
                mark(120, 5_000_000),
                &proof(&src[240..(6400 - missing) * 2]),
            );
            assert!(!h.take_suffix(BASE + frame_ns(6400), |_, _, _| panic!("premature output")));
            assert_eq!(h.pending_direct_frames(), Some(missing));
            h.record_isolated(
                &src[(6400 - missing) * 2..13040],
                mark(6400 - missing, 5_000_000),
                &proof(&src[(6400 - missing) * 2..13040]),
            );
            let mut novel = Vec::new();
            assert!(h.take_suffix(BASE + frame_ns(6600), |p, _, _| {
                novel.extend_from_slice(p);
                p.len()
            }));
            assert_eq!(novel, src[12800..13040]);
        }
    }
    #[test]
    fn an_earlier_match_cannot_bridge_changed_content_in_the_shared_tail() {
        let src = signal(6500);
        let mut direct = src.clone();
        for sample in &mut direct[6100 * 2..6350 * 2] {
            *sample = 0;
        }
        let mut h = CaptureHandoff::default();
        h.record_sent(&src[..12800], mark(0, 5_000_000), &proof(&src[..12800]));
        h.record_isolated(&direct, mark(0, 5_000_000), &proof(&direct));
        assert!(!h.take_suffix(BASE + frame_ns(6600), |_, _, _| panic!("divergent PCM")));
        assert_eq!(h.pending_direct_frames(), None);
    }
    #[test]
    fn a_native_clock_step_inside_a_periodic_tail_requires_a_new_witness() {
        let mut src = signal(4100);
        for i in 2500..4100 {
            let s = (12000.0 * (std::f64::consts::TAU * (i % 400) as f64 / 400.0).sin()) as i16;
            src[2 * i] = s;
            src[2 * i + 1] = s;
        }
        let mut h = CaptureHandoff::default();
        h.record_sent(&src[..7200], mark(0, 15_000_000), &proof(&src[..7200]));
        h.record_isolated(&src[..5300], mark(0, 15_000_000), &proof(&src[..5300]));
        h.record_isolated(&src[6100..8000], mark(3050, 15_000_000), &proof(&src[6100..8000]));
        assert!(!h.take_suffix(BASE + frame_ns(4100), |_, _, _| panic!("lost cycle")));
        assert_eq!(h.pending_direct_frames(), None);
    }
    #[test]
    fn clockless_preroll_before_both_witnesses_is_never_used_as_clock_evidence() {
        let src = signal(6600);
        let mut h = CaptureHandoff::default();
        h.record_sent(&src[..480], None, &proof(&src[..480]));
        h.record_sent(&src[480..12800], mark(240, 5_000_000), &proof(&src[480..12800]));
        h.record_isolated(&src[..960], None, &proof(&src[..960]));
        h.record_isolated(&src[960..13040], mark(480, 5_000_000), &proof(&src[960..13040]));
        let mut out = Vec::new();
        assert!(h.take_suffix(BASE + frame_ns(6600), |p, _, _| {
            out.extend_from_slice(p);
            p.len()
        }));
        assert_eq!(out, src[12800..13040]);
    }
    #[test]
    fn small_clock_steps_cannot_accumulate_behind_a_silent_tail() {
        let mut src = signal(2600);
        src[3260..].fill(0);
        let mut h = CaptureHandoff::default();
        h.record_sent(&src[..4056], mark(0, 5_000_000), &proof(&src[..4056]));
        h.record_isolated(&src[..3260], mark(0, 5_000_000), &proof(&src[..3260]));
        for i in 0..40 {
            let start = 1630 + i * 11 + 1;
            h.record_isolated(
                &src[start * 2..(start + 10) * 2],
                mark(start, 5_000_000),
                &proof(&src[start * 2..(start + 10) * 2]),
            );
        }
        assert!(!h.take_suffix(BASE + frame_ns(2090), |_, _, _| panic!(
            "accumulated frame drift"
        )));
        assert_eq!(h.pending_direct_frames(), None);
    }
    #[test]
    fn compare_each_clock_feasible_lag_on_its_actual_overlap() {
        let src = signal(8192);
        let mut raw = History::default();
        let mut tap = History::default();
        raw.push(&src[..7680 * 2], mark(0, 5_000_000), &proof(&src[..7680 * 2]));
        tap.push(&src[256 * 2..7936 * 2], mark(256, 5_000_000), &proof(&src[256 * 2..7936 * 2]));
        // The most recent source clock updates leave 480 and 960 frames.
        // Even the shortest wrong hypotheses have 108 witnessed frames.
        let Some(Boundary::Covered(cut)) = per_lag(&raw, &tap, 7200, 6720, -598, 372) else {
            panic!("distinctive common samples");
        };
        assert_eq!(cut, 7424);
        // One alternative no longer has enough observed PCM.
        assert!(per_lag(&raw, &tap, 7200, 6720, -598, 385).is_none());
    }

    #[test]
    fn a_quiet_alternative_and_a_half_sample_shift_do_not_establish_a_cut() {
        let src = signal(8193);
        let mut raw = History::default();
        raw.push(&src[..7680 * 2], mark(0, 5_000_000), &proof(&src[..7680 * 2]));
        let smeared: Vec<_> = src[..7680 * 2]
            .iter()
            .zip(&src[2..])
            .map(|(&a, &b)| ((i32::from(a) + i32::from(b)) / 2) as i16)
            .collect();
        let mut tap = History::default();
        tap.push(&smeared, mark(0, 5_000_000), &proof(&smeared));
        assert!(per_lag(&raw, &tap, 7200, 6720, -360, 360).is_none());
        let silent = vec![0; 7680 * 2];
        let mut quiet = History::default();
        quiet.push(&silent, mark(0, 5_000_000), &proof(&silent));
        assert!(per_lag(&quiet, &quiet, 7200, 6720, -360, 360).is_none());
    }
}
