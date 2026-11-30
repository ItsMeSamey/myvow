// Exact phase proof for an already observed stationary stereo frontier.
use super::{frame_ns, History, PACKET_FRAMES, SAMPLE_RATE};

const NS: i128 = 1_000_000_000;
const MAX_PERIOD: usize = SAMPLE_RATE as usize / 40;

// Express each native measurement as an interval for the time of the first
// retained frame (nanoseconds times sample rate). Estimated centers can move
// when Pulse refreshes its clock. Their uncertainty and the real receipt of
// each block must still admit one timeline for this recording.
struct ClockEvidence {
    origin: (i128, i128),
    revised: bool,
    terminal: Option<(i128, i128)>,
    possible_loss: Option<i128>,
}

fn measured_origin(
    history: &History,
    now: u64,
    first_frame: usize,
    last_frame: usize,
) -> Option<ClockEvidence> {
    let first = history.blocks.front()?;
    let base = history.base_frame();
    let rate = i128::from(SAMPLE_RATE);
    let offset = |ordinal: u64| (i128::from(ordinal) - i128::from(base)) * NS;
    let mut origin = (i128::MIN, i128::MAX);
    let mut centers = (i128::MAX, i128::MIN);
    let mut before = None::<i128>;
    let mut terminal_lower = None::<i128>;
    let mut after = None::<i128>;
    let from = base + first_frame as u64;
    let through = base + last_frame as u64;
    let mut last_receipt = first.observed_ns;
    let mut last_mark = None;
    let mut advances = 0;
    let mut marked_until = base;
    for b in &history.blocks {
        let elapsed = b.observed_ns.checked_sub(first.observed_ns)?;
        if b.observed_ns < last_receipt
            || elapsed.abs_diff(frame_ns((b.start - first.start) as usize)) > frame_ns(MAX_PERIOD)
        {
            return None;
        }
        last_receipt = b.observed_ns;
        if let Some(stamp) = b.stamp {
            if b.start.saturating_sub(marked_until) > (MAX_PERIOD / 2) as u64 {
                return None;
            }
            // The original timestamp belongs to b.start, even when the ring
            // trimmed a prefix. Do not advance its lower bound into the block.
            b.capture_bounds(b.start, now)?;
            let lo = stamp.time_ns.saturating_sub(stamp.uncertainty_ns);
            let hi = stamp.time_ns.checked_add(stamp.uncertainty_ns)?;
            let lower = (i128::from(lo) - 1) * rate - offset(b.start);
            let upper = (i128::from(hi) + 1) * rate - offset(b.start);
            origin = (origin.0.max(lower), origin.1.min(upper));
            let center = i128::from(stamp.time_ns) * rate - offset(b.start);
            centers = (centers.0.min(center), centers.1.max(center));
            if b.start <= through {
                terminal_lower = Some(terminal_lower.map_or(lower, |v| v.max(lower)));
            }
            if b.start <= from {
                before = Some(before.map_or(lower, |v| v.max(lower)));
            }
            if b.start >= through {
                after = Some(after.map_or(upper, |v| v.min(upper)));
            } else if b.end > through {
                let projected = b.stamp_at(through)?;
                let hi = projected.time_ns.checked_add(projected.uncertainty_ns)?;
                let upper = (i128::from(hi) + 1) * rate - offset(through);
                after = Some(after.map_or(upper, |v| v.min(upper)));
            }
            if last_mark.is_none_or(|(at, time, receipt)| {
                b.start.saturating_sub(at) >= PACKET_FRAMES as u64
                    && stamp.time_ns > time
                    && b.observed_ns > receipt
            }) {
                advances += 1;
                last_mark = Some((b.start, stamp.time_ns, b.observed_ns));
            }
            marked_until = b.end;
        }
    }
    (advances >= 4
        && origin.0 <= origin.1
        && history.received - marked_until <= (MAX_PERIOD / 2) as u64
        && now.checked_sub(last_receipt)? <= frame_ns(2 * MAX_PERIOD))
    .then_some(ClockEvidence {
        origin,
        terminal: terminal_lower.zip(after),
        revised: centers.1 - centers.0 > 4 * NS + rate,
        // Forward loss can only increase origin. A lower before the
        // witness and an upper after it bound all omissions across it.
        possible_loss: after.zip(before).map(|(hi, lo)| hi - lo),
    })
}

// At least three periods must fit in the measured witness. Recognize a
// repeating stereo program against one fixed template, including integer
// conversion ties. The independent seam comparison remains byte-exact.
fn repeating(raw: &History, start: usize, end: usize, budget: &mut usize) -> Option<usize> {
    let Some(marks) = super::exact::landmarks(raw, start + MAX_PERIOD, end) else {
        return None;
    };
    let mut near = |i: usize, j: usize| {
        if *budget == 0 {
            return false;
        }
        *budget -= 1;
        raw.sample(i)
            .iter()
            .zip(raw.sample(j))
            .all(|(&a, b)| a.abs_diff(b) <= 1)
    };
    for period in 1..=MAX_PERIOD {
        if !marks
            .iter()
            .all(|&i| near(i, i - period) && near(i - 1, i - period - 1))
        {
            continue;
        }
        if (start + period..end).all(|i| near(i, start + (i - start) % period)) {
            return Some(period);
        }
    }
    None
}

// The caller found an exact 80ms stereo match at this observed cut. Rule
// out every other clock-feasible phase, including cuts whose tails have yet
// to arrive. A one-LSB conversion difference cannot eliminate a rival phase.
pub(super) fn unique(
    raw: &History,
    tap: &History,
    now: u64,
    low: i64,
    high: i64,
    lag: i64,
) -> bool {
    let r = raw.len() as i64;
    let t = tap.len() as i64;
    let witness = super::HISTORY as i64 / 2;
    let cut = r + lag;
    if !(witness..=t).contains(&cut) {
        return false;
    }
    let evidence = measured_origin(raw, now, (r - witness) as usize, (r - 1) as usize).zip(
        measured_origin(tap, now, (cut - witness) as usize, (cut - 1) as usize),
    );
    let Some((a, b)) = evidence else {
        return false;
    };
    // These intervals test the proposed constant registration. The outer
    // native-tip corridor still supplies every rival, including after a gap.
    let proposed = i128::from(lag) * NS;
    if proposed < a.origin.0 - b.origin.1 || proposed > a.origin.1 - b.origin.0 {
        return false;
    }
    // A PA monitor can deliver untagged PCM before its modeled source
    // presentation time. Include every phase the independent native clocks
    // support, even when one lies outside the receipt-based tip range.
    let (mut lower, mut upper) = (a.origin.0 - b.origin.1, a.origin.1 - b.origin.0);
    if a.revised || b.revised {
        let Some((raw_tip, tap_tip)) = a.terminal.zip(b.terminal) else {
            return false;
        };
        // Forward loss can raise the local origin. An older precise upper
        // cannot rule out a later physically possible terminal registration.
        lower = lower.min(raw_tip.0 - tap_tip.1);
        upper = upper.max(raw_tip.1 - tap_tip.0);
    }
    let lower = lower.div_euclid(NS) - 1;
    let upper = -(-upper).div_euclid(NS) + 1;
    let (Ok(lower), Ok(upper)) = (i64::try_from(lower), i64::try_from(upper)) else {
        return false;
    };
    let low = low.min(t - r).min(lower);
    let high = high.max(t - r).max(upper);
    let end = r.min(t - high);
    let start = end - witness;
    if high - low > (2 * MAX_PERIOD + 2) as i64 || start < 0 || start + low < 0 {
        return false;
    }
    let mut budget = 65_536 - 2 * raw.len();
    let Some(period) = repeating(raw, start as usize, r as usize, &mut budget) else {
        return false;
    };
    if a.revised || b.revised {
        // If either FIFO may have silently skipped an entire repeating
        // period, exact PCM cannot resolve chronological ownership. Smaller
        // isolated frame losses can also disappear on a constant plateau.
        let Some((raw_loss, tap_loss)) = a.possible_loss.zip(b.possible_loss) else {
            return false;
        };
        let loss = raw_loss.max(tap_loss).div_euclid(NS);
        if loss < 0 || loss >= period as i128 {
            return false;
        }
        // A skipped short motif may straddle the seam: the next copy in
        // the original program can match the missing copy exactly. Compare
        // the terminal stereo pair with each still reachable template phase,
        // including the phases after the cut. The next real PCM may change.
        let template = start as usize;
        let last = raw.len() - 1;
        let terminal_phase = (last - template) % period;
        for delta in 1..=loss as usize {
            for phase in [
                (terminal_phase + delta) % period,
                (terminal_phase + period - delta) % period,
            ] {
                if budget < 2 {
                    return false;
                }
                budget -= 2;
                let matches = |i: usize, j: usize| {
                    raw.sample(i)
                        .iter()
                        .zip(raw.sample(j))
                        .all(|(&x, y)| x.abs_diff(y) <= 4)
                };
                if matches(last, template + phase)
                    && matches(last - 1, template + (phase + period - 1) % period)
                {
                    return false;
                }
            }
        }
    }
    for other in low..=high {
        if other == lag {
            continue;
        }
        // A single distinctive tick followed by a recurring phrase cannot
        // exclude another physical cycle. Require discrepancies throughout
        // the witness and never use a one-LSB artifact to eliminate a phase.
        let mut different = |i: i64| {
            if budget == 0 {
                return false;
            }
            budget -= 1;
            let a = raw.sample(i as usize);
            let b = tap.sample((i + other) as usize);
            a.iter().zip(b).any(|(&x, y)| x.abs_diff(y) > 4)
        };
        let rival_end = r.min(t - other);
        let first = rival_end - witness;
        let tip = rival_end - PACKET_FRAMES as i64;
        if !(tip..rival_end).any(&mut different) {
            return false;
        }
        for quarter in 0..4 {
            let a = first + quarter * witness / 4;
            let b = first + (quarter + 1) * witness / 4;
            if !(0..8).any(|k| different(a + k * (b - a - 1) / 7)) {
                return false;
            }
        }
    }
    true
}
