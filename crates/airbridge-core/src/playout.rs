use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicI16, AtomicU32, AtomicU64, AtomicUsize, Ordering};

use crate::ring::{
    RecoveryAttempt, SampleRing, RECOVERY_MAX_SKIP, RECOVERY_MIN_SKIP, RECOVERY_WINDOW, RESAMPLE_UNIT,
};
use crate::{CHANNELS, SAMPLE_RATE};

pub(crate) const BUFFER_SAMPLES: usize = 8192;

const FRAMES_PER_MS: usize = SAMPLE_RATE as usize / 1_000;
const ENDPOINT_HISTORY: usize = 8;
const DEADBAND: usize = 5 * FRAMES_PER_MS;
const MAX_CORRECTION: u32 = RESAMPLE_UNIT / 50;
// Source throughput is an indirect clock observation. Limit the correction
// adopted during retained playback to 1,000 ppm of nominal, rounded inward.
const MAX_RETAINED_CORRECTION: u32 = RESAMPLE_UNIT / 1_000;
const BUFFERED_EXTRA_STEP: u32 = RESAMPLE_UNIT / 2_000;
// An explicit live slider edit takes about two seconds to move one 10 ms frame.
const PRIORITY_STEP: u32 = RESAMPLE_UNIT / 200;
// A 2 ms advance can be earned twice in one retained-source episode.
const BUFFERED_EXTRA_BUDGET: u32 = (2 * FRAMES_PER_MS) as u32 * RESAMPLE_UNIT;
const RATE_SLEW: u32 = RESAMPLE_UNIT / 400;

const THIN_MIN_RATE: u32 = RESAMPLE_UNIT - RESAMPLE_UNIT / 25;
pub(super) const BACKLOG_HEADROOM: usize = 25 * FRAMES_PER_MS;
const EMERGENCY_MARGIN: usize = 5 * FRAMES_PER_MS;
const RECOVERY_PROBE_INTERVAL: usize = 12 * FRAMES_PER_MS;
// The route epoch, retained-source flag and PCM allowance share a receipt:
// a stale decoder cannot set a mode or spend frames on a replacement route.
const DEBT_BITS: u32 = 13;
const ORDINARY_DEBT_MASK: u64 = (1 << DEBT_BITS) - 1;
const BUFFERED_SOURCE: u64 = 1 << (2 * DEBT_BITS);
const RECOVERY_MASK: u64 = BUFFERED_SOURCE - 1;
const ROUTE_STATE_MASK: u64 = (BUFFERED_SOURCE << 1) - 1;

// The existing 16/32768 step is about 488 ppm, a slight pitch shift.
const LEARNED_REPAYMENT_STEP: u32 = BUFFERED_EXTRA_STEP;
const NO_LEARNED_ROUTE: u64 = u64::MAX;

/// One render callback owns this lane. The producer owns only the debt
/// receipt. Keep already-consumed whole frames apart from FIR fractional
/// history until a single same-route debit can settle.
struct LearnedRepayment {
    route: AtomicU64,
    fraction: AtomicU32,
    authorized: AtomicBool,
    unsettled: AtomicUsize,
    exhausted: AtomicUsize,
    #[cfg(test)]
    disabled: AtomicBool,
    #[cfg(test)]
    retired: AtomicUsize,
    #[cfg(test)]
    exhausted_retired: AtomicUsize,
}

impl LearnedRepayment {
    fn new() -> Self {
        Self {
            route: AtomicU64::new(NO_LEARNED_ROUTE),
            fraction: AtomicU32::new(0),
            authorized: AtomicBool::new(false),
            unsettled: AtomicUsize::new(0),
            exhausted: AtomicUsize::new(0),
            #[cfg(test)]
            disabled: AtomicBool::new(false),
            #[cfg(test)]
            retired: AtomicUsize::new(0),
            #[cfg(test)]
            exhausted_retired: AtomicUsize::new(0),
        }
    }

    fn enabled(&self) -> bool {
        #[cfg(test)]
        { !self.disabled.load(Ordering::Relaxed) }
        #[cfg(not(test))]
        { true }
    }

    fn owns_timeline(&self, route: u64) -> bool {
        self.route.load(Ordering::Relaxed) == route
            && (self.authorized.load(Ordering::Relaxed)
                || self.fraction.load(Ordering::Relaxed) != 0
                || self.unpaid() != 0)
    }

    fn clear(&self) {
        self.route.store(NO_LEARNED_ROUTE, Ordering::Relaxed);
        self.fraction.store(0, Ordering::Relaxed);
        self.authorized.store(false, Ordering::Relaxed);
        self.unsettled.store(0, Ordering::Relaxed);
        self.exhausted.store(0, Ordering::Relaxed);
    }

    fn settle(&self, debit: impl FnOnce(usize) -> bool) {
        let advanced = self.unsettled.load(Ordering::Relaxed);
        let exhausted = self.exhausted.load(Ordering::Relaxed);
        let frames = advanced + exhausted;
        if frames != 0 && debit(frames) {
            self.unsettled.store(0, Ordering::Relaxed);
            self.exhausted.store(0, Ordering::Relaxed);
            #[cfg(test)]
            {
                self.retired.fetch_add(advanced, Ordering::Relaxed);
                self.exhausted_retired.fetch_add(exhausted, Ordering::Relaxed);
            }
        }
    }

    fn unpaid(&self) -> usize {
        self.unsettled.load(Ordering::Relaxed) + self.exhausted.load(Ordering::Relaxed)
    }

    fn book(&self, advance: u32) {
        let combined = self.fraction.load(Ordering::Relaxed) + advance;
        self.fraction.store(combined % RESAMPLE_UNIT, Ordering::Relaxed);
        self.unsettled.fetch_add((combined / RESAMPLE_UNIT) as usize, Ordering::Relaxed);
    }
}

#[derive(Clone, Copy)]
struct RecoveryDebt {
    ordinary: usize,
    learned: usize,
}

impl RecoveryDebt {
    fn unpack(receipt: u64) -> Self {
        Self {
            ordinary: (receipt & ORDINARY_DEBT_MASK) as usize,
            learned: ((receipt & RECOVERY_MASK) >> DEBT_BITS) as usize,
        }
    }

    fn pack(self, receipt: u64) -> u64 {
        (receipt & !RECOVERY_MASK) | ((self.learned as u64) << DEBT_BITS) | self.ordinary as u64
    }

    fn total(self) -> usize {
        self.ordinary + self.learned
    }

    fn active(self) -> bool {
        // A sub-splice learned remainder cannot schedule a retirement on its
        // own. Keep its accounting live without blocking native repair.
        self.ordinary != 0 || self.learned >= RECOVERY_MIN_SKIP
    }
}
// Device buffer generations are even. The low bit records a full physical callback.
const DEVICE_PLAYING: u64 = 1;
const MAX_RECOVERY_DEBT: usize = BUFFER_SAMPLES / CHANNELS;

// One 10 ms codec frame at the latency end; retain both at full protection.
pub(super) fn priority_target_frames(strength: u8) -> usize {
    let packet = crate::codec::FRAME_SAMPLES / CHANNELS;
    packet + (crate::PLAYOUT_TARGET_FRAMES - packet) * usize::from(strength.min(100)) / 100
}

pub(super) fn maximum_source_frames(output_frames: usize) -> usize {
    (output_frames * (RESAMPLE_UNIT + MAX_CORRECTION) as usize).div_ceil(RESAMPLE_UNIT as usize)
}

fn actual_extra_advance(consumed: usize, before: u32, after: u32, frames: usize, rate: u32) -> i64 {
    consumed as i64 * i64::from(RESAMPLE_UNIT) + i64::from(after) - i64::from(before)
        - frames as i64 * i64::from(rate)
}

/// Maximum output frames this source prefix could supply, even starting at
/// fractional position zero and using the slowest permitted playout rate.
fn thin_output_frames(source_frames: usize) -> usize {
    (source_frames * RESAMPLE_UNIT as usize).div_ceil(THIN_MIN_RATE as usize)
}

/// The part of this physical callback that the present source cannot fill.
pub(super) fn missing_callback_frames(available: usize, callback: usize) -> usize {
    callback.saturating_sub(thin_output_frames(available))
}

/// Reserve for two successive physical requests while the debt-free route has
/// no new PCM. The first can advance at the fastest servo and priority rates.
/// For the second, fit_rate can slow down to THIN_MIN_RATE to fit the FIFO.
pub(super) fn paired_callback_reserve(frames: usize) -> usize {
    if frames == 0 {
        return 0;
    }
    let unit = RESAMPLE_UNIT as usize;
    let fastest = (RESAMPLE_UNIT + MAX_CORRECTION + PRIORITY_STEP) as usize;
    let first = (frames * fastest).div_ceil(unit);
    // The last of N outputs begins N-1 steps after the initial phase. Allow
    // every phase and one actual source frame at that final position.
    let second = ((frames - 1) * THIN_MIN_RATE as usize).div_ceil(unit) + 1;
    first + second
}

/// Stage a second callback's worth only when both callback periods fit within
/// one native codec frame. Larger callbacks use their immediate PCM shortfall.
pub(super) fn needs_stable_callback_source(available: usize, callback: usize) -> bool {
    let codec_frames = crate::codec::FRAME_SAMPLES / CHANNELS;
    if callback == 0 || callback > codec_frames {
        return false;
    }
    if callback <= codec_frames / 2 {
        available < paired_callback_reserve(callback)
    } else {
        missing_callback_frames(available, callback) != 0
    }
}

#[derive(Default)]
pub(crate) struct Rendered {
    pub(crate) samples: usize,
    pub(crate) dropped_frames: usize,
    pub(crate) underrun: bool,
    pub(crate) initial_prime: bool,
    pub(super) hold_endpoint: bool,
    #[cfg(feature = "audio-latency")]
    pub(crate) source: Option<FrameMapping>,
}

#[cfg(feature = "audio-latency")]
#[derive(Clone, Copy, Debug)]
pub(crate) struct FrameMapping {
    start: usize,
    phase: u32,
    step: u32,
    extra_step: i32,
    extra_budget: u32,
    extra_start: u32,
    available: usize,
    output_start: usize,
    output_end: usize,
    demand_boundary: Option<(usize, usize)>,
}

#[cfg(feature = "audio-latency")]
impl FrameMapping {
    fn from_read(
        read: &crate::ring::ResampledRead,
        phase: u32,
        step: u32,
        output: Range<usize>,
    ) -> Option<Self> {
        debug_assert!(output.end <= read.samples / CHANNELS);
        (!output.is_empty()).then_some(Self {
            start: read.start,
            phase,
            step,
            extra_step: 0,
            extra_budget: 0,
            extra_start: 0,
            available: read.available_frames,
            output_start: output.start,
            output_end: output.end,
            demand_boundary: read.demand_boundary,
        })
    }

    /// A weighted source tap can precede the nominal playhead by FIR lookahead.
    #[cfg(feature = "receive-burst-diagnostics")]
    pub(crate) fn validates_first_support(self, first: usize, output: usize) -> bool {
        self.start.checked_add(crate::ring::BUFFERED_SUPPORT_FRAMES * CHANNELS)
            .is_some_and(|bound| first > bound)
            && self.output_start == 0 && output < self.output_end
            && self.demand_boundary.is_none()
    }

    /// Locate a rendered frame to which the tagged source frame contributed.
    pub(crate) fn output_for(self, cursor: usize) -> Option<(usize, u64)> {
        let offset = cursor.wrapping_sub(self.start);
        let input_frame = offset / CHANNELS;
        if !offset.is_multiple_of(CHANNELS) || input_frame >= self.available {
            return None;
        }
        let unit = u64::from(RESAMPLE_UNIT);
        let phase = u64::from(self.phase);
        let step = u64::from(self.step);
        let coordinate = input_frame as u64 * unit;
        let coordinate = coordinate.saturating_sub(phase);
        let magnitude = u64::from(self.extra_step.unsigned_abs());
        let budget = u64::from(self.extra_budget);
        let retreat = self.extra_step < 0;
        let moving_rate = if retreat {
            step - magnitude
        } else {
            step + magnitude
        };
        // Invert the two straight segments on either side of the capped adjustment.
        let index = if magnitude == 0 {
            (coordinate + step / 2) / step
        } else if coordinate * magnitude < budget * moving_rate {
            (coordinate + moving_rate / 2) / moving_rate
        } else {
            let residual = if retreat {
                coordinate + budget
            } else {
                coordinate.saturating_sub(budget)
            };
            (residual + step / 2) / step
        };
        // Prefix interpolation can only use normally published frames.
        let mut first = self.output_start;
        if let Some((ordinary_frames, first_unfunded)) = self.demand_boundary {
            if input_frame >= ordinary_frames {
                first = first.max(first_unfunded);
                if first >= self.output_end {
                    return None;
                }
            }
        }
        let mut output = index.clamp(first as u64, self.output_end as u64 - 1);
        let change =
            |i: u64| (i * magnitude).min(budget) as i64 * i64::from(self.extra_step.signum());
        let distance = |i: u64| {
            (phase + i * step)
                .saturating_add_signed(change(i))
                .abs_diff(input_frame as u64 * unit)
        };
        if retreat {
            // At the partial last slow step, the nearest sample can be on
            // either straight segment. Check the two endpoints explicitly.
            let before = budget / magnitude;
            if (before..=before + 1).contains(&output) {
                let other = if output == before { before + 1 } else { before };
                if (first as u64..self.output_end as u64).contains(&other)
                    && distance(other) < distance(output)
                {
                    output = other;
                }
            }
        }
        let difference = distance(output);
        let extra_phase = u64::from(self.extra_start).saturating_add_signed(change(output)) % unit;
        let support = if extra_phase != 0 {
            crate::ring::BUFFERED_SUPPORT_FRAMES as u64
        } else {
            u64::from(difference != 0)
        };
        (difference < unit).then_some((
            output as usize,
            (support * 1_000_000_000).div_ceil(u64::from(SAMPLE_RATE)),
        ))
    }
}

// Compare committed source frames with frame demand on ordinary callbacks.
// One producer batch covers the unknown phase at the observation boundaries.
#[derive(Default)]
struct ClockEvidence {
    first_write: AtomicUsize,
    last_write: AtomicUsize,
    requested: AtomicU64,
    last_request: AtomicUsize,
    batch: AtomicUsize,
}

impl ClockEvidence {
    fn clear(&self) {
        self.requested.store(0, Ordering::Relaxed);
    }

    fn observe(&self, write: usize, request: usize) {
        let elapsed = self.requested.load(Ordering::Relaxed);
        let last = self.last_write.load(Ordering::Relaxed);
        self.last_write.store(write, Ordering::Relaxed);
        if elapsed == 0 {
            self.first_write.store(write, Ordering::Relaxed);
            self.batch.store(0, Ordering::Relaxed);
        } else {
            let batch = write.wrapping_sub(last) / CHANNELS;
            if batch > self.batch.load(Ordering::Relaxed) {
                self.batch.store(batch, Ordering::Relaxed);
            }
        }
        self.last_request.store(request, Ordering::Relaxed);
        self.requested
            .store(elapsed + request as u64, Ordering::Relaxed);
    }

    fn qualify(&self, proposed: u32, previous: u32) -> u32 {
        let bounded = |rate: u32| {
            rate.clamp(
                RESAMPLE_UNIT - MAX_RETAINED_CORRECTION,
                RESAMPLE_UNIT + MAX_RETAINED_CORRECTION,
            )
        };
        let previous = bounded(previous);
        // The latest write was observed before its own callback consumed time.
        let elapsed = self
            .requested
            .load(Ordering::Relaxed)
            .saturating_sub(self.last_request.load(Ordering::Relaxed) as u64);
        let batch = self.batch.load(Ordering::Relaxed) as i128;
        if elapsed == 0 || batch == 0 {
            return previous;
        }
        let produced = self
            .last_write
            .load(Ordering::Relaxed)
            .wrapping_sub(self.first_write.load(Ordering::Relaxed))
            / CHANNELS;
        let elapsed = i128::from(elapsed);
        let unit = i128::from(RESAMPLE_UNIT);
        let surplus = produced as i128 - elapsed;
        // One batch and one fixed-point rate step cover boundary phase and
        // quantization. A larger discrepancy can be scheduled overdelivery.
        if surplus.abs() * unit > elapsed * unit / 1_000 + batch * unit + elapsed {
            return RESAMPLE_UNIT;
        }
        let supports = |rate: u32| {
            (surplus * unit - elapsed * (i128::from(rate) - unit)).abs() <= batch * unit
        };
        if surplus.abs() <= batch {
            return if supports(previous) {
                previous
            } else {
                RESAMPLE_UNIT
            };
        }
        if supports(proposed) {
            return bounded(proposed);
        }
        if supports(previous) {
            return previous;
        }
        let correction = (surplus * unit) / elapsed;
        bounded((unit + correction).clamp(0, i128::from(u32::MAX)) as u32)
    }
}

pub(crate) struct DemandOutputReceipt {
    pub(crate) route: u64,
    pub(crate) device: u64,
    pub(crate) playing_with_debt: bool,
}

// One audio callback owns the consumer, guarded by Session. A route reset can be
// requested concurrently and is applied at the start of the next callback.
pub(crate) struct Playout {
    reset_pending: AtomicBool,
    primed: AtomicBool,
    started: AtomicBool,
    reserve_depth: AtomicUsize,
    reserve_callback: AtomicUsize,
    reserve_silence: AtomicUsize,
    phase: AtomicU32,
    #[cfg(test)]
    last_playback_rate: AtomicU32,
    rate: AtomicU32,
    average_queue: AtomicUsize,
    clock: ClockEvidence,
    buffered_reader: crate::ring::BufferedReader,
    qualified_rate: AtomicU32,
    buffered_surplus_frames: AtomicUsize,
    buffered_interruption: AtomicBool,
    buffered_extra_spent: AtomicU32,
    priority_advance: AtomicU32,
    priority_callback_max: AtomicUsize,
    buffered_probe_ready: AtomicBool,
    buffered_probe_stopped: AtomicBool,
    buffered_probe_risks: AtomicUsize,
    buffered_probe_minimum: AtomicUsize,
    buffered_probe_limit: AtomicUsize,
    buffered_probe_goal: AtomicUsize,
    buffered_probe_callback: AtomicUsize,
    was_buffered: AtomicBool,
    recovery: AtomicU64,
    active_recovery: AtomicBool,
    recovery_credit: AtomicUsize,
    recovery_probe_wait: AtomicUsize,
    recovery_spliced: AtomicU64,
    learned_repayment: LearnedRepayment,
    #[cfg(test)]
    measured_frame_ledger: [AtomicUsize; 3],
    #[cfg(test)]
    research_debt_saturated: AtomicBool,
    faded_out: AtomicBool,
    tail: [AtomicI16; CHANNELS],
    device_tail: [AtomicI16; CHANNELS],
    device_state: AtomicU64,
    device_callback_frames: AtomicUsize,
    last_callback_generation: AtomicU64,
    // The low bit qualifies the requested size after two full physical callbacks.
    callback_size_run: AtomicUsize,
    pub(crate) wide_callback_clock: crate::wide_callback::Clock,
    tail_generation: AtomicU64,
}

impl Playout {
    pub(crate) fn new() -> Self {
        Self {
            reset_pending: AtomicBool::new(false),
            primed: AtomicBool::new(false),
            started: AtomicBool::new(false),
            reserve_depth: AtomicUsize::new(0),
            reserve_callback: AtomicUsize::new(0),
            reserve_silence: AtomicUsize::new(0),
            phase: AtomicU32::new(0),
            #[cfg(test)]
            last_playback_rate: AtomicU32::new(RESAMPLE_UNIT),
            rate: AtomicU32::new(RESAMPLE_UNIT),
            average_queue: AtomicUsize::new(0),
            clock: ClockEvidence::default(),
            buffered_reader: crate::ring::BufferedReader::new(),
            qualified_rate: AtomicU32::new(RESAMPLE_UNIT),
            buffered_surplus_frames: AtomicUsize::new(0),
            buffered_interruption: AtomicBool::new(false),
            buffered_extra_spent: AtomicU32::new(0),
            priority_advance: AtomicU32::new(0),
            priority_callback_max: AtomicUsize::new(0),
            buffered_probe_ready: AtomicBool::new(false),
            buffered_probe_stopped: AtomicBool::new(false),
            buffered_probe_risks: AtomicUsize::new(0),
            buffered_probe_minimum: AtomicUsize::new(usize::MAX),
            buffered_probe_limit: AtomicUsize::new(usize::MAX),
            buffered_probe_goal: AtomicUsize::new(0),
            buffered_probe_callback: AtomicUsize::new(0),
            was_buffered: AtomicBool::new(false),
            recovery: AtomicU64::new(0),
            active_recovery: AtomicBool::new(false),
            recovery_credit: AtomicUsize::new(0),
            recovery_probe_wait: AtomicUsize::new(0),
            recovery_spliced: AtomicU64::new(0),
            learned_repayment: LearnedRepayment::new(),
            #[cfg(test)]
            measured_frame_ledger: std::array::from_fn(|_| AtomicUsize::new(0)),
            #[cfg(test)]
            research_debt_saturated: AtomicBool::new(false),
            faded_out: AtomicBool::new(false),
            tail: std::array::from_fn(|_| AtomicI16::new(0)),
            device_tail: std::array::from_fn(|_| AtomicI16::new(0)),
            device_state: AtomicU64::new(0),
            device_callback_frames: AtomicUsize::new(0),
            last_callback_generation: AtomicU64::new(u64::MAX),
            callback_size_run: AtomicUsize::new(0),
            wide_callback_clock: crate::wide_callback::Clock::default(),
            tail_generation: AtomicU64::new(0),
        }
    }

    pub(crate) fn request_reset(&self) {
        self.interrupt_device_buffer();
        let _ = self
            .recovery
            .try_update(Ordering::AcqRel, Ordering::Acquire, |state| {
                Some((state & !ROUTE_STATE_MASK).wrapping_add(ROUTE_STATE_MASK + 1))
            });
        self.reset_pending.store(true, Ordering::Release);
    }

    pub(crate) fn apply_reset(&self) {
        if !self.reset_pending.swap(false, Ordering::AcqRel) {
            return;
        }
        self.device_callback_frames.store(0, Ordering::Relaxed);
        self.callback_size_run.store(0, Ordering::Release);
        self.primed.store(false, Ordering::Relaxed);
        self.started.store(false, Ordering::Relaxed);
        self.reserve_depth.store(0, Ordering::Relaxed);
        self.reserve_callback.store(0, Ordering::Relaxed);
        self.phase.store(0, Ordering::Relaxed);
        self.rate.store(RESAMPLE_UNIT, Ordering::Relaxed);
        self.active_recovery.store(false, Ordering::Relaxed);
        self.reset_recovery_pacing();
        self.clock.clear();
        self.qualified_rate.store(RESAMPLE_UNIT, Ordering::Relaxed);
        self.was_buffered.store(false, Ordering::Relaxed);
        self.reset_buffered_advances();
        self.learned_repayment.clear();
        self.faded_out.store(false, Ordering::Relaxed);
        for sample in &self.tail {
            sample.store(0, Ordering::Relaxed);
        }
        self.clear_device_tail();
    }

    // Limit upper staging only. Already-played frames cannot pay for a wait.
    pub(crate) fn buffered_staging_advance(&self, epoch: u64) -> usize {
        let state = self.recovery.load(Ordering::Acquire);
        if state & !RECOVERY_MASK != (epoch | BUFFERED_SOURCE)
            || self.reset_pending.load(Ordering::Acquire)
        {
            return 0;
        }
        let automatic = self.buffered_extra_spent.load(Ordering::Relaxed);
        let priority = self.priority_advance.load(Ordering::Relaxed);
        ((automatic + priority) / RESAMPLE_UNIT) as usize
    }

    pub(crate) fn recovery_epoch(&self) -> u64 {
        self.recovery.load(Ordering::Acquire) & !ROUTE_STATE_MASK
    }

    /// The decoder has a known contiguous surplus and is feeding the normal
    /// PCM reserve on demand. Its temporary queue level is not clock evidence.
    pub(crate) fn set_buffered_source(&self, epoch: u64, active: bool) {
        let flag = if active { BUFFERED_SOURCE } else { 0 };
        let _ = self
            .recovery
            .try_update(Ordering::AcqRel, Ordering::Acquire, |state| {
                (state & !ROUTE_STATE_MASK == epoch && state & BUFFERED_SOURCE != flag)
                    .then_some((state & !BUFFERED_SOURCE) | flag)
            });
    }

    // Read the epoch before queuing full-sized PCM. A reset between the
    // decoded write and this update must discard the old route's budget.
    #[cfg(test)]
    pub(crate) fn add_recovery_frames_for(&self, epoch: u64, frames: usize) -> bool {
        self.add_split_recovery_frames_for(epoch, frames, 0)
    }

    pub(crate) fn add_split_recovery_frames_for(&self, epoch: u64, frames: usize, learned: usize) -> bool {
        let commit = (frames != 0).then(|| {
            self.recovery.try_update(Ordering::AcqRel, Ordering::Acquire, |state| {
                    if state & !ROUTE_STATE_MASK != epoch {
                        return None;
                    }
                    let mut pending = RecoveryDebt::unpack(state);
                    let room = MAX_RECOVERY_DEBT - pending.total();
                    let added = frames.min(room);
                    let measured = learned.min(added);
                    pending.learned += measured;
                    pending.ordinary += added - measured;
                    Some(pending.pack(state))
                })
        });
        let Some(Ok(previous)) = commit else { return false };
        #[cfg(test)]
        {
            let room = MAX_RECOVERY_DEBT - RecoveryDebt::unpack(previous).total();
            if frames > room {
                self.research_debt_saturated.store(true, Ordering::Relaxed);
            }
            self.measured_frame_ledger[0].fetch_add(learned.min(frames).min(room), Ordering::Relaxed);
        }
        #[cfg(not(test))]
        let _ = previous;
        self.interrupt_buffered_qualification();
        true
    }

    pub(crate) fn interrupt_buffered_qualification(&self) {
        self.buffered_interruption.store(true, Ordering::Release);
    }

    pub(crate) fn take_buffered_interruption(&self) -> bool {
        self.buffered_interruption.load(Ordering::Acquire)
            && self.buffered_interruption.swap(false, Ordering::AcqRel)
    }

    pub(crate) fn recovery_frames(&self) -> usize {
        RecoveryDebt::unpack(self.recovery.load(Ordering::Acquire)).total()
    }

    /// A growing decoder hold needs PCM during its delayed next write. Reuse
    /// an earlier, still-buffered allowance before stretching fresh source.
    /// Only the budget changes here; the render cursor stays with the consumer.
    pub(crate) fn reuse_recovery_for_hold(
        &self,
        depth: usize,
        epoch: u64,
        input_frames: usize,
        step: usize,
        target: usize,
    ) -> usize {
        let receipt = self.recovery.load(Ordering::Acquire);
        let pending = RecoveryDebt::unpack(receipt).ordinary;
        if pending == 0 || epoch != (receipt & !ROUTE_STATE_MASK) {
            return 0;
        }
        let projected = depth
            .saturating_add(input_frames)
            .min(BUFFER_SAMPLES / CHANNELS);
        let backed = projected.saturating_sub(target).min(depth);
        let reuse = step.min(pending).min(backed);
        if self.spend_recovery_parts(receipt, reuse, 0) {
            if pending - reuse < RECOVERY_MIN_SKIP {
                // The decoder is actively using this small remainder. Let the
                // existing residue wait begin after its final transfer.
                self.recovery_credit.store(0, Ordering::Relaxed);
            }
            reuse
        } else {
            0
        }
    }

    #[cfg(test)]
    pub(crate) fn research_debt_saturated(&self) -> bool {
        self.research_debt_saturated.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(crate) fn measured_frame_ledger(&self) -> ([usize; 3], usize) {
        let pending = RecoveryDebt::unpack(self.recovery.load(Ordering::Acquire)).learned;
        (std::array::from_fn(|i| self.measured_frame_ledger[i].load(Ordering::Relaxed)), pending)
    }

    #[cfg(test)]
    pub(crate) fn disable_learned_repayment_for_test(&self) {
        self.learned_repayment.disabled.store(true, Ordering::Relaxed);
    }

    #[cfg(test)]
    pub(crate) fn playback_clock_for_test(&self) -> (u32, u32) {
        (self.phase.load(Ordering::Relaxed), self.last_playback_rate.load(Ordering::Relaxed))
    }

    #[cfg(test)]
    pub(crate) fn learned_repayment_research_state(&self) -> (u32, usize, usize) {
        let lane = &self.learned_repayment;
        (lane.fraction.load(Ordering::Relaxed), lane.unsettled.load(Ordering::Relaxed),
         lane.retired.load(Ordering::Relaxed))
    }

    #[cfg(test)]
    pub(crate) fn learned_repayment_exhaustion_state(&self) -> (usize, usize) {
        let lane = &self.learned_repayment;
        (lane.exhausted.load(Ordering::Relaxed), lane.exhausted_retired.load(Ordering::Relaxed))
    }

    pub(crate) fn recovery_spliced_frames(&self) -> u64 {
        self.recovery_spliced.load(Ordering::Relaxed)
    }

    // A physical trim/dry timeline may retire its own remaining debt. Whole
    // frames already consumed by this lane are reserved for their own debit.
    fn retire_playout_timeline(&self, receipt: u64, removed: usize) {
        let lane = &self.learned_repayment;
        let route = receipt & !ROUTE_STATE_MASK;
        if !lane.enabled() || !lane.owns_timeline(route) {
            self.spend_recovery(receipt, removed.min(RecoveryDebt::unpack(receipt).total()));
            return;
        }
        let current = self.recovery.load(Ordering::Acquire);
        if current & !ROUTE_STATE_MASK != route {
            lane.clear();
            return;
        }
        lane.fraction.store(0, Ordering::Relaxed);
        lane.authorized.store(false, Ordering::Relaxed);
        let unsettled = lane.unpaid();
        let pending = RecoveryDebt::unpack(current);
        let prior = RecoveryDebt::unpack(receipt);
        let learned = removed.min(pending.learned.min(prior.learned).saturating_sub(unsettled));
        let ordinary = removed.saturating_sub(learned).min(pending.ordinary.min(prior.ordinary));
        self.spend_recovery_parts(current, ordinary, learned);
    }

    fn settle_learned_repayment(&self, receipt: u64) {
        let lane = &self.learned_repayment;
        lane.settle(|frames| {
            if !self.spend_recovery_parts(receipt, 0, frames) {
                return false;
            }
            // A concurrent deposit after this debit cannot inherit an old
            // waveform authorization, even before the next callback.
            if frames == RecoveryDebt::unpack(receipt).learned {
                lane.authorized.store(false, Ordering::Relaxed);
            }
            true
        });
    }

    fn spend_recovery(&self, receipt: u64, frames: usize) -> bool {
        let learned = RecoveryDebt::unpack(receipt).learned.min(frames);
        self.spend_recovery_parts(receipt, frames - learned, learned)
    }

    fn spend_recovery_parts(&self, receipt: u64, ordinary: usize, learned: usize) -> bool {
        if ordinary == 0 && learned == 0 {
            return false;
        }
        let state = self.recovery.load(Ordering::Acquire);
        let same_route = (state ^ receipt) & !ROUTE_STATE_MASK == 0;
        let mut pending = RecoveryDebt::unpack(state);
        if !same_route || pending.ordinary < ordinary || pending.learned < learned {
            return false;
        }
        pending.ordinary -= ordinary;
        pending.learned -= learned;
        // Both paths retry on a later block or callback if the budget
        // changes. The audio thread never spins on a contested allowance.
        self.recovery
            .compare_exchange(
                state,
                pending.pack(state),
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    fn reset_recovery_pacing(&self) {
        self.recovery_credit.store(0, Ordering::Relaxed);
        self.recovery_probe_wait.store(0, Ordering::Relaxed);
    }

    // A short first or resumed sound may end before the reserve fills. Count
    // quiet output frames at the current depth. Additional PCM restarts the
    // wait, and varying device callback lengths keep the same time budget.
    fn reserve_stalled(&self, available: usize, requested: usize, target: usize) -> bool {
        if available == 0 {
            return false;
        }
        let waited = if self.reserve_depth.load(Ordering::Relaxed) == available {
            self.reserve_silence.load(Ordering::Relaxed)
        } else {
            self.reserve_depth.store(available, Ordering::Relaxed);
            0
        };
        if waited >= target {
            // A route change can arrive after the callback applied its reset.
            return !self.reset_pending.load(Ordering::Acquire);
        }
        self.reserve_silence
            .store(waited.saturating_add(requested), Ordering::Relaxed);
        false
    }

    // Adjustable writers can end a silent chunk at the reserve deadline and
    // use the rest of the same device window for the pending sound.
    // A device callback can straddle the arrival of the next 10 ms codec frame.
    // Prime for that phase uncertainty once; subsequent PCM follows the user's
    // steady target. Keep the largest observed demand through startup so an
    // adjustable speaker's final, shorter write uses the same reserve deadline.
    fn prime_frames(&self, target: usize, requested: usize) -> usize {
        if target >= crate::PLAYOUT_TARGET_FRAMES {
            return target;
        }
        let packet = crate::codec::FRAME_SAMPLES / CHANNELS;
        let demand = requested.min(packet);
        let prior = self.reserve_callback.fetch_max(demand, Ordering::Relaxed);
        target.max((packet + demand.max(prior)).min(crate::PLAYOUT_TARGET_FRAMES))
    }

    pub(crate) fn write_frames(&self, queue: &SampleRing, limit: usize, target: usize) -> usize {
        if !self.primed.load(Ordering::Relaxed) {
            let remaining = self
                .prime_frames(target, limit)
                .saturating_sub(self.reserve_silence.load(Ordering::Relaxed));
            if (1..limit).contains(&remaining) {
                let depth = self.reserve_depth.load(Ordering::Relaxed);
                if depth != 0 && queue.nominal_len() / CHANNELS == depth {
                    return remaining;
                }
            }
        }
        limit
    }

    pub(crate) fn render(&self, queue: &SampleRing, output: &mut [i16], target: usize) -> Rendered {
        self.render_with_support::<false>(queue, output, target, |_, _, _, _| {})
    }

    pub(crate) fn render_with_support<const TRACE: bool>(&self, queue: &SampleRing, output: &mut [i16], target: usize, support: impl FnMut(usize, usize, usize, bool)) -> Rendered {
        #[cfg(test)]
        use crate::tests::primary_return_blackout::{observed_playback_path, PlaybackReadPath};
        #[cfg(test)]
        observed_playback_path(PlaybackReadPath::Priming);
        let requested = output.len() / CHANNELS;
        if requested == 0 {
            output.fill(0);
            return Rendered::default();
        }
        let initial_receipt = self.recovery.load(Ordering::Acquire);
        let mut available = queue.nominal_len() / CHANNELS;
        if !self.primed.load(Ordering::Relaxed) {
            let initial_prime = !self.started.load(Ordering::Relaxed);
            let prime = self.prime_frames(target, requested);
            if available < prime && !self.reserve_stalled(available, requested, prime) {
                output.fill(0);
                return Rendered {
                    initial_prime,
                    ..Rendered::default()
                };
            }
            self.reserve_callback.store(0, Ordering::Relaxed);
            self.primed.store(true, Ordering::Relaxed);
            self.started.store(true, Ordering::Relaxed);
            let ordinary_depth = if initial_receipt & BUFFERED_SOURCE == 0 {
                available
            } else {
                target
            };
            self.average_queue.store(ordinary_depth, Ordering::Relaxed);
            self.rate.store(RESAMPLE_UNIT, Ordering::Relaxed);
        }

        // Speed adjustments handle ordinary bursts and device-clock drift. Bound
        // latency separately if a suspended callback lets an exceptional backlog build.
        // A priority edit must never discard a previously safe queue. Only a
        // genuine overrun of the normal physical staging ceiling can trim it.
        let emergency_target = target.max(crate::PLAYOUT_TARGET_FRAMES);
        let ceiling =
            (emergency_target + BACKLOG_HEADROOM).max(requested.saturating_add(emergency_target));
        let dropped = if available > ceiling {
            let dropped = available - ceiling + EMERGENCY_MARGIN;
            queue.discard(dropped * CHANNELS);
            available -= dropped;
            self.phase.store(0, Ordering::Relaxed);
            self.reset_buffered_advances();
            self.retire_playout_timeline(initial_receipt, dropped);
            self.reset_recovery_pacing();
            dropped
        } else {
            0
        };

        let mut phase = self.phase.load(Ordering::Relaxed);
        let receipt = self.recovery.load(Ordering::Acquire);
        let pending = RecoveryDebt::unpack(receipt);
        let debt = pending.total();
        let recovering = pending.active();
        // Discount only the reserve explicitly owed to spike recovery. Extra
        // backlog beyond that amount can still drive ordinary clock correction.
        let drift_queue = if recovering {
            available - debt.min(available.saturating_sub(target))
        } else {
            available
        };
        let recovery_changed =
            self.active_recovery.swap(recovering, Ordering::Relaxed) != recovering;
        let buffered = receipt & BUFFERED_SOURCE != 0;
        let was_buffered = self.was_buffered.swap(buffered, Ordering::Relaxed);
        let preferred = if buffered {
            if !was_buffered {
                self.finish_clock_observation();
            }
            let rate = self.qualified_rate.load(Ordering::Relaxed);
            self.rate.store(rate, Ordering::Relaxed);
            rate
        } else {
            if was_buffered {
                // Normal source admission resumes at its ordinary output target.
                // Let the running device servo observe subsequent FIFO changes.
                self.average_queue.store(target, Ordering::Relaxed);
            } else if recovery_changed || dropped != 0 {
                self.average_queue.store(drift_queue, Ordering::Relaxed);
            }
            if recovery_changed {
                self.rate.store(RESAMPLE_UNIT, Ordering::Relaxed);
            }
            if !recovering && dropped == 0 {
                // Start a fresh interval once the batch uncertainty is smaller
                // than the fixed-point rate's least significant unit.
                let precision =
                    self.clock.batch.load(Ordering::Relaxed) as u64 * u64::from(RESAMPLE_UNIT);
                if precision != 0 && self.clock.requested.load(Ordering::Relaxed) >= precision {
                    self.finish_clock_observation();
                }
                self.clock.observe(queue.ordinary_clock_cursor(), requested);
            } else {
                self.finish_clock_observation();
            }
            self.next_rate(drift_queue, target, requested)
        };
        let rate = fit_rate(preferred, phase, available, requested);
        #[cfg(test)]
        self.last_playback_rate.store(rate, Ordering::Relaxed);
        let uninterrupted = !self.take_buffered_interruption();
        let stable = uninterrupted
            && buffered
            && !recovering
            && dropped == 0
            && available > target.max(requested) + maximum_source_frames(requested) + DEADBAND;
        let lane = &self.learned_repayment;
        let route = receipt & !ROUTE_STATE_MASK;
        let enabled = lane.enabled() && !self.reset_pending.load(Ordering::Acquire);
        let (fraction, retry) = if enabled {
            if lane.route.load(Ordering::Relaxed) != route {
                lane.clear();
            } else if pending.learned == 0 && lane.fraction.load(Ordering::Relaxed) == 0
                && lane.unpaid() == 0
            {
                lane.clear();
            }
            (lane.fraction.load(Ordering::Relaxed), lane.unpaid() != 0)
        } else {
            (0, false)
        };
        let keeps_reader = fraction != 0 || retry;
        if retry {
            self.settle_learned_repayment(receipt);
        }
        // An existing FIR fraction owns the callback even during a pause.
        // Do not have the automatic path discard that history on a mode flip.
        let (automatic, automatic_step, automatic_budget) = if keeps_reader {
            (self.buffered_extra_spent.load(Ordering::Relaxed), 0, 0)
        } else {
            self.buffered_adjustment(buffered, stable, available, requested, target)
        };
        let mut priority = self.priority_advance.load(Ordering::Relaxed);
        if !buffered && priority != 0 && priority.is_multiple_of(RESAMPLE_UNIT) {
            // Ordinary queue control has resumed ownership of this whole-frame depth.
            self.priority_advance.store(0, Ordering::Relaxed);
            priority = 0;
        }
        // A short callback cannot spend reserve still needed by a larger
        // request already observed on the same retained-source episode.
        let old_max = self.priority_callback_max.load(Ordering::Relaxed);
        let callback_max = if buffered { old_max.max(requested) } else { 0 };
        if old_max != callback_max {
            self.priority_callback_max
                .store(callback_max, Ordering::Relaxed);
        }
        let spent = automatic + priority;
        let cap = (BACKLOG_HEADROOM - crate::codec::SLEW_FRAMES) as u32 * RESAMPLE_UNIT;
        let goal = if buffered {
            let desired =
                crate::PLAYOUT_TARGET_FRAMES.saturating_sub(target) as u32 * RESAMPLE_UNIT;
            desired.min(cap.saturating_sub(automatic))
        } else {
            // Complete the fractional return before handing the queue to the normal servo.
            priority - priority % RESAMPLE_UNIT
        };
        let (extra_step, extra_budget, changing_priority) = if priority < goal && stable {
            let floor = target.max(callback_max)
                + maximum_source_frames(callback_max)
                + DEADBAND
                + crate::ring::BUFFERED_SUPPORT_FRAMES;
            let room = available.saturating_sub(floor) as u32 * RESAMPLE_UNIT;
            let budget = (goal - priority).min(room);
            (
                if budget > 0 { PRIORITY_STEP as i32 } else { 0 },
                budget,
                true,
            )
        } else if priority > goal && dropped == 0 {
            // Give back only this edit's advance. A repair allowance belongs to
            // its original owner and any recovery splice wins this callback.
            let limit = ceiling.min(BUFFER_SAMPLES / CHANNELS);
            let room = limit.saturating_sub(available) as u32 * RESAMPLE_UNIT;
            let budget = (priority - goal).min(room);
            (
                if budget > 0 {
                    -(PRIORITY_STEP as i32)
                } else {
                    0
                },
                budget,
                true,
            )
        } else {
            (
                automatic_step as i32,
                automatic_budget.min(cap.saturating_sub(spent)),
                false,
            )
        };
        let attempt = if keeps_reader {
            RecoveryAttempt::Unavailable
        } else {
            self.recovery_skip(queue, receipt, emergency_target, available, requested, phase)
        };
        let skip = match attempt {
            RecoveryAttempt::Skipped(frames) => {
                if enabled {
                    lane.clear();
                }
                Some(frames)
            }
            RecoveryAttempt::ShapeRejected if enabled && pending.ordinary == 0 && pending.learned != 0 => {
                lane.route.store(route, Ordering::Relaxed);
                lane.authorized.store(true, Ordering::Relaxed);
                None
            }
            _ => None,
        };
        let phase_before = phase;
        let competing = pending.ordinary != 0 || extra_step != 0 || !spent.is_multiple_of(RESAMPLE_UNIT);
        let can_advance = enabled && skip.is_none() && !retry && dropped == 0 && uninterrupted
            && pending.learned != 0 && (!competing || fraction != 0)
            && lane.authorized.load(Ordering::Relaxed) && lane.route.load(Ordering::Relaxed) == route
            && self.recovery_epoch() == route && !self.reset_pending.load(Ordering::Acquire);
        let learned_budget = if can_advance {
            let budget = pending.learned as u32 * RESAMPLE_UNIT - fraction;
            if competing {
                // Finish only the fraction this lane already owns. The next
                // callback can hand back an integral position without a jump.
                budget.min(RESAMPLE_UNIT - fraction)
            } else {
                budget
            }
        } else {
            0
        };
        let learned = if learned_budget != 0 {
            let before = queue.read_cursor();
            self.buffered_reader.read_nominal_advance(
                queue, output, &mut phase, rate, LEARNED_REPAYMENT_STEP,
                learned_budget, fraction, emergency_target.saturating_sub(DEADBAND),
            ).map(|(read, spent)| (read, spent, before))
        } else {
            None
        };
        #[cfg(feature = "audio-latency")]
        let (mapping_start, mapping_step, mapping_budget) = if learned.is_some() {
            (fraction, LEARNED_REPAYMENT_STEP as i32, learned_budget)
        } else if keeps_reader {
            (fraction, 0, 0)
        } else {
            (spent, extra_step, extra_budget)
        };
        let read = if let Some(skip) = skip {
            #[cfg(test)]
            observed_playback_path(PlaybackReadPath::RecoverySplice);
            self.recovery_spliced
                .fetch_add(skip as u64, Ordering::Relaxed);
            queue.pop_recovery(output, phase, skip)
        } else if let Some((read, next_fraction, before)) = learned {
            #[cfg(test)]
            observed_playback_path(PlaybackReadPath::Learned);
            let consumed = queue.read_cursor().wrapping_sub(before) / CHANNELS;
            let advance = actual_extra_advance(consumed, phase_before, phase, requested, rate);
            // This path proved full nominal support including the trailing
            // filter margin. A changed route still cannot debit its successor.
            if read.samples == requested * CHANNELS
                && next_fraction.checked_sub(fraction).map(i64::from) == Some(advance)
                && self.recovery_epoch() == route
                && !self.reset_pending.load(Ordering::Acquire)
            {
                lane.book(advance as u32);
                self.settle_learned_repayment(receipt);
            } else if self.recovery_epoch() != route || self.reset_pending.load(Ordering::Acquire) {
                lane.clear();
            } else {
                // A reserved nominal read has full support. Preserve the
                // fractional position if an invariant is ever violated.
                debug_assert!(false, "reserved learned read did not reconcile");
                lane.authorized.store(false, Ordering::Relaxed);
                lane.fraction.store(next_fraction % RESAMPLE_UNIT, Ordering::Relaxed);
            }
            read
        } else if keeps_reader {
            #[cfg(test)]
            observed_playback_path(PlaybackReadPath::PausedFraction);
            // Pausing the advance must not hand a fractional timeline back to
            // the ordinary resampler or rely on a parked source for repayment.
            let before_read = self.recovery.load(Ordering::Acquire);
            let (read, retained) =
                self.buffered_reader.read(queue, output, &mut phase, rate, 0, 0, fraction);
            lane.fraction.store(retained, Ordering::Relaxed);
            if fraction != 0 && retained == 0 {
                // A zero-step read can lose its fraction only at physical
                // exhaustion. Retire only pre-read learned debt of that
                // timeline, with separate accounting from progressive advance.
                lane.authorized.store(false, Ordering::Relaxed);
                if before_read & !ROUTE_STATE_MASK == route && self.recovery_epoch() == route {
                    let invalidated = RecoveryDebt::unpack(before_read).learned.saturating_sub(lane.unpaid());
                    lane.exhausted.fetch_add(invalidated, Ordering::Relaxed);
                    if !retry {
                        self.settle_learned_repayment(before_read);
                    }
                }
            }
            read
        } else {
            if extra_step != 0 || !spent.is_multiple_of(RESAMPLE_UNIT) {
                #[cfg(test)]
                observed_playback_path(PlaybackReadPath::Buffered);
                // Preserve fractional-source quality even if a thin callback
                // has stopped further catch-up.
                let (read, next_spent) = self.buffered_reader.read(
                    queue,
                    output,
                    &mut phase,
                    rate,
                    extra_step,
                    extra_budget,
                    spent,
                );
                if next_spent != spent {
                    let (moving, other, fixed) = if changing_priority {
                        (
                            &self.priority_advance,
                            &self.buffered_extra_spent,
                            automatic,
                        )
                    } else {
                        (&self.buffered_extra_spent, &self.priority_advance, priority)
                    };
                    moving.store(next_spent.saturating_sub(fixed), Ordering::Relaxed);
                    if next_spent < fixed {
                        // Physical exhaustion also cleared the shared fractional position.
                        other.store(next_spent, Ordering::Relaxed);
                    }
                }
                read
            } else {
                #[cfg(test)]
                observed_playback_path(PlaybackReadPath::Ordinary);
                let before = queue.read_cursor();
                let read = queue.pop_resampled_with_support::<TRACE>(output, &mut phase, rate, support);
                if pending.learned != 0 && read.samples == requested * CHANNELS {
                    let advanced = queue.read_cursor().wrapping_sub(before) / CHANNELS;
                    let paid = advanced.saturating_sub(requested).min(pending.learned);
                    if self.spend_recovery_parts(receipt, 0, paid) {
                        #[cfg(test)]
                        self.measured_frame_ledger[2].fetch_add(paid, Ordering::Relaxed);
                    }
                }
                read
            }
        };
        let delivered = read.samples;
        self.phase.store(phase, Ordering::Relaxed);
        let underflow = delivered < requested * CHANNELS;
        let (_untouched, hold_endpoint) = self.smooth(output, delivered, dropped != 0, underflow);
        // A partially filled callback is allowed to recover on the next tick.
        // Only a completely dry read needs to rebuild the playout reserve.
        if delivered == 0 {
            self.reserve_depth.store(0, Ordering::Relaxed);
            self.primed.store(false, Ordering::Relaxed);
            self.clock.clear();
            self.qualified_rate.store(RESAMPLE_UNIT, Ordering::Relaxed);
            self.was_buffered.store(false, Ordering::Relaxed);
            self.reset_buffered_advances();
            // Once this reserve is gone there is no old delay for a resumed
            // stream to remove. A newer route's budget is left untouched.
            self.retire_playout_timeline(receipt, debt);
            self.reset_recovery_pacing();
        }
        Rendered {
            samples: delivered,
            dropped_frames: dropped,
            underrun: underflow,
            initial_prime: false,
            hold_endpoint,
            #[cfg(feature = "audio-latency")]
            source: if skip.is_some() {
                let suffix = _untouched.start.max(RECOVERY_WINDOW).._untouched.end;
                FrameMapping::from_read(&read, phase_before, RESAMPLE_UNIT, suffix)
            } else {
                FrameMapping::from_read(&read, phase_before, rate, _untouched).map(
                    |mut mapping| {
                        mapping.extra_start = mapping_start;
                        mapping.extra_step = mapping_step;
                        mapping.extra_budget = mapping_budget;
                        mapping
                    },
                )
            },
        }
    }

    fn recovery_skip(
        &self,
        queue: &SampleRing,
        receipt: u64,
        target: usize,
        available: usize,
        requested: usize,
        phase: u32,
    ) -> RecoveryAttempt {
        let pending = RecoveryDebt::unpack(receipt);
        let debt = pending.total();
        if debt == 0 {
            self.reset_recovery_pacing();
            return RecoveryAttempt::Unavailable;
        }
        let unit = RESAMPLE_UNIT as usize;
        let credit = (self.recovery_credit.load(Ordering::Relaxed)
            + available.min(requested) * MAX_CORRECTION as usize)
            .min(RECOVERY_MAX_SKIP * unit);
        self.recovery_credit.store(credit, Ordering::Relaxed);
        // Sub-splice residue no longer needs action once the queue has caught
        // up with its normal target. Wait for ongoing decoder changes to add up.
        if debt < RECOVERY_MIN_SKIP
            && available <= target + DEADBAND
            && credit >= 4 * RECOVERY_MIN_SKIP * unit
        {
            self.spend_recovery_parts(receipt, pending.ordinary, 0);
            return RecoveryAttempt::Unavailable;
        }
        let wait = self
            .recovery_probe_wait
            .load(Ordering::Relaxed)
            .saturating_sub(requested);
        self.recovery_probe_wait.store(wait, Ordering::Relaxed);
        if wait != 0 || requested < FRAMES_PER_MS {
            return RecoveryAttempt::Unavailable;
        }
        let reserve = target.saturating_sub(DEADBAND);
        let room = available.saturating_sub(requested.max(RECOVERY_WINDOW) + reserve + 1);
        let limit = debt.min(room).min(credit / unit);
        if limit < RECOVERY_MIN_SKIP {
            return RecoveryAttempt::Unavailable;
        }
        let attempt = queue.probe_recovery_skip(limit, requested.min(RECOVERY_WINDOW), phase);
        let RecoveryAttempt::Skipped(skip) = attempt else {
            self.recovery_probe_wait
                .store(RECOVERY_PROBE_INTERVAL, Ordering::Relaxed);
            return attempt;
        };
        if !self.spend_recovery(receipt, skip) {
            return RecoveryAttempt::Unavailable;
        }
        #[cfg(test)]
        self.measured_frame_ledger[1].fetch_add(pending.learned.min(skip), Ordering::Relaxed);
        self.recovery_credit
            .store(credit - skip * unit, Ordering::Relaxed);
        RecoveryAttempt::Skipped(skip)
    }

    // Earn a small advance only from persistent, fully supplied callbacks.
    // A new episode can earn more after the decoder returns to its target.
    fn buffered_adjustment(
        &self,
        buffered: bool,
        stable: bool,
        available: usize,
        requested: usize,
        target: usize,
    ) -> (u32, u32, u32) {
        let spent = self.buffered_extra_spent.load(Ordering::Relaxed);
        if spent >= 2 * BUFFERED_EXTRA_BUDGET {
            if let Some(adjustment) =
                self.buffered_probe(stable, available, requested, target, spent)
            {
                return adjustment;
            }
        }
        let previous = self.buffered_surplus_frames.load(Ordering::Relaxed);
        let wait = SAMPLE_RATE as usize * 2;
        let renew = SAMPLE_RATE as usize * 45;
        let elapsed = if stable && spent < 2 * BUFFERED_EXTRA_BUDGET {
            previous.saturating_add(requested).min(renew + wait)
        } else {
            0
        };
        if elapsed != previous {
            self.buffered_surplus_frames
                .store(elapsed, Ordering::Relaxed);
        }
        let (qualify, budget) = if spent < BUFFERED_EXTRA_BUDGET {
            (wait, BUFFERED_EXTRA_BUDGET)
        } else {
            (renew, 2 * BUFFERED_EXTRA_BUDGET)
        };
        if elapsed > qualify && spent < budget {
            let step = (BUFFERED_EXTRA_STEP as usize * (elapsed - qualify).min(wait) / wait) as u32;
            return (spent, step, budget - spent);
        }
        let fraction = spent % RESAMPLE_UNIT;
        if fraction != 0 && available > maximum_source_frames(requested) + 1 {
            // Finish the partial source frame so a unity-rate device can return
            // to exact samples even if there is no subsequent burst.
            return (spent, BUFFERED_EXTRA_STEP, RESAMPLE_UNIT - fraction);
        }
        if !buffered && spent != 0 && fraction == 0 {
            self.clear_buffered_extra();
        }
        (spent, 0, 0)
    }

    // Beyond the fixed allowance, use only surplus observed throughout a clean
    // window. The first observation bounds this route's lifetime allowance;
    // subsequent windows can lower that bound, never raise it. Played frames
    // remain staging advance, not reserve available to pay for a decoder wait.
    fn buffered_probe(
        &self,
        stable: bool,
        available: usize,
        requested: usize,
        target: usize,
        spent: u32,
    ) -> Option<(u32, u32, u32)> {
        let unit = RESAMPLE_UNIT as usize;
        if !self.buffered_probe_ready.swap(true, Ordering::Relaxed) {
            self.buffered_surplus_frames.store(0, Ordering::Relaxed);
            self.buffered_probe_goal
                .store(spent as usize, Ordering::Relaxed);
        }
        let callback = self
            .buffered_probe_callback
            .load(Ordering::Relaxed)
            .max(requested);
        self.buffered_probe_callback
            .store(callback, Ordering::Relaxed);
        let floor = target
            .max(callback)
            .saturating_add(maximum_source_frames(callback))
            .saturating_add(DEADBAND)
            .saturating_add(crate::ring::BUFFERED_SUPPORT_FRAMES);
        let room = available.saturating_sub(floor);
        let previous = self.buffered_surplus_frames.load(Ordering::Relaxed);
        let stopped = self.buffered_probe_stopped.load(Ordering::Relaxed);
        if !stable || room == 0 {
            if !stopped || previous != 0 {
                let risks = self.buffered_probe_risks.load(Ordering::Relaxed);
                self.buffered_probe_risks
                    .store(risks.saturating_add(1).min(3), Ordering::Relaxed);
            }
            self.buffered_probe_stopped.store(true, Ordering::Relaxed);
            self.buffered_surplus_frames.store(0, Ordering::Relaxed);
            self.buffered_probe_minimum
                .store(usize::MAX, Ordering::Relaxed);
            self.buffered_probe_goal
                .store((spent as usize).div_ceil(unit) * unit, Ordering::Relaxed);
            return None;
        }
        let risks = self.buffered_probe_risks.load(Ordering::Relaxed);
        let renew = if stopped {
            SAMPLE_RATE as usize * 120 * (1usize << risks.saturating_sub(1).min(2))
        } else {
            SAMPLE_RATE as usize * 45
        };
        let ramp = SAMPLE_RATE as usize * 2;
        let elapsed = previous.saturating_add(requested).min(renew);
        self.buffered_surplus_frames
            .store(elapsed, Ordering::Relaxed);
        let minimum = self
            .buffered_probe_minimum
            .load(Ordering::Relaxed)
            .min(room);
        self.buffered_probe_minimum
            .store(minimum, Ordering::Relaxed);
        if stopped && elapsed < renew {
            let fraction = spent % RESAMPLE_UNIT;
            // Only finish the already-spent fractional frame while observing.
            return Some(
                if fraction != 0 && available > maximum_source_frames(requested) + 1 {
                    (spent, BUFFERED_EXTRA_STEP, RESAMPLE_UNIT - fraction)
                } else {
                    (spent, 0, 0)
                },
            );
        }
        if stopped {
            self.buffered_probe_stopped.store(false, Ordering::Relaxed);
        }
        let goal = self.buffered_probe_goal.load(Ordering::Relaxed);
        if spent as usize >= goal && elapsed >= renew {
            let limit = self
                .buffered_probe_limit
                .load(Ordering::Relaxed)
                .min((spent as usize).saturating_add(minimum.saturating_mul(unit)))
                // Keep the largest block and its possible hold expansion below the staging ceiling.
                .min(BACKLOG_HEADROOM.saturating_sub(crate::codec::SLEW_FRAMES) * unit);
            self.buffered_probe_limit.store(limit, Ordering::Relaxed);
            let next = (spent as usize)
                .saturating_add(
                    (if risks == 0 {
                        FRAMES_PER_MS
                    } else {
                        FRAMES_PER_MS / 2
                    }) * unit,
                )
                .min(limit);
            self.buffered_probe_goal.store(next, Ordering::Relaxed);
            self.buffered_probe_minimum
                .store(usize::MAX, Ordering::Relaxed);
            self.buffered_surplus_frames.store(0, Ordering::Relaxed);
            return Some((spent, 0, 0));
        }
        if (spent as usize) < goal {
            let step = (BUFFERED_EXTRA_STEP as usize * elapsed.min(ramp) / ramp) as u32;
            let budget = (goal - spent as usize).min(room * unit) as u32;
            return Some((spent, step, budget));
        }
        Some((spent, 0, 0))
    }

    fn reset_buffered_advances(&self) {
        self.priority_advance.store(0, Ordering::Relaxed);
        self.priority_callback_max.store(0, Ordering::Relaxed);
        self.clear_buffered_extra();
    }

    fn clear_buffered_extra(&self) {
        self.buffered_probe_ready.store(false, Ordering::Relaxed);
        self.buffered_probe_stopped.store(false, Ordering::Relaxed);
        self.buffered_probe_risks.store(0, Ordering::Relaxed);
        self.buffered_probe_minimum
            .store(usize::MAX, Ordering::Relaxed);
        self.buffered_probe_limit
            .store(usize::MAX, Ordering::Relaxed);
        self.buffered_probe_goal.store(0, Ordering::Relaxed);
        self.buffered_probe_callback.store(0, Ordering::Relaxed);
        self.buffered_reader.invalidate_history();
        self.buffered_surplus_frames.store(0, Ordering::Relaxed);
        self.buffered_extra_spent.store(0, Ordering::Relaxed);
    }

    fn finish_clock_observation(&self) {
        if self.clock.requested.load(Ordering::Relaxed) != 0 {
            let previous = self.qualified_rate.load(Ordering::Relaxed);
            let rate = self
                .clock
                .qualify(self.rate.load(Ordering::Relaxed), previous);
            self.qualified_rate.store(rate, Ordering::Relaxed);
            self.clock.clear();
        }
    }

    fn next_rate(&self, available: usize, target: usize, requested: usize) -> u32 {
        let previous = self.average_queue.load(Ordering::Relaxed);
        let average = (15 * previous + available + 8) / 16;
        self.average_queue.store(average, Ordering::Relaxed);

        // Keep the clock servo's neutral band proportional to the selected
        // queue. A fixed 5 ms band spans half of a one-packet target and
        // leaves formerly protected audio parked on its far edge.
        let band = (target / 4).min(DEADBAND);
        let low = target.saturating_sub(band).max(requested);
        let high = (target + band).max(low);
        let correction = |excess: usize| {
            (excess.min(FRAMES_PER_MS * 10) as u32 * MAX_CORRECTION) / (FRAMES_PER_MS * 10) as u32
        };
        let desired = if average > high {
            RESAMPLE_UNIT + correction(average - high)
        } else {
            RESAMPLE_UNIT - correction(low.saturating_sub(average))
        };
        let previous = self.rate.load(Ordering::Relaxed);
        let rate = desired.clamp(previous - RATE_SLEW, previous + RATE_SLEW);
        self.rate.store(rate, Ordering::Relaxed);
        rate
    }

    pub(crate) fn first_device_callback_pending(&self) -> bool {
        self.last_callback_generation.load(Ordering::Acquire) != self.device_generation()
    }

    pub(crate) fn device_callback_frames(&self) -> usize {
        self.device_callback_frames.load(Ordering::Relaxed)
    }

    pub(crate) fn stable_callback(&self) -> Option<(u64, usize)> {
        let state = self.device_state.load(Ordering::Acquire);
        if state & DEVICE_PLAYING == 0 {
            return None;
        }
        let run = self.callback_size_run.load(Ordering::Acquire);
        (run & 1 != 0 && self.device_state.load(Ordering::Acquire) == state)
            .then_some((state & !DEVICE_PLAYING, run >> 1))
    }

    pub(crate) fn playing_route(&self) -> Option<u64> {
        let recovery = self.recovery.load(Ordering::Acquire);
        (!RecoveryDebt::unpack(recovery).active()
            && !self.reset_pending.load(Ordering::Acquire)
            && self.device_state.load(Ordering::Acquire) & DEVICE_PLAYING != 0)
            .then_some(recovery & !ROUTE_STATE_MASK)
    }

    /// A short callback temporarily clears the playing flag without replacing
    /// the device. The worker may still publish a previously parked original.
    pub(crate) fn demand_output_receipt(&self) -> Option<DemandOutputReceipt> {
        let device = self.device_state.load(Ordering::Acquire);
        let recovery = self.recovery.load(Ordering::Acquire);
        (self.device_state.load(Ordering::Acquire) == device
            && self.recovery.load(Ordering::Acquire) == recovery
            && !self.reset_pending.load(Ordering::Acquire))
            .then_some(DemandOutputReceipt {
                route: recovery & !ROUTE_STATE_MASK,
                device: device & !DEVICE_PLAYING,
                playing_with_debt: device & DEVICE_PLAYING != 0 && RecoveryDebt::unpack(recovery).active(),
            })
    }

    pub(crate) fn accepts_demand_publication(&self, route: u64) -> bool {
        !self.reset_pending.load(Ordering::Acquire) && self.recovery_epoch() == route
    }

    pub(crate) fn active_debt_route(&self) -> Option<u64> {
        let receipt = self.demand_output_receipt()?;
        receipt.playing_with_debt.then_some(receipt.route)
    }

    pub(crate) fn demand_route(&self, condition: crate::codec::DemandCondition, device: u64) -> Option<u64> {
        match condition {
            crate::codec::DemandCondition::RecoveryDebt => self.active_debt_route(),
            crate::codec::DemandCondition::StableCallback { device: observed, frames }
                if observed == device && self.stable_callback() == Some((device, frames)) => self.playing_route(),
            crate::codec::DemandCondition::StableCallback { .. } => None,
        }
    }

    pub(crate) fn device_generation(&self) -> u64 {
        self.device_state.load(Ordering::Acquire) & !DEVICE_PLAYING
    }

    pub(crate) fn interrupt_device_buffer(&self) {
        self.interrupt_buffered_qualification();
        // An overlapping owner can still publish its endpoint after this
        // callback emits silence. Its older generation stays ineligible.
        let _ = self
            .device_state
            .try_update(Ordering::AcqRel, Ordering::Acquire, |state| {
                Some((state & !DEVICE_PLAYING).wrapping_add(2))
            });
    }

    pub(crate) fn stop_device_buffer(&self) {
        self.callback_size_run.store(0, Ordering::Release);
        self.device_state
            .fetch_and(!DEVICE_PLAYING, Ordering::Release);
        self.clear_device_tail();
    }

    pub(crate) fn clear_device_tail(&self) {
        for channel in &self.device_tail {
            channel.store(0, Ordering::Relaxed);
        }
    }

    // A full callback can end near a loud peak before the next read goes
    // completely dry. Only the actual post-gain output can anchor its release.
    pub(crate) fn finish_device_buffer(
        &self,
        samples: &mut [i16],
        rendered: &Rendered,
        generation: u64,
    ) {
        let frames = samples.as_chunks_mut::<CHANNELS>().0;
        if frames.is_empty() {
            return;
        }
        // Only the callback that owns this generation can publish playable reserve.
        let playing = generation | DEVICE_PLAYING;
        let device = self.device_state.load(Ordering::Relaxed);
        let full = rendered.samples / CHANNELS == frames.len();
        if device == generation || device == playing {
            if self.last_callback_generation.load(Ordering::Relaxed) != generation {
                self.last_callback_generation.store(generation, Ordering::Release);
            }
            // Only the guarded physical output owner writes this run. A new
            // generation starts fresh even if its first request has the old size.
            let old = self.callback_size_run.load(Ordering::Relaxed);
            let next = if full {
                let confirmed = device == playing && old >> 1 == frames.len();
                (frames.len() << 1) | usize::from(confirmed)
            } else {
                0
            };
            if old != next {
                self.callback_size_run.store(next, Ordering::Release);
            }
        }
        if (full && device == generation) || device == playing {
            // Ignore dry opening requests. A larger request on an active
            // route is meaningful even if that callback was short.
            self.device_callback_frames.fetch_max(
                frames.len().min(BUFFER_SAMPLES / CHANNELS + 1),
                Ordering::Relaxed,
            );
        }
        let (from, to) = if full {
            (generation, playing)
        } else {
            (playing, generation)
        };
        if device == from {
            let _ =
                self.device_state
                    .compare_exchange(from, to, Ordering::Release, Ordering::Relaxed);
        }
        if rendered.underrun && rendered.samples == 0 {
            let n = frames.len().min(FRAMES_PER_MS / 2) as i32;
            let previous: [_; CHANNELS] =
                std::array::from_fn(|channel| self.device_tail[channel].swap(0, Ordering::Relaxed));
            if previous == [0; CHANNELS]
                || self.tail_generation.load(Ordering::Relaxed) != generation
            {
                return;
            }
            for (i, frame) in frames[..n as usize].iter_mut().enumerate() {
                let remaining = n - i as i32 - 1;
                let weight = remaining * remaining * (3 * n - 2 * remaining);
                for (out, endpoint) in frame.iter_mut().zip(previous) {
                    *out = (i32::from(endpoint) * weight / n.pow(3)) as i16;
                }
            }
            if self.reset_pending.load(Ordering::Acquire) || self.device_generation() != generation
            {
                frames[..n as usize].fill([0; CHANNELS]);
            }
            return;
        }

        if rendered.hold_endpoint {
            // Gain and limiting have already been applied to the real frames.
            // Repeat the actual speaker endpoint only across the tiny missing tail.
            let (real, pad) = frames.split_at_mut(rendered.samples / CHANNELS);
            pad.fill(real[real.len() - 1]);
            if self.reset_pending.load(Ordering::Acquire) || self.device_generation() != generation
            {
                pad.fill([0; CHANNELS]);
                self.clear_device_tail();
                return;
            }
        } else if rendered.samples / CHANNELS != frames.len() {
            self.clear_device_tail();
            return;
        }
        if frames.len() < ENDPOINT_HISTORY {
            self.clear_device_tail();
            return;
        }
        self.tail_generation.store(generation, Ordering::Relaxed);
        let recent = &frames[frames.len() - ENDPOINT_HISTORY..];
        for (channel, saved) in self.device_tail.iter().enumerate() {
            let endpoint = recent[ENDPOINT_HISTORY - 1][channel];
            let sustained = endpoint != 0 && sustained_endpoint(recent, channel);
            saved.store(if sustained { endpoint } else { 0 }, Ordering::Relaxed);
        }
    }

    fn smooth(
        &self,
        output: &mut [i16],
        delivered: usize,
        dropped: bool,
        underflow: bool,
    ) -> (Range<usize>, bool) {
        let recovering = self.faded_out.swap(underflow, Ordering::Relaxed);
        let smoothing = (2 * FRAMES_PER_MS * CHANNELS).min(delivered);
        let frames = (smoothing / CHANNELS) as i32;
        let mut blend_head = dropped || recovering;
        if blend_head && delivered >= CHANNELS {
            let tail: [i16; CHANNELS] =
                std::array::from_fn(|channel| self.tail[channel].load(Ordering::Relaxed));
            // A partial callback can hold a steady endpoint for up to two
            // frames. Continue a matching waveform without a second fade.
            let continuous = if tail == [0; CHANNELS] {
                // Two silent stereo frames continue zero level and slope.
                // Any attack after them is already part of the source.
                output[..delivered].starts_with(&[0; 2 * CHANNELS])
            } else {
                self.tail_generation.load(Ordering::Relaxed) == self.device_generation()
                    && tail.iter().zip(&output[..CHANNELS]).all(|(&last, &next)| {
                        i32::from(last).abs_diff(i32::from(next))
                            <= (i32::from(last).unsigned_abs() / 8).min(512)
                    })
            };
            blend_head = dropped || !continuous;
            if blend_head {
                for (index, frame) in output[..smoothing]
                    .as_chunks_mut::<CHANNELS>()
                    .0
                    .iter_mut()
                    .enumerate()
                {
                    let gain = index as i32;
                    for (sample, previous) in frame.iter_mut().zip(tail) {
                        *sample = ((i32::from(previous) * (frames - gain)
                            + i32::from(*sample) * gain)
                            / frames) as i16;
                    }
                }
            }
        }
        let real = output[..delivered].as_chunks::<CHANNELS>().0;
        let missing = output.len() / CHANNELS - real.len();
        let hold_endpoint = underflow
            && (1..=2).contains(&missing)
            && real.len() >= ENDPOINT_HISTORY
            && real[real.len() - 1] != [0; CHANNELS]
            && (0..CHANNELS)
                .all(|channel| sustained_endpoint(&real[real.len() - ENDPOINT_HISTORY..], channel));
        let fade_tail =
            underflow && !hold_endpoint && !output[..delivered].ends_with(&[0; 2 * CHANNELS]);
        if fade_tail {
            for (index, frame) in output[delivered - smoothing..delivered]
                .as_chunks_mut::<CHANNELS>()
                .0
                .iter_mut()
                .enumerate()
            {
                for sample in frame {
                    *sample = (i32::from(*sample) * (frames - index as i32 - 1) / frames) as i16;
                }
            }
        }
        output[delivered..].fill(0);
        let tail = if fade_tail {
            &[0; CHANNELS]
        } else {
            &output[delivered - CHANNELS..delivered]
        };
        for (stored, sample) in self.tail.iter().zip(tail) {
            stored.store(*sample, Ordering::Relaxed);
        }

        // Only ordinary resampled frames outside these blends can witness
        // the presentation time of their tagged source.
        let start = if blend_head { smoothing } else { 0 };
        let end = if fade_tail {
            delivered - smoothing
        } else {
            delivered
        };
        #[cfg(test)]
        crate::tests::primary_return_blackout::observed_playback_smoothing(
            usize::from(blend_head)..(delivered / CHANNELS).saturating_sub(usize::from(fade_tail)),
            start / CHANNELS..end / CHANNELS,
        );
        (start / CHANNELS..end / CHANNELS, hold_endpoint)
    }
}

fn sustained_endpoint(recent: &[[i16; CHANNELS]], channel: usize) -> bool {
    let endpoint = i32::from(recent[ENDPOINT_HISTORY - 1][channel]);
    let tolerance = endpoint.unsigned_abs() / 4;
    recent
        .iter()
        .all(|frame| i32::from(frame[channel]).abs_diff(endpoint) <= tolerance)
}

/// Count output frames the ordinary FIFO would supply at the already selected rate.
/// Additional fractional advancement stops at its budget, exactly as in BufferedReader.
pub(crate) fn first_unfunded_output(
    nominal_frames: usize,
    requested: usize,
    phase: u32,
    rate: u32,
    extra_step: i32,
    extra_budget: u32,
) -> usize {
    let end = nominal_frames as u128 * u128::from(RESAMPLE_UNIT);
    if requested == 0 || u128::from(phase) >= end {
        return 0;
    }
    if extra_step == 0 || extra_budget == 0 {
        return (end - u128::from(phase))
            .div_ceil(u128::from(rate))
            .min(requested as u128) as usize;
    }
    let covers = |i: usize| {
        let i = i as u128;
        let ordinary = u128::from(phase) + i * u128::from(rate);
        let correction = (i * u128::from(extra_step.unsigned_abs())).min(u128::from(extra_budget));
        let position = if extra_step < 0 {
            ordinary.saturating_sub(correction)
        } else {
            ordinary + correction
        };
        position < end
    };
    if covers(requested - 1) {
        return requested;
    }
    let mut first = 0;
    let mut last = requested - 1;
    while first < last {
        let middle = first + (last - first) / 2;
        if covers(middle) {
            first = middle + 1;
        } else {
            last = middle;
        }
    }
    first
}

fn fit_rate(preferred: u32, phase: u32, available: usize, requested: usize) -> u32 {
    if requested < 2 {
        return preferred;
    }
    let last = (available as u64 * u64::from(RESAMPLE_UNIT)).saturating_sub(u64::from(phase) + 1);
    let fitting = last / (requested as u64 - 1);
    preferred.min(
        fitting
            .max(u64::from(THIN_MIN_RATE))
            .min(u64::from(u32::MAX)) as u32,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn learned_debt_survives_small_forgiveness_and_route_generation() {
        let queue = SampleRing::playback(BUFFER_SAMPLES);
        let playout = Playout::new();
        let route = playout.recovery_epoch();
        assert!(playout.add_split_recovery_frames_for(route, 72, 48));
        let receipt = playout.recovery.load(Ordering::Acquire);
        playout.recovery_credit.store(4 * RECOVERY_MIN_SKIP * RESAMPLE_UNIT as usize, Ordering::Relaxed);
        assert_eq!(
            playout.recovery_skip(&queue, receipt, TARGET, TARGET, 192, 0),
            RecoveryAttempt::Unavailable,
        );
        let pending = RecoveryDebt::unpack(playout.recovery.load(Ordering::Acquire));
        assert_eq!((pending.ordinary, pending.learned), (0, 48));
        assert!(!pending.active());
        assert_eq!(playout.reuse_recovery_for_hold(TARGET + 128, route, 480, 6, TARGET), 0);
        playout.request_reset();
        assert_eq!(playout.recovery_frames(), 0);
        assert_ne!(playout.recovery_epoch(), route);
        assert!(!playout.add_split_recovery_frames_for(route, 6, 6));
        assert!(!playout.spend_recovery_parts(receipt, 0, 6));
    }

    #[test]
    fn learned_debt_credits_actual_regular_resampling_advance_once() {
        let queue = SampleRing::playback(BUFFER_SAMPLES);
        let playout = Playout::new();
        let mut output = [0; 192 * CHANNELS];
        feed(&queue, TARGET + 480, 0);
        let _ = playout.render(&queue, &mut output, TARGET);
        feed(&queue, 480, TARGET + 480);
        let route = playout.recovery_epoch();
        assert!(playout.add_split_recovery_frames_for(route, 48, 48));
        playout.average_queue.store(TARGET + 480, Ordering::Relaxed);
        playout.rate.store(RESAMPLE_UNIT + MAX_CORRECTION / 2, Ordering::Relaxed);
        let before = queue.read_cursor();
        let rendered = playout.render(&queue, &mut output, TARGET);
        assert_eq!(rendered.samples, output.len());
        let physical_growth = (queue.read_cursor() - before) / CHANNELS - output.len() / CHANNELS;
        assert!(physical_growth > 0);
        assert_eq!(playout.recovery_frames(), 48 - physical_growth);
        assert_eq!(playout.recovery_spliced_frames(), 0);
    }

    const TARGET: usize = 20 * FRAMES_PER_MS;
    const CALLBACK: usize = 120;

    #[test]
    fn a_dry_first_callback_opens_only_its_own_speaker_generation() {
        let speaker = Playout::new();
        let initial = speaker.device_generation();
        let mut output = [0; 16];
        assert!(speaker.first_device_callback_pending());
        speaker.finish_device_buffer(&mut output, &Rendered::default(), initial);
        assert!(!speaker.first_device_callback_pending());
        assert_eq!(speaker.device_callback_frames(), 0);
        speaker.interrupt_device_buffer();
        let replacement = speaker.device_generation();
        speaker.finish_device_buffer(&mut output, &Rendered::default(), initial);
        assert!(speaker.first_device_callback_pending());
        speaker.finish_device_buffer(&mut output, &Rendered::default(), replacement);
        assert!(!speaker.first_device_callback_pending());
    }

    #[test]
    fn peer_replacement_discards_a_selected_original_from_sinc_history() {
        use crate::codec::{FRAME_SAMPLES, StandbyOutput};
        use crate::{Config, Mode, PairingKey, Peer, Session};

        let old_frame = [14_000, -9_000];
        let fallback = [-3_000, 4_000];
        let new_frame = [-720, 345];
        for new_audio_ready in [true, false] {
            let addr = "127.0.0.1:0".parse().unwrap();
            let session = Session::start(Config {
                bind: addr,
                mode: Mode::Host,
                key: PairingKey::generate().unwrap(),
            })
            .unwrap();
            session.shutdown();
            let shared = &session.inner;
            shared.stopped.store(false, Ordering::Release);
            shared.set_peer(Some(Peer { addr, epoch: [1; 16] }));

            let mut primer = [0; crate::PLAYOUT_TARGET_FRAMES * CHANNELS];
            assert_eq!(shared.enqueue_playback(&primer), primer.len());
            assert_eq!(session.pull_playback(&mut primer), primer.len());
            assert_eq!(shared.playback.len(), 0);
            let route = shared.playout.playing_route().unwrap();
            let ticket = shared
                .standby_arm(route, &fallback.repeat(FRAME_SAMPLES / CHANNELS))
                .unwrap();
            let original = old_frame.repeat(FRAME_SAMPLES / CHANNELS);
            assert!(shared.standby_offer(ticket, &original, None));

            // Resume at a fractional source advance. This forces this real device
            // callback through the windowed-sinc reader at the source boundary.
            let playout = &shared.playout;
            playout.set_buffered_source(route, true);
            playout.phase.store(RESAMPLE_UNIT / 2, Ordering::Relaxed);
            playout
                .buffered_extra_spent
                .store(RESAMPLE_UNIT / 2, Ordering::Relaxed);
            let mut old_output = [0; FRAME_SAMPLES];
            let boundary = session
                .consume_playback_with(&mut old_output, true, |rendered, observed| {
                    assert!(observed && shared.playback_reading.load(Ordering::Acquire));
                    assert_eq!(rendered.samples, FRAME_SAMPLES);
                    let boundary = shared.playback.read_cursor();
                    assert_eq!(boundary, shared.playback.write_cursor());
                    assert_eq!(
                        playout.buffered_reader.retained_frame_at(boundary),
                        Some(old_frame)
                    );

                    // Interleave the real link replacement after rendering, while
                    // the previous callback still owns the sole-reader guard.
                    shared.set_peer(Some(Peer { addr, epoch: [2; 16] }));
                    assert_ne!(route, playout.recovery_epoch());
                    if new_audio_ready {
                        let next = new_frame.repeat(crate::PLAYOUT_TARGET_FRAMES);
                        assert_eq!(shared.enqueue_playback(&next), next.len());
                    }
                    boundary
                })
                .unwrap();
            assert_eq!(old_output.as_slice(), original.as_slice());

            // The old and new timelines meet at precisely the same ring cursor.
            // A zero-frame callback applies the pending reset without overwriting
            // the history: removing its invalidation makes this check fail.
            assert_eq!(session.pull_playback(&mut []), 0);
            assert_eq!(shared.playback.read_cursor(), boundary);
            assert_eq!(playout.buffered_reader.retained_frame_at(boundary), None);
            let mut next = [999; 120 * CHANNELS];
            if new_audio_ready {
                assert_eq!(session.pull_playback(&mut next), next.len());
                assert_eq!(next.as_slice(), new_frame.repeat(120).as_slice());
            } else {
                assert_eq!(session.pull_playback(&mut next), 0);
                assert!(next.iter().all(|&sample| sample == 0));
            }
            shared.stopped.store(true, Ordering::Release);
        }
    }

    #[test]
    fn stable_callback_source_uses_two_pulls_only_within_one_codec_frame() {
        for (width, first_sufficient) in [
            (96, 192), (192, 382), (239, 475), (240, 477),
            (241, 231), (479, 459), (480, 460),
        ] {
            assert!(needs_stable_callback_source(first_sufficient - 1, width));
            assert!(!needs_stable_callback_source(first_sufficient, width));
        }
        assert!(!needs_stable_callback_source(0, 0));
        assert!(!needs_stable_callback_source(0, 481));
        assert!(!needs_stable_callback_source(500, 480));
    }

    #[test]
    fn paired_callback_reserve_covers_a_fast_first_read_and_a_thin_second_read() {
        assert_eq!(paired_callback_reserve(0), 0);
        assert_eq!(paired_callback_reserve(480), 953);
        for frames in [1, 2, 47, 120, 191, 480, 950] {
            let reserve = paired_callback_reserve(frames);
            let fastest = RESAMPLE_UNIT + MAX_CORRECTION + PRIORITY_STEP;
            for mut phase in [0, 1, RESAMPLE_UNIT / 2, RESAMPLE_UNIT - 1] {
                let queue = SampleRing::new(BUFFER_SAMPLES);
                let source = vec![321; reserve * CHANNELS];
                let mut pcm = vec![0; frames * CHANNELS];
                assert_eq!(queue.push(&source), source.len());
                assert_eq!(queue.pop_resampled(&mut pcm, &mut phase, fastest).samples, pcm.len());
                let rate = fit_rate(RESAMPLE_UNIT + MAX_CORRECTION, phase, queue.len() / CHANNELS, frames);
                assert_eq!(queue.pop_resampled(&mut pcm, &mut phase, rate).samples, pcm.len());
                assert!(pcm.iter().all(|&sample| sample == 321));
            }
        }
    }

    #[test]
    fn equal_clocks_do_not_freeze_a_preexisting_queue_correction() {
        let queue = SampleRing::new(BUFFER_SAMPLES);
        let playout = Playout::new();
        let mut output = [0; 192 * CHANNELS];
        feed(&queue, 1_800, 0);
        for _ in 0..50 {
            assert_eq!(
                playout.render(&queue, &mut output, TARGET).samples,
                output.len()
            );
            feed(&queue, 192, 0);
        }
        assert!(playout.rate.load(Ordering::Relaxed) > RESAMPLE_UNIT);
        let epoch = playout.recovery_epoch();
        playout.set_buffered_source(epoch, true);
        for _ in 0..100 {
            assert_eq!(
                playout.render(&queue, &mut output, TARGET).samples,
                output.len()
            );
            assert_eq!(playout.rate.load(Ordering::Relaxed), RESAMPLE_UNIT);
            feed(&queue, 192, 0);
        }
        // Normal decoder handoff occurs once the projected FIFO is at target.
        while queue.len() / CHANNELS > TARGET {
            let frames = (queue.len() / CHANNELS - TARGET).min(192);
            playout.render(&queue, &mut output[..frames * CHANNELS], TARGET);
        }
        playout.set_buffered_source(epoch, false);
        for _ in 0..100 {
            assert_eq!(
                playout.render(&queue, &mut output, TARGET).samples,
                output.len()
            );
            assert_eq!(playout.rate.load(Ordering::Relaxed), RESAMPLE_UNIT);
            feed(&queue, 192, 0);
        }
    }

    #[test]
    fn distributed_release_of_old_source_is_not_adopted_as_device_skew() {
        let queue = SampleRing::new(BUFFER_SAMPLES);
        let playout = Playout::new();
        let mut output = [0; CALLBACK * CHANNELS];
        feed(&queue, TARGET + DEADBAND, 0);
        for tick in 0..1_000 {
            assert_eq!(
                playout.render(&queue, &mut output, TARGET).samples,
                output.len()
            );
            // The device and original source agree. The worker releases stored
            // frames gradually, making throughput look like a 2% clock error.
            feed(&queue, CALLBACK + 2 + usize::from(tick % 5 < 2), 0);
        }
        assert!(playout.rate.load(Ordering::Relaxed) > RESAMPLE_UNIT + MAX_RETAINED_CORRECTION);
        playout.set_buffered_source(playout.recovery_epoch(), true);
        for _ in 0..100 {
            assert_eq!(
                playout.render(&queue, &mut output, TARGET).samples,
                output.len()
            );
            assert_eq!(playout.rate.load(Ordering::Relaxed), RESAMPLE_UNIT);
            feed(&queue, CALLBACK, 0);
        }
    }

    #[test]
    fn ordinary_drift_can_recover_its_full_range_after_retention() {
        let queue = SampleRing::new(BUFFER_SAMPLES);
        let playout = Playout::new();
        let mut output = [0; 192 * CHANNELS];
        feed(&queue, 1_800, 0);
        let epoch = playout.recovery_epoch();
        playout.set_buffered_source(epoch, true);
        assert_eq!(
            playout.render(&queue, &mut output, TARGET).samples,
            output.len()
        );
        feed(&queue, 192, 0);
        playout.set_buffered_source(epoch, false);

        // A source discontinuity can reset the decoder with PCM still queued.
        // Subsequent ordinary input runs 1,200 ppm faster than device demand.
        let mut fractional = 0;
        for _ in 0..8_000 {
            let rendered = playout.render(&queue, &mut output, TARGET);
            assert_eq!(rendered.samples, output.len());
            assert_eq!(rendered.dropped_frames, 0);
            fractional += 192 * 1_200;
            feed(&queue, 192 + fractional / 1_000_000, 0);
            fractional %= 1_000_000;
        }
        assert!(playout.rate.load(Ordering::Relaxed) > RESAMPLE_UNIT + MAX_RETAINED_CORRECTION);

        // A new retention interval must reacquire only the conservative slope.
        playout.set_buffered_source(epoch, true);
        playout.render(&queue, &mut output, TARGET);
        assert_eq!(playout.rate.load(Ordering::Relaxed), RESAMPLE_UNIT);
    }

    #[test]
    fn retained_source_keeps_the_previous_clock_slope_without_consuming_debt() {
        let queue = SampleRing::new(BUFFER_SAMPLES);
        let playout = Playout::new();
        let mut out = [0; CALLBACK * CHANNELS];
        feed(&queue, TARGET, 0);
        for cycle in 0..24_000 {
            let result = playout.render(&queue, &mut out, TARGET);
            assert_eq!(result.samples, out.len());
            feed(&queue, CALLBACK + usize::from(cycle % 28 == 0), cycle);
        }
        let slope = playout.rate.load(Ordering::Relaxed);
        let average = playout.average_queue.load(Ordering::Relaxed);
        assert!(slope > RESAMPLE_UNIT);
        let epoch = playout.recovery_epoch();
        playout.set_buffered_source(epoch, true);
        add_recovery(&playout, 6);
        feed(&queue, 4 * FRAMES_PER_MS, 0);
        for cycle in 0..400 {
            let depth = queue.len() / CHANNELS;
            let result = playout.render(&queue, &mut out, TARGET);
            assert_eq!(result.samples, out.len());
            assert_eq!(result.dropped_frames, 0);
            let consumed = depth - queue.len() / CHANNELS;
            feed(&queue, consumed, cycle);
        }
        assert_eq!(playout.rate.load(Ordering::Relaxed), slope);
        assert_eq!(playout.average_queue.load(Ordering::Relaxed), average);
        assert_eq!(playout.recovery_frames(), 6);
        playout.set_buffered_source(epoch, false);
        playout.render(&queue, &mut out, TARGET);
        assert_ne!(playout.average_queue.load(Ordering::Relaxed), average);
    }

    #[test]
    fn an_old_source_cannot_change_clock_mode_on_a_new_route() {
        let playout = Playout::new();
        let old = playout.recovery_epoch();
        playout.set_buffered_source(old, true);
        playout.request_reset();
        let epoch = playout.recovery_epoch();
        add_recovery(&playout, 32);
        playout.set_buffered_source(old, true);
        assert_eq!(playout.recovery.load(Ordering::Acquire), epoch | 32);
        playout.set_buffered_source(epoch, true);
        playout.set_buffered_source(old, false);
        assert_eq!(
            playout.recovery.load(Ordering::Acquire),
            epoch | BUFFERED_SOURCE | 32
        );
        playout.set_buffered_source(epoch, false);
        assert_eq!(playout.recovery_frames(), 32);
    }

    #[test]
    fn current_stable_callback_requires_two_full_requests_on_the_same_device() {
        let playout = Playout::new();
        let first = playout.device_generation();
        let finish = |generation, size: usize, supplied: usize| {
            let mut samples = vec![0; size * CHANNELS];
            let rendered = Rendered {
                samples: supplied * CHANNELS,
                ..Rendered::default()
            };
            playout.finish_device_buffer(&mut samples, &rendered, generation);
        };
        for (size, supplied, stable) in [
            (480, 0, None), (480, 480, None), (480, 480, Some(480)),
            (192, 192, None), (480, 480, None), (192, 192, None), (192, 192, Some(192)),
            (192, 17, None), (192, 192, None), (192, 192, Some(192)),
        ] {
            finish(first, size, supplied);
            assert_eq!(playout.stable_callback(), stable.map(|size| (first, size)));
        }
        assert_eq!(playout.device_callback_frames(), 480);

        playout.stop_device_buffer();
        assert_eq!(playout.stable_callback(), None);
        finish(first, 192, 192);
        assert_eq!(playout.stable_callback(), None);
        finish(first, 192, 192);
        assert_eq!(playout.stable_callback(), Some((first, 192)));

        playout.interrupt_device_buffer();
        assert_eq!(playout.stable_callback(), None);
        finish(first, 192, 192);
        assert_eq!(playout.stable_callback(), None);
        let second = playout.device_generation();
        finish(second, 192, 192);
        assert_eq!(playout.stable_callback(), None);
        finish(second, 192, 192);
        assert_eq!(playout.stable_callback(), Some((second, 192)));

        playout.request_reset();
        playout.apply_reset();
        finish(second, 192, 192);
        assert_eq!(playout.stable_callback(), None);
        let third = playout.device_generation();
        finish(third, 192, 192);
        assert_eq!(playout.stable_callback(), None);
        finish(third, 192, 192);
        assert_eq!(playout.stable_callback(), Some((third, 192)));
    }

    #[test]
    fn frontier_reserve_demand_ignores_dry_opening_and_stale_callbacks() {
        let playout = Playout::new();
        let generation = playout.device_generation();
        let mut opening = [0; TARGET * CHANNELS];
        playout.finish_device_buffer(&mut opening, &Rendered::default(), generation);
        assert_eq!(playout.device_callback_frames(), 0);

        let mut live = [0; CALLBACK * CHANNELS];
        let full = Rendered {
            samples: live.len(),
            ..Rendered::default()
        };
        playout.finish_device_buffer(&mut live, &full, generation);
        assert_eq!(playout.device_callback_frames(), CALLBACK);

        // A larger partial callback on the current active route raises the
        // observed demand, while a callback from before reset cannot.
        playout.finish_device_buffer(&mut opening, &full, generation);
        assert_eq!(playout.device_callback_frames(), TARGET);
        playout.request_reset();
        playout.apply_reset();
        let stale = Rendered {
            samples: opening.len(),
            ..Rendered::default()
        };
        playout.finish_device_buffer(&mut opening, &stale, generation);
        assert_eq!(playout.device_callback_frames(), 0);
    }

    #[test]
    fn grace_reserve_requires_a_full_current_physical_output_without_recovery_debt() {
        let playout = Playout::new();
        let queue = SampleRing::new(BUFFER_SAMPLES);
        let input = vec![1400; TARGET * CHANNELS * 2];
        assert_eq!(queue.push(&input), input.len());
        let mut pcm = [0; CALLBACK * CHANNELS];
        let rendered = playout.render(&queue, &mut pcm, TARGET);
        assert_eq!(rendered.samples, pcm.len());
        // Inactive queue maintenance can perform this same read.
        assert_eq!(playout.playing_route(), None);
        let first = playout.device_generation();
        playout.finish_device_buffer(&mut pcm, &rendered, first);
        let route = playout.recovery_epoch();
        assert_eq!(playout.playing_route(), Some(route));
        playout.set_buffered_source(route, true);
        assert_eq!(playout.playing_route(), Some(route));
        playout.set_buffered_source(route, false);
        assert_eq!(playout.playing_route(), Some(route));
        playout.stop_device_buffer();
        assert_eq!(playout.playing_route(), None);
        playout.finish_device_buffer(&mut pcm, &rendered, first);
        assert!(playout.add_recovery_frames_for(route, 1));
        assert_eq!(playout.playing_route(), None);

        playout.request_reset();
        playout.apply_reset();
        playout.finish_device_buffer(&mut pcm, &rendered, first);
        assert_eq!(playout.playing_route(), None);
        let next = playout.device_generation();
        let rendered = playout.render(&queue, &mut pcm, TARGET);
        playout.finish_device_buffer(&mut pcm, &rendered, next);
        assert_eq!(playout.playing_route(), Some(playout.recovery_epoch()));
        playout.interrupt_device_buffer();
        playout.finish_device_buffer(&mut pcm, &rendered, next);
        assert_eq!(playout.playing_route(), None);
    }

    #[test]
    fn a_new_hold_can_use_only_funded_pcm_above_the_route_reserve() {
        let playout = Playout::new();
        let queue = SampleRing::new(BUFFER_SAMPLES);
        let epoch = playout.recovery_epoch();
        let reuse =
            || playout.reuse_recovery_for_hold(queue.len() / CHANNELS, epoch, 480, 6, TARGET);
        let sound = [1_203, -2_444].repeat(480);
        assert_eq!(queue.push(&sound), sound.len());
        add_recovery(&playout, 12);
        assert_eq!(reuse(), 0);
        assert_eq!(queue.push(&[14, -42, 72, -66]), 4);
        assert_eq!(reuse(), 2);
        assert_eq!(playout.recovery_frames(), 10);
        assert_eq!(queue.len(), sound.len() + 4);
        playout.request_reset();
        add_recovery(&playout, 6);
        assert_eq!(reuse(), 0);
        assert_eq!(playout.recovery_frames(), 6);

        let mut unchanged = sound.clone();
        assert_eq!(queue.pop(&mut unchanged), sound.len());
        assert_eq!(unchanged, sound);
        let mut end = [0; 4];
        assert_eq!(queue.pop(&mut end), end.len());
        assert_eq!(end, [14, -42, 72, -66]);
    }

    #[test]
    fn an_active_hold_finishes_reusing_a_subsplice_remainder() {
        let playout = Playout::new();
        let queue = SampleRing::new(BUFFER_SAMPLES);
        feed(&queue, TARGET + CALLBACK, 0);
        add_recovery(&playout, RECOVERY_MIN_SKIP);
        // A deferred splice already has enough credit to expire idle residue.
        playout.recovery_credit.store(
            RECOVERY_MAX_SKIP * RESAMPLE_UNIT as usize,
            Ordering::Relaxed,
        );
        let mut output = [0; CALLBACK * CHANNELS];
        for _ in 0..RECOVERY_MIN_SKIP / 6 {
            assert_eq!(
                playout.reuse_recovery_for_hold(
                    queue.len() / CHANNELS,
                    playout.recovery_epoch(),
                    480,
                    6,
                    TARGET
                ),
                6
            );
            assert_eq!(
                playout.render(&queue, &mut output, TARGET).samples,
                output.len()
            );
            feed(&queue, CALLBACK, 0);
        }
        assert_eq!(playout.recovery_frames(), 0);
        assert_eq!(playout.recovery_spliced_frames(), 0);
    }

    #[test]
    fn a_refilled_finite_sound_with_silent_edges_keeps_its_stereo_transient() {
        let playout = Playout::new();
        let queue = SampleRing::new(BUFFER_SAMPLES);
        let mut prime = [0; TARGET * CHANNELS];
        feed(&queue, TARGET, 0);
        assert_eq!(
            playout.render(&queue, &mut prime, TARGET).samples,
            prime.len()
        );
        let mut output = [0; CALLBACK * CHANNELS];
        assert!(playout.render(&queue, &mut output, TARGET).underrun);

        let mut sound = [0; 80 * CHANNELS];
        sound[8 * CHANNELS..10 * CHANNELS].copy_from_slice(&[18_000, -7_000, 9_000, -3_500]);
        #[cfg(feature = "audio-latency")]
        let start = queue.write_cursor();
        assert_eq!(queue.push(&sound), sound.len());
        for _ in 0..TARGET / CALLBACK {
            assert_eq!(playout.render(&queue, &mut output, TARGET).samples, 0);
        }
        // This finite sound is shorter than one output buffer, so the normal
        // bounded stretch is the reference waveform before silence padding.
        let reference = SampleRing::new(BUFFER_SAMPLES);
        assert_eq!(reference.push(&sound), sound.len());
        let mut expected = [0; CALLBACK * CHANNELS];
        let read = reference.pop_resampled(&mut expected, &mut 0, THIN_MIN_RATE);
        let rendered = playout.render(&queue, &mut output, TARGET);
        assert!(rendered.underrun);
        assert_eq!(rendered.samples, read.samples);
        assert_eq!(output, expected);
        #[cfg(feature = "audio-latency")]
        assert!(rendered
            .source
            .unwrap()
            .output_for(start + 8 * CHANNELS)
            .is_some());
    }

    #[test]
    fn a_tiny_steady_stereo_shortfall_preserves_the_available_waveform() {
        let frame = [12_000, -6_000];
        for (requested, supplied, missing) in
            [(120, 114, 1), (120, 113, 2), (192, 183, 1), (192, 182, 2)]
        {
            let playout = Playout::new();
            let queue = SampleRing::new(BUFFER_SAMPLES);
            let mut prime = frame.repeat(TARGET);
            assert_eq!(queue.push(&prime), prime.len());
            let primed = playout.render(&queue, &mut prime, TARGET);
            playout.finish_device_buffer(&mut prime, &primed, playout.device_generation());
            #[cfg(feature = "audio-latency")]
            let cursor = queue.write_cursor();
            assert_eq!(queue.push(&frame.repeat(supplied)), supplied * CHANNELS);
            let mut out = vec![0; requested * CHANNELS];
            let short = playout.render(&queue, &mut out, TARGET);
            assert_eq!(short.samples, (requested - missing) * CHANNELS);
            assert!(short.underrun);
            #[cfg(feature = "audio-latency")]
            {
                let source = short
                    .source
                    .expect("unchanged input remains eligible for timing");
                assert!(source.output_for(cursor).is_some());
                assert!(source.output_for(cursor + supplied * CHANNELS).is_none());
            }
            playout.finish_device_buffer(&mut out, &short, playout.device_generation());
            assert_eq!(out, frame.repeat(requested));

            assert_eq!(queue.push(&frame.repeat(TARGET)), TARGET * CHANNELS);
            let resumed = playout.render(&queue, &mut out, TARGET);
            playout.finish_device_buffer(&mut out, &resumed, playout.device_generation());
            assert!(!resumed.underrun);
            assert_eq!(out, frame.repeat(requested));
        }
    }

    #[test]
    fn a_short_hold_uses_the_post_gain_output_and_excludes_transients() {
        let playout = Playout::new();
        let mut frames = [[12_000, -6_000]; 120];
        let delivered = 119 * CHANNELS;
        let (_, hold_endpoint) = playout.smooth(frames.as_flattened_mut(), delivered, false, true);
        assert!(hold_endpoint);
        // The device receives PCM after the output gain stage.
        frames[118] = [16_000, -8_000];
        let rendered = Rendered {
            samples: delivered,
            underrun: true,
            hold_endpoint,
            ..Default::default()
        };
        playout.finish_device_buffer(
            frames.as_flattened_mut(),
            &rendered,
            playout.device_generation(),
        );
        assert_eq!(frames[119], [16_000, -8_000]);

        let playout = Playout::new();
        frames.fill([12_000, 0]);
        frames[118][1] = 24_000;
        let (_, hold_endpoint) = playout.smooth(frames.as_flattened_mut(), delivered, false, true);
        assert!(!hold_endpoint, "a one-channel impulse must not be repeated");
        assert_eq!(frames[119], [0; CHANNELS]);
    }

    #[cfg(feature = "audio-latency")]
    #[test]
    fn timing_keeps_the_untouched_prefix_of_a_short_callback() {
        let playout = Playout::new();
        let queue = SampleRing::new(BUFFER_SAMPLES);
        let mut prime = [0; TARGET * CHANNELS];
        assert_eq!(queue.push(&[8_000; TARGET * CHANNELS]), prime.len());
        assert_eq!(
            playout.render(&queue, &mut prime, TARGET).samples,
            prime.len()
        );
        let start = queue.write_cursor();
        let mut output = [0; 320 * CHANNELS];
        assert_eq!(queue.push(&[8_000; 240 * CHANNELS]), 240 * CHANNELS);
        let short = playout.render(&queue, &mut output, TARGET);
        assert!(short.underrun);
        let delivered = short.samples / CHANNELS;
        let unaffected = delivered - 2 * FRAMES_PER_MS;
        assert_eq!(output[(unaffected - 1) * CHANNELS], 8_000);
        assert!(output[unaffected * CHANNELS] < 8_000);
        assert_eq!(output[(delivered - 1) * CHANNELS], 0);

        let source = short.source.expect("untouched PCM should carry timing");
        assert_eq!(source.output_for(start), Some((0, 0)));
        let (frame, uncertainty) = source.output_for(start + 48 * CHANNELS).unwrap();
        assert!(frame < unaffected && uncertainty > 0);
        assert_eq!(source.output_for(start + 230 * CHANNELS), None);
        assert_eq!(source.output_for(start + 240 * CHANNELS), None);
    }

    #[cfg(feature = "audio-latency")]
    #[test]
    fn timing_keeps_the_untouched_suffix_after_hard_trim() {
        let playout = Playout::new();
        let queue = SampleRing::new(BUFFER_SAMPLES);
        assert_eq!(queue.push(&[8_000; 3_840 * CHANNELS]), 3_840 * CHANNELS);
        let mut output = [0; 384 * CHANNELS];
        let rendered = playout.render(&queue, &mut output, TARGET);
        assert!(rendered.dropped_frames > 0 && !rendered.underrun);
        let skip = rendered.dropped_frames * CHANNELS;
        assert_eq!(output[0], 0);
        assert!(output[(2 * FRAMES_PER_MS - 1) * CHANNELS] < 8_000);
        assert_eq!(output[2 * FRAMES_PER_MS * CHANNELS], 8_000);

        let source = rendered.source.expect("untouched PCM should carry timing");
        assert_eq!(source.output_for(skip - CHANNELS), None);
        assert_eq!(source.output_for(skip + 32 * CHANNELS), None);
        let (frame, _) = source.output_for(skip + 120 * CHANNELS).unwrap();
        assert!(frame >= 2 * FRAMES_PER_MS);
    }

    #[cfg(feature = "audio-latency")]
    #[test]
    fn timing_omits_the_fades_and_padding_at_unity() {
        let playout = Playout::new();
        let queue = SampleRing::new(BUFFER_SAMPLES);
        let mut phase = 0;
        let mut output = [0; 320 * CHANNELS];
        let fade = 2 * FRAMES_PER_MS;

        assert_eq!(queue.push(&[8_000; 240 * CHANNELS]), 240 * CHANNELS);
        let read = queue.pop_resampled(&mut output, &mut phase, RESAMPLE_UNIT);
        let (untouched, _) = playout.smooth(&mut output, read.samples, false, true);
        assert_eq!(untouched, 0..240 - fade);
        let mapping = FrameMapping::from_read(&read, 0, RESAMPLE_UNIT, untouched).unwrap();
        assert_eq!(mapping.output_for(0), Some((0, 0)));
        assert_eq!(
            mapping.output_for((240 - fade - 1) * CHANNELS),
            Some((240 - fade - 1, 0))
        );
        assert_eq!(mapping.output_for((240 - fade) * CHANNELS), None);
        assert_eq!(mapping.output_for(240 * CHANNELS), None);
        assert_eq!(mapping.output_for(1), None);

        let start = queue.write_cursor();
        assert_eq!(queue.push(&[8_000; 320 * CHANNELS]), output.len());
        let read = queue.pop_resampled(&mut output, &mut phase, RESAMPLE_UNIT);
        let (untouched, _) = playout.smooth(&mut output, read.samples, false, false);
        assert_eq!(untouched, fade..320);
        let mapping = FrameMapping::from_read(&read, 0, RESAMPLE_UNIT, untouched).unwrap();
        assert_eq!(mapping.output_for(start + (fade - 1) * CHANNELS), None);
        assert_eq!(mapping.output_for(start + fade * CHANNELS), Some((fade, 0)));
        assert_eq!(mapping.output_for(start + 319 * CHANNELS), Some((319, 0)));
        assert_eq!(mapping.output_for(start + 320 * CHANNELS), None);
    }

    #[cfg(feature = "audio-latency")]
    #[test]
    fn timing_selects_only_an_untouched_frame_between_two_fades() {
        let playout = Playout::new();
        let queue = SampleRing::new(BUFFER_SAMPLES);
        let mut output = [0; 320 * CHANNELS];
        assert_eq!(queue.push(&[8_000; TARGET * CHANNELS]), TARGET * CHANNELS);
        let mut prime = [0; TARGET * CHANNELS];
        assert_eq!(
            playout.render(&queue, &mut prime, TARGET).samples,
            prime.len()
        );

        for (frames_in, delivered) in [(240, 250), (184, 192), (185, 193)] {
            let start = queue.write_cursor();
            let pcm = [8_000; 240 * CHANNELS];
            assert_eq!(
                queue.push(&pcm[..frames_in * CHANNELS]),
                frames_in * CHANNELS
            );
            let rendered = playout.render(&queue, &mut output, TARGET);
            assert!(rendered.underrun);
            assert_eq!(rendered.samples, delivered * CHANNELS);
            match delivered {
                192 => assert!(rendered.source.is_none()),
                193 => {
                    let mapping = rendered.source.unwrap();
                    let witnesses: Vec<_> = (0..frames_in)
                        .filter_map(|frame| mapping.output_for(start + frame * CHANNELS))
                        .map(|(frame, _)| frame)
                        .collect();
                    assert_eq!(witnesses, [96, 96]);
                    assert!(output[95 * CHANNELS] < 8_000);
                    assert_eq!(output[96 * CHANNELS], 8_000);
                    assert!(output[97 * CHANNELS] < 8_000);
                }
                _ => (),
            }
        }
        let dry = playout.render(&queue, &mut output, TARGET);
        assert_eq!(dry.samples, 0);
        assert!(dry.source.is_none());
        assert_eq!(output, [0; 320 * CHANNELS]);
    }

    #[cfg(feature = "audio-latency")]
    #[test]
    fn timing_uses_an_adjacent_clean_interpolant_when_it_contains_the_tag() {
        let queue = SampleRing::new(BUFFER_SAMPLES);
        let mut output = [0; 3 * CHANNELS];
        assert_eq!(queue.push(&[0, 0, 800, -800, 0, 0, 0, 0]), 4 * CHANNELS);
        let initial_phase = RESAMPLE_UNIT * 3 / 4;
        let mut phase = initial_phase;
        let read = queue.pop_resampled(&mut output, &mut phase, RESAMPLE_UNIT);
        assert_eq!(output, [600, -600, 200, -200, 0, 0]);
        let mapping = FrameMapping::from_read(&read, initial_phase, RESAMPLE_UNIT, 1..3).unwrap();
        assert_eq!(mapping.output_for(CHANNELS), Some((1, 20_834)));
        assert_eq!(mapping.output_for(0), None);
        let unity = FrameMapping::from_read(&read, 0, RESAMPLE_UNIT, 1..3).unwrap();
        assert_eq!(unity.output_for(0), None);
    }

    #[cfg(feature = "audio-latency")]
    #[test]
    fn timing_uses_pcm_committed_at_the_resampler_read_boundary() {
        let queue = SampleRing::new(BUFFER_SAMPLES);
        let old = [100; 180 * CHANNELS];
        assert_eq!(queue.push(&old), old.len());
        assert_eq!(queue.len() / CHANNELS, 180);
        let tagged_cursor = queue.write_cursor();
        // A producer can commit between the queue-size/rate decision and pop.
        let new = [300; 32 * CHANNELS];
        assert_eq!(queue.push(&new), new.len());

        let mut output = [0; 192 * CHANNELS];
        let mut phase = 0;
        let read = queue.pop_resampled(&mut output, &mut phase, THIN_MIN_RATE);
        assert_eq!(read.samples, output.len());
        let mapping = FrameMapping::from_read(&read, 0, THIN_MIN_RATE, 0..192).unwrap();
        let (frame, uncertainty) = mapping.output_for(tagged_cursor).unwrap();
        assert!(uncertainty > 0);
        assert!(output[frame * CHANNELS] > 100);
        assert!(mapping.output_for(queue.write_cursor()).is_none());
    }

    fn feed(queue: &SampleRing, frames: usize, start: usize) {
        let input: Vec<_> = (start..start + frames)
            .flat_map(|position| {
                let sample = (position % 1_024) as i16 + 400;
                [sample, -sample]
            })
            .collect();
        assert_eq!(queue.push(&input), frames * CHANNELS);
    }

    fn assert_stereo(output: &[i16]) {
        assert!(output
            .as_chunks::<CHANNELS>()
            .0
            .iter()
            .all(|frame| { frame[0] > 0 && frame[1] == -frame[0] }));
    }

    fn add_recovery(playout: &Playout, frames: usize) {
        assert!(playout.add_recovery_frames_for(playout.recovery_epoch(), frames));
    }

    #[cfg(feature = "audio-latency")]
    #[test]
    fn timing_maps_only_the_unmixed_suffix_of_a_recovery_splice() {
        let skip = RECOVERY_MIN_SKIP;
        let sample = |frame: usize| (frame % skip) as i16 * 160 - 6_400;
        for requested in [120, 240] {
            for phase in [0, RESAMPLE_UNIT / 2] {
                let playout = Playout::new();
                let queue = SampleRing::new(BUFFER_SAMPLES);
                let pcm: Vec<_> = (0..1_600).flat_map(|i| [sample(i), -sample(i)]).collect();
                assert_eq!(queue.push(&pcm), pcm.len());
                add_recovery(&playout, skip);
                playout
                    .recovery_credit
                    .store(skip * RESAMPLE_UNIT as usize, Ordering::Relaxed);
                playout.phase.store(phase, Ordering::Relaxed);
                let mut output = vec![0; requested * CHANNELS];
                let rendered = playout.render(&queue, &mut output, TARGET);
                assert_eq!(playout.recovery_spliced_frames(), skip as u64);
                assert_eq!(rendered.samples, output.len());
                if requested <= RECOVERY_WINDOW {
                    assert!(rendered.source.is_none());
                    continue;
                }
                let mapping = rendered
                    .source
                    .expect("the second half contains actual post-splice PCM");
                assert_eq!(
                    mapping.output_for((skip + RECOVERY_WINDOW - 1) * CHANNELS),
                    None
                );
                for frame in RECOVERY_WINDOW..requested {
                    let index = skip + frame;
                    let (position, uncertainty) = mapping.output_for(index * CHANNELS).unwrap();
                    assert_eq!(position, frame);
                    assert_eq!(uncertainty, if phase == 0 { 0 } else { 20_834 });
                    let value = if phase == 0 {
                        sample(index)
                    } else {
                        (sample(index) + sample(index + 1)) / 2
                    };
                    assert_eq!(
                        &output[frame * CHANNELS..(frame + 1) * CHANNELS],
                        &[value, -value]
                    );
                }
                assert!(mapping
                    .output_for((skip + requested + 1) * CHANNELS)
                    .is_none());
            }
        }
    }

    #[test]
    fn finite_tonal_recovery_spends_only_its_budget_without_losing_playback() {
        for (tones, debt) in [([440.0, 733.0], 720), ([110.0, 157.0], 960)] {
            let playout = Playout::new();
            let queue = SampleRing::new(BUFFER_SAMPLES);
            let mut reference = [0; CHANNELS];
            let mut crossings = [0; CHANNELS];
            let mut rendered_frames = 0;
            let mut position = 0;
            let mut feed = |frames| {
                let samples: Vec<i16> = (position..position + frames)
                    .flat_map(|index| {
                        tones.map(|tone| {
                            let phase = std::f64::consts::TAU * tone * index as f64
                                / f64::from(SAMPLE_RATE);
                            (12_000.0 * phase.sin()) as i16
                        })
                    })
                    .collect();
                assert_eq!(queue.push(&samples), samples.len());
                position += frames;
            };
            feed(TARGET + debt);
            add_recovery(&playout, debt);
            let mut scratch = [0; 256 * CHANNELS];
            for index in 0..1_600 {
                let frames = [48, 96, 120, 192, 256][index % 5];
                let output = &mut scratch[..frames * CHANNELS];
                let result = playout.render(&queue, output, TARGET);
                assert!(!result.underrun);
                assert_eq!(result.dropped_frames, 0);
                assert_eq!(result.samples, output.len());
                for frame in output.as_chunks::<CHANNELS>().0 {
                    for channel in 0..CHANNELS {
                        if reference[channel] <= 0 && frame[channel] > 0 {
                            crossings[channel] += 1;
                        }
                    }
                    reference = *frame;
                }
                rendered_frames += frames;
                feed(frames + usize::from(index % 41 == 40));
            }

            let spliced = playout.recovery_spliced_frames() as usize;
            assert!(
                spliced <= debt && spliced >= debt * 3 / 4,
                "spent {spliced} of {debt} frames for {tones:?}"
            );
            for (channel, expected) in tones.iter().enumerate() {
                let observed =
                    crossings[channel] as f64 * f64::from(SAMPLE_RATE) / rendered_frames as f64;
                assert!(
                    (observed - expected).abs() < 1.3,
                    "observed {observed} Hz for {expected} Hz"
                );
            }
        }
    }

    #[test]
    fn incoherent_recovery_defers_and_corrects_ordinary_clock_drift() {
        let playout = Playout::new();
        let queue = SampleRing::new(BUFFER_SAMPLES);
        let debt = 720;
        let mut random = 31_u64;
        let mut feed = |frames| {
            let input: Vec<_> = (0..frames * CHANNELS)
                .map(|_| {
                    random = random.wrapping_mul(6364136223846793005).wrapping_add(1);
                    ((random >> 49) as i16 - 16_000) / 2
                })
                .collect();
            assert_eq!(queue.push(&input), input.len());
        };
        feed(TARGET + debt);
        add_recovery(&playout, debt);
        let mut output = [0; CALLBACK * CHANNELS];
        for tick in 0..24_000 {
            let result = playout.render(&queue, &mut output, TARGET);
            assert!(!result.underrun, "underrun at callback {tick}");
            assert_eq!(result.dropped_frames, 0, "hard drop at callback {tick}");
            // Approximately +300 ppm, even while the short waveform refuses to align.
            feed(CALLBACK + usize::from(tick % 28 == 27));
        }
        assert_eq!(playout.recovery_frames(), debt);
        assert_eq!(playout.recovery_spliced_frames(), 0);
        assert!(queue.len() / CHANNELS < TARGET + debt + BACKLOG_HEADROOM);
    }

    #[test]
    fn recovery_keeps_impacts_thin_callbacks_and_route_resets_intact() {
        let playout = Playout::new();
        let queue = SampleRing::new(BUFFER_SAMPLES);
        let mut impulse = [0; TARGET * CHANNELS];
        impulse[115 * CHANNELS..116 * CHANNELS].copy_from_slice(&[24_000, -24_000]);
        assert_eq!(queue.push(&impulse), impulse.len());
        assert_eq!(queue.recovery_skip(84, CALLBACK, 0), None);

        let mut output = [0; CALLBACK * CHANNELS];
        add_recovery(&playout, 240);
        assert!(!playout.render(&queue, &mut output, TARGET).underrun);
        assert_eq!(&output[115 * CHANNELS..116 * CHANNELS], &[24_000, -24_000]);

        queue.discard(usize::MAX);
        feed(&queue, CALLBACK - 4, TARGET);
        assert!(!playout.render(&queue, &mut output, TARGET).underrun);
        assert_eq!(playout.recovery_frames(), 240);
        assert_eq!(playout.recovery_spliced_frames(), 0);

        queue.discard(usize::MAX);
        assert_eq!(playout.render(&queue, &mut output, TARGET).samples, 0);
        assert_eq!(playout.recovery_frames(), 0);
        add_recovery(&playout, 240);

        let old_receipt = playout.recovery.load(Ordering::Acquire);
        let old_epoch = playout.recovery_epoch();
        playout.request_reset();
        assert!(!playout.add_recovery_frames_for(old_epoch, 84));
        add_recovery(&playout, 120);
        assert!(!playout.spend_recovery(old_receipt, 84));
        playout.apply_reset();
        assert_eq!(playout.recovery_frames(), 120);
    }

    #[test]
    fn recovery_checks_the_audio_between_its_search_samples() {
        // Every fourth frame of the right channel crosses zero. A cheap search
        // therefore cannot distinguish a whole-cycle skip from phase inversion.
        let tone = [0, 8_000, 12_000, 8_000, 0, -8_000, -12_000, -8_000];
        let pcm: Vec<_> = (0..TARGET + RECOVERY_WINDOW)
            .flat_map(|i| [6_000, tone[i % tone.len()]])
            .collect();
        for (skip, expected) in [(84, 0), (88, 88)] {
            for frames in [FRAMES_PER_MS, 4 * FRAMES_PER_MS] {
                let playout = Playout::new();
                let queue = SampleRing::new(BUFFER_SAMPLES);
                assert_eq!(queue.push(&pcm), pcm.len());
                add_recovery(&playout, skip);
                playout
                    .recovery_credit
                    .store(skip * RESAMPLE_UNIT as usize, Ordering::Relaxed);
                let mut output = vec![0; frames * CHANNELS];
                let rendered = playout.render(&queue, &mut output, TARGET);
                assert_eq!(rendered.samples, output.len());
                assert!(!rendered.underrun);
                assert_eq!(playout.recovery_spliced_frames(), expected);
                assert_eq!(output, pcm[..output.len()]);
            }
        }
    }

    #[test]
    fn recovery_keeps_a_quiet_channels_attack_over_a_sustained_other_channel() {
        let queue = SampleRing::new(BUFFER_SAMPLES);
        let mut pcm: Vec<_> = (0..TARGET + 600).flat_map(|_| [16_000, 0]).collect();
        pcm[200 * CHANNELS + 1] = -18_000;
        assert_eq!(queue.push(&pcm), pcm.len());
        // Matching only the overlap misses the attack inside the proposed skip.
        assert_eq!(queue.recovery_skip(480, FRAMES_PER_MS, 0), None);
    }

    #[test]
    fn recovery_settles_frames_already_removed_by_emergency_pressure() {
        let playout = Playout::new();
        let queue = SampleRing::new(BUFFER_SAMPLES);
        add_recovery(&playout, 1_000);
        feed(&queue, TARGET + 35 * FRAMES_PER_MS, 0);
        let mut output = [0; CALLBACK * CHANNELS];
        let result = playout.render(&queue, &mut output, TARGET);
        assert!(!result.underrun);
        assert!(result.dropped_frames > 0);
        assert_eq!(playout.recovery_frames(), 1_000 - result.dropped_frames);
        assert_eq!(playout.recovery_spliced_frames(), 0);
    }

    #[test]
    fn corrects_both_clock_drift_directions_without_losing_frames() {
        for incoming in [CALLBACK - 1, CALLBACK + 1] {
            let playout = Playout::new();
            let queue = SampleRing::new(BUFFER_SAMPLES);
            let mut output = [0; CALLBACK * CHANNELS];
            feed(&queue, TARGET, 0);
            for index in 0..2_000 {
                feed(&queue, incoming, TARGET + index * incoming);
                let result = playout.render(&queue, &mut output, TARGET);
                assert_eq!(result.samples, output.len());
                assert_eq!(result.dropped_frames, 0);
                assert!(!result.underrun);
                assert_stereo(&output);
            }
            let rate = playout.rate.load(Ordering::Relaxed);
            assert_eq!(rate > RESAMPLE_UNIT, incoming > CALLBACK);
            assert!(rate.abs_diff(RESAMPLE_UNIT) <= MAX_CORRECTION);
        }
    }

    #[test]
    fn stretches_thin_callback_and_rebuffers_only_after_a_dry_read() {
        let playout = Playout::new();
        let queue = SampleRing::new(BUFFER_SAMPLES);
        let mut output = [0; CALLBACK * CHANNELS];
        feed(&queue, TARGET, 0);
        assert!(!playout.render(&queue, &mut output, TARGET).underrun);
        queue.discard(usize::MAX);
        feed(&queue, CALLBACK - 4, TARGET);
        assert!(!playout.render(&queue, &mut output, TARGET).underrun);
        assert_stereo(&output);

        queue.discard(usize::MAX);
        feed(&queue, CALLBACK / 2, TARGET + CALLBACK);
        assert!(playout.render(&queue, &mut output, TARGET).underrun);
        assert_eq!(output[output.len() - 2..], [0, 0]);
        feed(&queue, CALLBACK, TARGET + CALLBACK * 2);
        assert!(!playout.render(&queue, &mut output, TARGET).underrun);
        assert!(output[output.len() - 2] > 0);
        assert!(playout.render(&queue, &mut output, TARGET).underrun);
        feed(&queue, CALLBACK, TARGET + CALLBACK * 3);
        assert_eq!(playout.render(&queue, &mut output, TARGET).samples, 0);
    }

    #[test]
    fn reprime_drains_stalled_pcm_after_one_reserve_interval_without_growth() {
        let playout = Playout::new();
        let queue = SampleRing::new(BUFFER_SAMPLES);
        let mut prime = [0; TARGET * CHANNELS];
        let mut output = [0; CALLBACK * CHANNELS];
        feed(&queue, TARGET, 0);
        assert_eq!(
            playout.render(&queue, &mut prime, TARGET).samples,
            prime.len()
        );
        assert!(playout.render(&queue, &mut output, TARGET).underrun);

        // A long empty interval must not shorten the wait on fresh PCM.
        for _ in 0..2 * TARGET / CALLBACK {
            assert_eq!(playout.render(&queue, &mut output, TARGET).samples, 0);
        }
        #[cfg(feature = "audio-latency")]
        let start = queue.write_cursor();
        feed(&queue, 2 * CALLBACK, 0);
        for _ in 0..TARGET / CALLBACK {
            assert_eq!(playout.render(&queue, &mut output, TARGET).samples, 0);
        }
        // A new write on the callback that would otherwise restart playback
        // gives the growing reserve a fresh interval, even with varying periods.
        feed(&queue, CALLBACK, 2 * CALLBACK);
        for frames in [CALLBACK, 3 * CALLBACK, 4 * CALLBACK] {
            let waiting = playout.render(&queue, &mut prime[..frames * CHANNELS], TARGET);
            assert_eq!(waiting.samples, 0);
            assert!(!waiting.initial_prime && !waiting.underrun);
            assert!(prime[..frames * CHANNELS].iter().all(|&s| s == 0));
            #[cfg(feature = "audio-latency")]
            assert!(waiting.source.is_none());
        }
        assert_eq!(queue.len(), 3 * CALLBACK * CHANNELS);
        let resumed = playout.render(&queue, &mut output, TARGET);
        assert_eq!(resumed.samples, output.len());
        assert_eq!(resumed.dropped_frames, 0);
        assert!(!resumed.initial_prime && !resumed.underrun);
        assert_eq!(output[..CHANNELS], [0; CHANNELS]);
        assert_stereo(&output[2 * FRAMES_PER_MS * CHANNELS..]);
        #[cfg(feature = "audio-latency")]
        {
            let mapping = resumed.source.unwrap();
            assert!(mapping.output_for(start).is_none());
            assert!(mapping.output_for(start + 110 * CHANNELS).is_some());
        }
        while queue.len() > 0 {
            let before = queue.len();
            assert!(playout.render(&queue, &mut output, TARGET).samples > 0);
            assert!(queue.len() < before);
        }
    }

    #[test]
    fn partial_write_windows_play_a_finite_sound_at_the_reserve_deadline() {
        let packet = crate::codec::FRAME_SAMPLES / CHANNELS;
        for (priority, expected_start) in [(100, TARGET), (0, packet + CALLBACK)] {
            let target = priority_target_frames(priority);
            for initially_played in [false, true] {
                let queue = SampleRing::new(BUFFER_SAMPLES);
                let playout = Playout::new();
                if initially_played {
                    let mut prime = [0; TARGET * CHANNELS];
                    feed(&queue, TARGET, 0);
                    assert_eq!(
                        playout.render(&queue, &mut prime, TARGET).samples,
                        prime.len()
                    );
                    assert!(playout.render(&queue, &mut prime, TARGET).underrun);
                }
                let sound = [2_000, -3_000].repeat(TARGET / 2);
                assert_eq!(queue.push(&sound), sound.len());
                let mut out = Vec::new();
                let mut first_source = None;
                for _ in 0..7 {
                    // Pulse negotiated 264 frames in the recording fixture.
                    let mut writable = 264;
                    while writable != 0 {
                        let frames = playout.write_frames(&queue, writable.min(CALLBACK), target);
                        let mut chunk = vec![0; frames * CHANNELS];
                        let rendered = playout.render(&queue, &mut chunk, target);
                        if rendered.samples != 0 {
                            first_source.get_or_insert(out.len() / CHANNELS);
                        }
                        out.extend(chunk);
                        writable -= frames;
                    }
                }
                assert_eq!(first_source, Some(expected_start));
                assert!(out[..expected_start * CHANNELS]
                    .iter()
                    .all(|&sample| sample == 0));
                if initially_played {
                    // A resumed sound starts with a one-frame zero at the fade boundary.
                    assert_eq!(&out[expected_start * CHANNELS..][..CHANNELS], &[0, 0]);
                    assert!(out[(expected_start + 1) * CHANNELS] > 0);
                } else {
                    assert_eq!(
                        &out[expected_start * CHANNELS..][..CHANNELS],
                        &[2_000, -3_000]
                    );
                }
                assert_eq!(queue.len(), 0);
            }
        }
    }

    #[test]
    fn a_short_first_sound_is_played_on_a_fresh_route_after_one_reserve_wait() {
        let playout = Playout::new();
        let queue = SampleRing::new(BUFFER_SAMPLES);
        let mut output = [0; TARGET * CHANNELS];
        let finite_frames = TARGET / 2;
        for start in [0, 512] {
            feed(&queue, finite_frames, start);
            for size in [CALLBACK, CALLBACK * 2, CALLBACK, CALLBACK * 4] {
                let waiting = playout.render(&queue, &mut output[..size * CHANNELS], TARGET);
                assert!(waiting.initial_prime);
                assert_eq!(waiting.samples, 0);
                assert_eq!(queue.len(), finite_frames * CHANNELS);
            }
            let rendered = playout.render(&queue, &mut output[..CALLBACK * CHANNELS], TARGET);
            assert_eq!(rendered.samples, CALLBACK * CHANNELS);
            assert!(!rendered.initial_prime && !rendered.underrun);
            assert_eq!(
                output[..CHANNELS],
                [400 + start as i16, -400 - start as i16]
            );
            assert_stereo(&output[..rendered.samples]);
            while queue.len() > 0 {
                let before = queue.len();
                let delivered = playout.render(&queue, &mut output[..CALLBACK * CHANNELS], TARGET);
                assert!(delivered.samples > 0 && queue.len() < before);
            }
            // Expiring an identical amount on the previous route must never
            // admit the next route's short sound before its own wait.
            playout.request_reset();
            playout.apply_reset();
        }
    }

    #[test]
    fn first_prime_and_new_route_wait_while_the_reserve_can_still_grow() {
        let playout = Playout::new();
        let queue = SampleRing::new(BUFFER_SAMPLES);
        let mut prime = [0; TARGET * CHANNELS];
        let mut output = [0; CALLBACK * CHANNELS];
        for _ in 0..2 {
            feed(&queue, CALLBACK, 0);
            for _ in 0..TARGET / CALLBACK {
                let waiting = playout.render(&queue, &mut output, TARGET);
                assert!(waiting.initial_prime && !waiting.underrun);
                assert_eq!(waiting.samples, 0);
            }
            feed(&queue, TARGET - CALLBACK, CALLBACK);
            assert_eq!(
                playout.render(&queue, &mut prime, TARGET).samples,
                prime.len()
            );
            assert!(playout.render(&queue, &mut output, TARGET).underrun);
            feed(&queue, CALLBACK, TARGET);
            for _ in 0..TARGET / CALLBACK {
                assert_eq!(playout.render(&queue, &mut output, TARGET).samples, 0);
            }
            playout.request_reset();
            let retired = playout.render(&queue, &mut output, TARGET);
            assert_eq!(retired.samples, 0);
            assert_eq!(output, [0; CALLBACK * CHANNELS]);
            playout.apply_reset();
            queue.discard(usize::MAX);
        }
    }

    #[test]
    fn absorbs_ordinary_bursts_and_bounds_exceptional_backlog() {
        let playout = Playout::new();
        let queue = SampleRing::new(BUFFER_SAMPLES);
        let mut output = [0; CALLBACK * CHANNELS];
        feed(&queue, TARGET + 15 * FRAMES_PER_MS, 0);
        for index in 0..500 {
            let rendered = playout.render(&queue, &mut output, TARGET);
            assert_eq!(rendered.dropped_frames, 0);
            assert!(!rendered.underrun);
            assert_stereo(&output);
            feed(&queue, CALLBACK, TARGET + index * CALLBACK);
        }
        assert!(queue.len() / CHANNELS < TARGET + 8 * FRAMES_PER_MS);

        queue.discard(usize::MAX);
        feed(&queue, TARGET + 35 * FRAMES_PER_MS, 0);
        let rendered = playout.render(&queue, &mut output, TARGET);
        assert!(rendered.dropped_frames > 0);
        assert!(queue.len() / CHANNELS <= TARGET + BACKLOG_HEADROOM);
        assert!(!rendered.underrun);
    }
}

#[cfg(test)]
mod buffered_tests;

#[cfg(test)]
mod recovery_content_tests;

#[cfg(test)]
mod learned_repayment_tests;
