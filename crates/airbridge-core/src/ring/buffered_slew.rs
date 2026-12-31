//! Interpolate only the small additional source advance used to return buffered audio.
use super::{demand::DemandReadPlan, ResampledRead, SampleRing, RESAMPLE_UNIT};
use crate::CHANNELS;
use std::sync::{
    atomic::{AtomicI16, AtomicUsize, Ordering},
    OnceLock,
};
const HALF: usize = 6;
// Ordinary-rate interpolation can include the next filtered frame.
pub(crate) const BUFFERED_SUPPORT_FRAMES: usize = HALF + 1;
const TAPS: usize = 2 * HALF;
const PHASES: usize = 128;
const SCALE: i64 = 1 << 14;
type Kernel = [[i16; TAPS]; PHASES + 1];

struct Rate {
    nominal: u32,
    extra_step: i32,
    extra_budget: u32,
    spent: u32,
}

pub(crate) struct BufferedReader {
    kernel: &'static Kernel,
    end: AtomicUsize,
    history: [[AtomicI16; CHANNELS]; HALF],
}
impl BufferedReader {
    pub(crate) fn new() -> Self {
        static TABLE: OnceLock<Kernel> = OnceLock::new();
        // Build the windowed-sinc table when the session opens, outside the callback.
        let kernel = TABLE.get_or_init(|| {
            std::array::from_fn(|p| {
                let sinc = |x: f64| {
                    if x.abs() < 1e-9 {
                        1.0
                    } else {
                        let a = std::f64::consts::PI * x;
                        a.sin() / a
                    }
                };
                let values: [f64; TAPS] = std::array::from_fn(|k| {
                    let x = k as f64 + 1.0 - HALF as f64 - p as f64 / PHASES as f64;
                    sinc(x) * sinc(x / HALF as f64)
                });
                let sum: f64 = values.iter().sum();
                let mut row = values.map(|w| (w * SCALE as f64 / sum).round() as i16);
                let middle = HALF - 1 + usize::from(p > PHASES / 2);
                row[middle] += (SCALE - row.iter().map(|&w| i64::from(w)).sum::<i64>()) as i16;
                row
            })
        });
        Self {
            kernel,
            end: AtomicUsize::new(usize::MAX),
            history: std::array::from_fn(|_| std::array::from_fn(|_| AtomicI16::new(0))),
        }
    }
    #[cfg(test)]
    pub(crate) fn retained_frame_at(&self, cursor: usize) -> Option<[i16; CHANNELS]> {
        (self.end.load(Ordering::Relaxed) == cursor)
            .then(|| std::array::from_fn(|c| self.history[HALF - 1][c].load(Ordering::Relaxed)))
    }

    pub(crate) fn invalidate_history(&self) {
        self.end.store(usize::MAX, Ordering::Relaxed);
    }
    pub(crate) fn read(
        &self,
        queue: &SampleRing,
        output: &mut [i16],
        phase: &mut u32,
        rate: u32,
        extra_step: i32,
        extra_budget: u32,
        spent: u32,
    ) -> (ResampledRead, u32) {
        let start = queue.read.0.load(Ordering::Relaxed);
        let plan = queue.demand_read_plan(
            start, output.len() / CHANNELS, *phase, rate, extra_step, extra_budget,
        );
        let available = plan.usable_frames;
        let rate = Rate {
            nominal: rate,
            extra_step,
            extra_budget,
            spent,
        };
        let input = queue.reader(start, available * CHANNELS);
        // Filtering uses up to twelve taps per channel. Dispatch once so the
        // ordinary callback keeps its direct ring loads throughout the loop.
        if available > plan.nominal_frames {
            self.render(
                queue, start, &plan, output, phase, rate, |p| input.sample(p),
                |frame| {
                    if frame < plan.first_extra_output { plan.nominal_frames } else { available }
                },
                #[cfg(test)]
                false,
            )
        } else if input.overlay.is_some() {
            self.render(
                queue, start, &plan, output, phase, rate, |p| input.sample(p), |_| available,
                #[cfg(test)]
                false,
            )
        } else {
            self.render(
                queue, start, &plan, output, phase, rate, |p| queue.raw_sample(p), |_| available,
                #[cfg(test)]
                true,
            )
        }
    }

    /// Read only normally published frames and retain full FIR support after
    /// the callback. A parked demand source cannot fund learned repayment.
    pub(crate) fn read_nominal_advance(
        &self,
        queue: &SampleRing,
        output: &mut [i16],
        phase: &mut u32,
        rate: u32,
        extra_step: u32,
        extra_budget: u32,
        spent: u32,
        reserve: usize,
    ) -> Option<(ResampledRead, u32)> {
        let start = queue.read.0.load(Ordering::Relaxed);
        let requested = output.len() / CHANNELS;
        let mut plan = queue.demand_read_plan(start, requested, *phase, rate, 0, 0);
        let available = plan.nominal_frames;
        let advance = (requested as u64 * u64::from(extra_step)).min(u64::from(extra_budget));
        let end = u64::from(*phase) + requested as u64 * u64::from(rate) + advance;
        let frames = end.div_ceil(u64::from(RESAMPLE_UNIT)) as usize;
        if frames.saturating_add(reserve.max(BUFFERED_SUPPORT_FRAMES)) > available
            || queue.standby().is_some_and(|slot| {
                slot.intersects(start, (frames + BUFFERED_SUPPORT_FRAMES) * CHANNELS)
            })
        {
            return None;
        }
        plan.usable_frames = available;
        plan.first_extra_output = requested;
        let input = queue.reader(start, (frames + BUFFERED_SUPPORT_FRAMES) * CHANNELS);
        if input.overlay.is_some() {
            return None;
        }
        let rate = Rate {
            nominal: rate,
            extra_step: extra_step as i32,
            extra_budget,
            spent,
        };
        Some(self.render(
            queue, start, &plan, output, phase, rate, |p| input.sample(p), |_| available,
            #[cfg(test)]
            false,
        ))
    }

    fn render(
        &self,
        queue: &SampleRing,
        start: usize,
        plan: &DemandReadPlan,
        output: &mut [i16],
        phase: &mut u32,
        clock: Rate,
        source_sample: impl Fn(usize) -> i16,
        source_limit: impl Fn(usize) -> usize,
        #[cfg(test)] trace_nominal: bool,
    ) -> (ResampledRead, u32) {
        let available = plan.usable_frames;
        let Rate {
            nominal: rate,
            extra_step,
            extra_budget,
            spent,
        } = clock;
        let mut read = ResampledRead {
            samples: 0,
            #[cfg(feature = "audio-latency")]
            start,
            #[cfg(feature = "audio-latency")]
            available_frames: available,
            #[cfg(feature = "audio-latency")]
            demand_boundary: (available > plan.nominal_frames)
                .then_some((plan.nominal_frames, plan.first_extra_output)),
        };
        if available == 0 {
            *phase = 0;
            return (read, 0);
        }
        let previous: [[i16; CHANNELS]; HALF] = std::array::from_fn(|i| {
            std::array::from_fn(|c| self.history[i][c].load(Ordering::Relaxed))
        });
        let contiguous = self.end.load(Ordering::Relaxed) == start;
        #[cfg(test)]
        use crate::tests::primary_return_blackout::{
            observed_buffered_contribution, watching_playback_source,
        };
        #[cfg(test)]
        let custody = (trace_nominal && watching_playback_source(queue, None))
            .then(|| (std::cell::Cell::new(None), std::cell::RefCell::new(Vec::new())));
        let current = |at: usize, c: usize| {
            let cursor = start.wrapping_add(at * CHANNELS + c);
            #[cfg(test)]
            if let Some((replaced, inputs)) = &custody {
                match replaced.get() {
                    Some(target) if target == cursor => return 0,
                    None if watching_playback_source(queue, Some(cursor)) => inputs.borrow_mut().push(cursor),
                    _ => {}
                }
            }
            source_sample(cursor)
        };
        let sample = |at: isize, c: usize, support: usize| {
            if at < 0 && contiguous {
                #[cfg(test)]
                crate::tests::primary_return_blackout::observed_playback_operand(
                    queue, start.wrapping_sub(at.unsigned_abs() * CHANNELS).wrapping_add(c), false, true,
                );
                return previous[(HALF as isize + at) as usize][c];
            }
            let at = at.clamp(0, support as isize - 1) as usize;
            current(at, c)
        };
        let filtered = |center: isize, offset: u64, c: usize, support: usize| {
            let row = ((offset * PHASES as u64 + u64::from(RESAMPLE_UNIT / 2))
                / u64::from(RESAMPLE_UNIT)) as usize;
            if row == 0 {
                return i64::from(sample(center, c, support));
            }
            if row == PHASES {
                return i64::from(sample(center + 1, c, support));
            }
            // Only edge windows need history or per-tap clamping to the visible frames.
            let interior = center >= HALF as isize - 1 && center + (HALF as isize) < support as isize;
            let mut acc = 0i64;
            let mut low = i16::MAX;
            let mut high = i16::MIN;
            for (i, &weight) in self.kernel[row].iter().enumerate() {
                let at = center + i as isize + 1 - HALF as isize;
                let x = if interior { current(at as usize, c) } else { sample(at, c, support) };
                low = low.min(x);
                high = high.max(x);
                acc += i64::from(x) * i64::from(weight);
            }
            ((acc + SCALE / 2).div_euclid(SCALE)).clamp(i64::from(low), i64::from(high))
        };
        let unit = u64::from(RESAMPLE_UNIT);
        let mut position = u64::from(*phase);
        let mut added = 0;
        let signed = |amount: u32| amount as i64 * i64::from(extra_step.signum());
        for frame in output.chunks_exact_mut(CHANNELS) {
            let left = (position / unit) as isize;
            if left as usize >= available {
                break;
            }
            // Lookahead may read a future tap, but never from the parked
            // source while this output frame is still paid by ordinary PCM.
            let support = source_limit(read.samples / CHANNELS);
            let extra = u64::from(spent).saturating_add_signed(signed(added)) % unit;
            let ordinary = (position % unit + unit - extra) % unit;
            let center = left - isize::from(ordinary + extra >= unit);
            for (c, dst) in frame.iter_mut().enumerate() {
                let evaluate = || {
                    let first = filtered(center, extra, c, support);
                    let value = if ordinary == 0 {
                        first
                    } else {
                        let second = filtered(center + 1, extra, c, support);
                        first + (second - first) * ordinary as i64 / i64::from(RESAMPLE_UNIT)
                    };
                    value as i16
                };
                *dst = evaluate();
                #[cfg(test)]
                if let Some((replaced, inputs)) = &custody {
                    // Replace all uses of one scalar coherently, including
                    // clamped edge taps and both filters of the interpolant.
                    // A raw load alone cannot satisfy the custody assertion.
                    let mut inputs = inputs.borrow_mut();
                    inputs.sort_unstable();
                    inputs.dedup();
                    for input in inputs.drain(..) {
                        replaced.set(Some(input));
                        if evaluate() != *dst {
                            observed_buffered_contribution(input, read.samples + c, *dst);
                        }
                    }
                    replaced.set(None);
                }
            }
            let step = extra_step.unsigned_abs().min(extra_budget - added);
            added += step;
            position += u64::from(rate).saturating_add_signed(signed(step));
            read.samples += CHANNELS;
        }
        let advanced = ((position / unit) as usize).min(available);
        for (i, history) in self.history.iter().enumerate() {
            for (c, dst) in history.iter().enumerate() {
                dst.store(
                    sample(advanced as isize + i as isize - HALF as isize, c, available),
                    Ordering::Relaxed,
                );
            }
        }
        let end = start.wrapping_add(advanced * CHANNELS);
        self.end.store(end, Ordering::Relaxed);
        *phase = if advanced == available {
            0
        } else {
            (position % unit) as u32
        };
        queue.read.0.store(end, Ordering::Release);
        let spent = (i64::from(spent) + signed(added)) as u32;
        // Exhausting the last physical frame also resets the fixed-point
        // position. The new timeline must not inherit its fractional offset.
        let retained = if advanced == available {
            spent - spent % RESAMPLE_UNIT
        } else {
            spent
        };
        (read, retained)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::FRAME_SAMPLES;
    use std::time::{Duration, Instant};

    #[test]
    fn filtered_funded_prefix_keeps_its_selected_original_until_the_due_tail() {
        let ring = SampleRing::playback(2048);
        let prefix_only = SampleRing::playback(2048);
        let prefix_frames = 8;
        let original = [2400, -3100].repeat(FRAME_SAMPLES / CHANNELS);
        let prepared = [-6800, 7500].repeat(FRAME_SAMPLES / CHANNELS);
        let fallback = [9100; FRAME_SAMPLES];
        let gate = ring.prepare_standby().unwrap();
        let ticket = gate.arm(ring.write_cursor(), ring.read_cursor()).unwrap();
        assert_eq!(ring.push(&fallback), FRAME_SAMPLES);
        assert!(gate.offer_original(ticket, &original));
        ring.discard(FRAME_SAMPLES - prefix_frames * CHANNELS);
        prefix_only.push(&original[..prefix_frames * CHANNELS]);

        let now = Instant::now();
        ring.push_demand_timed_with(
            11, 42, ring.demand_registration_epoch(), crate::codec::DemandCondition::RecoveryDebt, now, now, now + Duration::from_millis(10),
            &prepared, |_, _| {},
        ).unwrap();
        ring.set_demand_test_time(Some(now));
        let entry = ring.demand_callback_entry(24);
        ring.begin_demand_callback(Some(11), 42, entry);

        let renderer = BufferedReader::new();
        let oracle = BufferedReader::new();
        let mut out = [0; 24 * CHANNELS];
        let mut before = [0; 8 * CHANNELS];
        let (read, _) = renderer.read(
            &ring, &mut out, &mut 0, RESAMPLE_UNIT, 0, 0, RESAMPLE_UNIT / 2,
        );
        let (prior, _) = oracle.read(
            &prefix_only, &mut before, &mut 0, RESAMPLE_UNIT, 0, 0, RESAMPLE_UNIT / 2,
        );
        assert_eq!(read.samples, out.len());
        assert_eq!(prior.samples, before.len());
        assert_eq!(&out[..before.len()], before.as_slice());
        // After both the old and new FIR support have cleared the join, both
        // channels must come from the prepared source.
        assert_eq!(&out[18 * CHANNELS..], &prepared[..6 * CHANNELS]);
        #[cfg(feature = "audio-latency")]
        assert_eq!(read.demand_boundary, Some((prefix_frames, prefix_frames)));

        // Even though this filter still has nonzero history and the parked
        // frame was partly rendered, the next callback needs its own proof.
        let read_before = ring.read_cursor();
        ring.set_demand_test_time(Some(now + Duration::from_millis(11)));
        let expired = ring.demand_callback_entry(4);
        ring.begin_demand_callback(Some(11), 42, expired);
        let mut untouched = [71; 4 * CHANNELS];
        let (short, _) = renderer.read(
            &ring, &mut untouched, &mut 0, RESAMPLE_UNIT, 0, 0, RESAMPLE_UNIT / 2,
        );
        assert_eq!(short.samples, 0);
        assert_eq!(ring.read_cursor(), read_before);
        assert_eq!(untouched, [71; 4 * CHANNELS]);
    }
}
