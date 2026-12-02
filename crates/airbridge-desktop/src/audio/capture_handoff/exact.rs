// Compare uninterrupted stereo recordings across estimated-clock refreshes.
use super::{align::Boundary, History, HISTORY, PACKET_FRAMES, SAMPLE_RATE, WINDOW};
const MIN_COMMON: usize = HISTORY / 2;
const NS: i128 = 1_000_000_000;
fn tip_bounds(history: &History, now: u64) -> Option<(u64, u64)> {
    // If the latest block is untagged, the latest trustworthy lower bound on
    // this FIFO and the wall time at which it was actually admitted still
    // bracket its tail. No capture timestamps are invented for those frames.
    let last = history.blocks.back()?;
    let upper = last
        .capture_bounds(last.end - 1, now)
        .map(|(_, hi)| hi)
        .unwrap_or(last.observed_ns.min(now));
    let lower = history
        .blocks
        .iter()
        .filter_map(|block| {
            block
                .capture_bounds(block.start.max(history.base_frame()), now)
                .map(|(lo, _)| lo)
        })
        .max()?;
    (lower <= upper).then_some((lower, upper))
}
fn change(a: [i16; 2], b: [i16; 2]) -> i32 {
    (i32::from(a[0]) - i32::from(b[0]))
        .abs()
        .max((i32::from(a[1]) - i32::from(b[1])).abs())
}
pub(super) fn landmarks(raw: &History, start: usize, end: usize) -> Option<[usize; 4]> {
    let mut marks = [0; 4];
    for (q, slot) in marks.iter_mut().enumerate() {
        let first = start + q * (end - start) / 4;
        let last = start + (q + 1) * (end - start) / 4;
        let i = (first + 1..last).max_by_key(|&i| change(raw.sample(i), raw.sample(i - 1)))?;
        if change(raw.sample(i), raw.sample(i - 1)) <= 2 {
            return None;
        }
        *slot = i;
    }
    Some(marks)
}
// A distinctive introduction does not identify the end of a repeated phrase.
// Look inside each recording independently, including already-observed audio
// beyond the proposed cut. A missing cycle must not become a claimed splice.
fn distinctive_tail(history: &History, end: usize, radius: usize) -> bool {
    let n = PACKET_FRAMES;
    let from = end - n;
    if !(from + 1..end).any(|i| change(history.sample(i), history.sample(i - 1)) > 2) {
        return false;
    }
    let first = end.saturating_sub(radius).max(n);
    let last = end.saturating_add(radius).min(history.len());
    !(first..=last).any(|e| {
        e != end
            && history.sample(e - 1) == history.sample(end - 1)
            && history.sample(e - n) == history.sample(from)
            && (0..n).all(|i| history.sample(e - n + i) == history.sample(from + i))
    })
}
pub(super) fn boundary(sent: &History, tap: &History, now: u64) -> Option<Boundary> {
    let raw_frames = sent.len();
    let tap_frames = tap.len();
    if raw_frames < MIN_COMMON || tap_frames < MIN_COMMON {
        return None;
    }
    let (rl, rh) = tip_bounds(sent, now)?;
    let (tl, th) = tip_bounds(tap, now)?;
    let rate = i128::from(SAMPLE_RATE);
    let low = ((i128::from(rl) - i128::from(th)) * rate).div_euclid(NS) - 1;
    let high = -((i128::from(tl) - i128::from(rh)) * rate).div_euclid(NS) + 1;
    let r = i64::try_from(sent.len()).ok()?;
    let t = i64::try_from(tap.len()).ok()?;
    let low = i64::try_from(low).ok()? + t - r;
    let high = i64::try_from(high).ok()? + t - r;

    // Every clock-permitted offset needs a common observed interval.
    let start = 0.max(-low);
    let end = r.min(t - high);
    if high < low || end - start < MIN_COMMON as i64 {
        return None;
    }
    // An older gap can precede a later exact recording. Prefilter only on
    // samples inside every candidate's recent, complete stereo witness.
    let newest_start = r.min(t - low) - MIN_COMMON as i64;
    if end <= newest_start {
        return None;
    }
    let marks = landmarks(sent, newest_start as usize, end as usize)?;
    let mut found = None;
    let mut examined = 0;
    for lag in low..=high {
        if marks
            .iter()
            .any(|&i| sent.sample(i) != tap.sample((i as i64 + lag) as usize))
        {
            continue;
        }
        examined += 1;
        if examined > 8 {
            return None;
        }
        let b = r.min(t - lag) as usize;
        let a = b - MIN_COMMON;
        if !(a..b).all(|i| sent.sample(i) == tap.sample((i as i64 + lag) as usize)) {
            continue;
        }
        let radius = ((high - low) as usize).max(6 * WINDOW);
        if (!distinctive_tail(sent, b, radius)
            || !distinctive_tail(tap, (b as i64 + lag) as usize, radius))
            && !super::stationary::unique(sent, tap, now, low, high, lag)
        {
            return None;
        }
        if found.replace(lag).is_some() {
            return None;
        }
    }
    let cut = usize::try_from(r + found?).ok()?;
    if cut > tap.len() {
        let missing = cut - tap.len();
        (missing <= 4 * PACKET_FRAMES).then_some(Boundary::Pending(missing))
    } else {
        Some(Boundary::Covered(cut))
    }
}
pub(super) struct Challenge {
    received: u64,
    epoch: u64,
    frames: usize,
}
impl Challenge {
    pub(super) fn new(tap: &History, frames: usize) -> Self {
        Self {
            received: tap.received,
            epoch: tap.epoch,
            frames,
        }
    }
    pub(super) fn check(&self, raw: &History, tap: &History) -> Option<Boundary> {
        if tap.epoch != self.epoch || self.received < tap.base_frame() || raw.len() < self.frames {
            return None;
        }
        let start = (self.received - tap.base_frame()) as usize;
        let n = (tap.len() - start).min(self.frames);
        if !(0..n).all(|i| tap.sample(start + i) == raw.sample(raw.len() - self.frames + i)) {
            return None;
        }
        if n == self.frames {
            // The original comparison ended before this suffix. Its final
            // observed samples must still distinguish the actual boundary.
            if !distinctive_tail(raw, raw.len(), MIN_COMMON)
                || !distinctive_tail(tap, start + n, MIN_COMMON)
            {
                return None;
            }
            Some(Boundary::Covered(start + n))
        } else {
            Some(Boundary::Pending(self.frames - n))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::fixture_provenance as proof;
    use super::super::{frame_ns, CaptureTiming};
    use super::*;
    const BASE: u64 = 10_000_000_000;
    fn noise(n: usize) -> Vec<i16> {
        let mut value = 11u32;
        (0..n * 2)
            .map(|_| {
                value = value.wrapping_mul(1664525).wrapping_add(1013904223);
                (value >> 16) as i16
            })
            .collect()
    }
    fn history(src: &[i16], start: usize) -> History {
        let mut h = History::default();
        for (j, pcm) in src.chunks(240).enumerate() {
            let t = start + 120 * j;
            let stamp = (j % 4 != 0).then_some(CaptureTiming {
                time_ns: BASE + frame_ns(t),
                uncertainty_ns: 16_000_000,
            });
            h.push(pcm, stamp, &proof(pcm));
        }
        h
    }
    #[test]
    fn exact_observed_frontier_survives_clock_refreshes_and_untagged_fragments() {
        let a = noise(8400);
        let raw = history(&a[..16000], 0);
        let tap = history(&a[1000..16480], 500);
        assert!(
            matches!(boundary(&raw,&tap,BASE+frame_ns(8240)),Some(Boundary::Covered(n)) if tap.len()-n==240)
        );
        let mut damaged = tap;
        damaged.samples[4000][1] ^= 1;
        assert!(boundary(&raw, &damaged, BASE + frame_ns(8240)).is_none());
    }
    #[test]
    fn a_unique_recording_with_a_repeating_end_is_ambiguous() {
        let mut a = noise(8400);
        for i in 6700..8400 {
            let j = 6700 + i % 240;
            a[2 * i] = a[2 * (j - 240)];
            a[2 * i + 1] = a[2 * (j - 240) + 1];
        }
        let raw = history(&a[..16000], 0);
        let tap = history(&a[1000..16480], 500);
        assert!(boundary(&raw, &tap, BASE + frame_ns(8240)).is_none());
    }
    #[test]
    fn pending_native_suffix_must_arrive_unchanged_through_last_sent_frame() {
        let a = noise(8400);
        let raw = history(&a[..16000], 0);
        let mut tap = history(&a[1000..15760], 500);
        assert!(matches!(
            boundary(&raw, &tap, BASE + frame_ns(8010)),
            Some(Boundary::Pending(120))
        ));
        let cut = Challenge::new(&tap, 120);
        tap.push(&a[15760..15840], None, &proof(&a[15760..15840]));
        assert!(matches!(cut.check(&raw, &tap), Some(Boundary::Pending(80))));
        tap.push(&a[15840..16100], None, &proof(&a[15840..16100]));
        assert!(matches!(cut.check(&raw,&tap),Some(Boundary::Covered(n)) if tap.len()-n==50));
        let i = tap.len() - 80;
        tap.samples[i][0] ^= 1;
        assert!(cut.check(&raw, &tap).is_none());
        tap.clear();
        assert!(cut.check(&raw, &tap).is_none());
    }
    #[test]
    fn a_delayed_challenge_must_identify_the_actual_end_of_its_final_samples() {
        for silent in [false, true] {
            let mut a = noise(8400);
            for i in 7640..8400 {
                let from = 7400 + i % 40;
                a[2 * i] = if silent { 0 } else { a[2 * from] };
                a[2 * i + 1] = if silent { 0 } else { a[2 * from + 1] };
            }
            let raw = history(&a[..16000], 0);
            let mut tap = history(&a[1000..15280], 500);
            assert!(matches!(
                boundary(&raw, &tap, BASE + frame_ns(8010)),
                Some(Boundary::Pending(360))
            ));
            let cut = Challenge::new(&tap, 360);
            tap.push(&a[15280..16160], None, &proof(&a[15280..16160]));
            assert!(
                cut.check(&raw, &tap).is_none(),
                "ambiguous terminal, silent={silent}"
            );
        }
    }
    #[test]
    fn an_old_disturbance_can_precede_a_long_exact_stereo_tail() {
        let a = noise(8400);
        let raw = history(&a[..16000], 0);
        let mut tap = history(&a[1000..16480], 500);
        for i in 1000..1128 {
            tap.samples[i] = [0; 2];
        }
        assert!(
            matches!(boundary(&raw,&tap,BASE+frame_ns(8240)),Some(Boundary::Covered(n)) if tap.len()-n == 240)
        );
        tap.samples[6800][1] ^= 1;
        assert!(boundary(&raw, &tap, BASE + frame_ns(8240)).is_none());
    }
}
