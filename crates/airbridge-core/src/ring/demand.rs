//! One authentic source may occupy physical ring space before its due time.
//! The worker publishes and resets. Only the callback advances the reader.
use super::{CHANNELS, SampleRing};
use crate::codec::FRAME_SAMPLES;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Instant;

// The producer owns arm, normal publication and cancellation. Stopping a
// device can run concurrently and may retire only an uncommitted cue.
const KIND: u64 = 7;
const ACTIVE: u64 = 1;
const RETIRED: u64 = 3;
const PUBLISHING: u64 = 5;

// One atomic snapshot distinguishes a stopped output from a transient callback
// collision. A carry after 2^32 collisions conservatively revokes the cue.
const OUTPUT_CHANGE: u64 = 1 << 32;

fn idle_after(ticket: u64) -> u64 {
    (ticket & !KIND) + KIND + 1
}

#[derive(Default)]
pub(super) struct DemandTail {
    generation: AtomicU64,
    start: AtomicUsize,
    route: AtomicU64,
    device: AtomicU64,
    registered_epoch: AtomicU64,
    // Zero denotes recovery-debt admission. A nonzero value is the exact stable callback width.
    callback_frames: AtomicUsize,
    origin: OnceLock<Instant>,
    deadline_ns: AtomicU64,
    expires_ns: AtomicU64,
    #[cfg(any(test, vow_demand_replay_clock))]
    injected_ns: AtomicU64,
    #[cfg(any(test, vow_demand_replay_clock))]
    worker_injected_ns: AtomicU64,
    regular_end: AtomicUsize,
    hole_live: AtomicBool,
    hole_start: AtomicUsize,
    output_epoch: AtomicU64,
    callback_ticket: AtomicU64,
    has_reset_floor: AtomicBool,
    floor: AtomicUsize,
}

enum Observer {
    Callback,
    Publication,
}

pub(crate) struct DemandCallbackEntry {
    ticket: u64,
    epoch: u64,
    time: u64,
    pub(crate) condition: crate::codec::DemandCondition,
}

pub(crate) struct DemandReadPlan {
    pub(crate) nominal_frames: usize,
    pub(crate) usable_frames: usize,
    pub(crate) first_extra_output: usize,
}

fn remaining(start: usize, end: usize, physical: usize) -> usize {
    let distance = end.wrapping_sub(start);
    if distance <= isize::MAX as usize {
        distance.min(physical)
    } else {
        0
    }
}

impl DemandTail {
    // A nonzero, order-preserving encoding supports observations on either
    // side of the first anchor. Zero exclusively means "no timing evidence".
    fn ticks(origin: Instant, instant: Instant) -> Option<u64> {
        let delta = if instant >= origin {
            i64::try_from(instant.duration_since(origin).as_nanos()).ok()?
        } else {
            -i64::try_from(origin.duration_since(instant).as_nanos()).ok()?
        };
        Some((delta as u64) ^ (1u64 << 63))
    }

    fn observation(&self, _observer: Observer) -> Option<u64> {
        let origin = *self.origin.get()?;
        #[cfg(any(test, vow_demand_replay_clock))]
        match self.override_slot(_observer).swap(0, Ordering::AcqRel) {
            0 => {}
            u64::MAX => return None,
            time => return Some(time),
        }
        Self::ticks(origin, Instant::now()).filter(|time| *time != 0)
    }

    #[cfg(any(test, vow_demand_replay_clock))]
    fn override_slot(&self, observer: Observer) -> &AtomicU64 {
        match observer {
            Observer::Callback => &self.injected_ns,
            Observer::Publication => &self.worker_injected_ns,
        }
    }

    #[cfg(any(test, vow_demand_replay_clock))]
    fn set_observation(&self, observer: Observer, now: Option<Instant>) {
        let tick = now.map_or(0, |time| {
            self.origin
                .get()
                .and_then(|origin| Self::ticks(*origin, time))
                .filter(|encoded| *encoded != 0)
                .unwrap_or(u64::MAX)
        });
        self.override_slot(observer).store(tick, Ordering::Release);
    }

    fn hole_blocks(&self, read: usize) -> bool {
        self.hole_live.load(Ordering::Acquire) && {
            let end = self
                .hole_start
                .load(Ordering::Relaxed)
                .wrapping_add(FRAME_SAMPLES);
            end.wrapping_sub(read) != 0 && end.wrapping_sub(read) <= isize::MAX as usize
        }
    }

    pub(super) fn on_write(&self, read: usize, end: usize) {
        if self.hole_live.load(Ordering::Relaxed) && !self.hole_blocks(read) {
            self.hole_live.store(false, Ordering::Release);
        }
        if self.has_reset_floor.load(Ordering::Relaxed)
            && read.wrapping_sub(self.floor.load(Ordering::Relaxed)) <= isize::MAX as usize
        {
            self.has_reset_floor.store(false, Ordering::Release);
        }
        if self.generation.load(Ordering::Relaxed) & KIND == 0 {
            self.regular_end.store(end, Ordering::Release);
        }
    }

    fn key(&self, route: u64, start: usize) -> Option<u64> {
        let state = self.generation.load(Ordering::Acquire);
        (matches!(state & KIND, ACTIVE | RETIRED)
            && self.route.load(Ordering::Relaxed) == route
            && self.start.load(Ordering::Relaxed) == start)
            .then_some(state)
    }
}

impl SampleRing {
    /// Capture an observation at renderer entry. If the authenticated head was
    /// absent then, a worker cannot authorize that callback retroactively.
    pub(crate) fn demand_callback_entry(&self, requested: usize) -> Option<DemandCallbackEntry> {
        let gate = self.demand.get()?;
        let ticket = gate.generation.load(Ordering::Acquire);
        if ticket & KIND != ACTIVE || requested == 0 {
            return None;
        }
        let read = self.read_cursor();
        let prefix = remaining(read, gate.start.load(Ordering::Relaxed), self.samples.len());
        if prefix / CHANNELS > crate::playout::maximum_source_frames(requested) {
            return None;
        }
        let condition = match gate.callback_frames.load(Ordering::Relaxed) {
            0 => crate::codec::DemandCondition::RecoveryDebt,
            frames if frames == requested => crate::codec::DemandCondition::StableCallback {
                device: gate.device.load(Ordering::Relaxed),
                frames,
            },
            _ => return None,
        };
        let epoch = gate.output_epoch.load(Ordering::Acquire);
        let time = gate.observation(Observer::Callback)?;
        (gate.generation.load(Ordering::Acquire) == ticket).then_some(DemandCallbackEntry {
            ticket,
            epoch,
            time,
            condition,
        })
    }

    pub(crate) fn begin_demand_callback(
        &self,
        route: Option<u64>,
        device: u64,
        entry: Option<DemandCallbackEntry>,
    ) {
        let Some(gate) = self.demand.get() else {
            return;
        };
        let ticket = entry
            .filter(|e| {
                gate.generation.load(Ordering::Acquire) == e.ticket
                    && gate.output_epoch.load(Ordering::Acquire) == e.epoch
                    && gate.registered_epoch.load(Ordering::Relaxed) == e.epoch
                    && route == Some(gate.route.load(Ordering::Relaxed))
                    && device == gate.device.load(Ordering::Relaxed)
                    && gate.deadline_ns.load(Ordering::Relaxed) <= e.time
                    && e.time <= gate.expires_ns.load(Ordering::Relaxed)
            })
            .map_or(0, |e| e.ticket);
        gate.callback_ticket.store(ticket, Ordering::Release);
    }

    pub(crate) fn end_demand_callback(&self) {
        if let Some(gate) = self.demand.get() {
            gate.callback_ticket.store(0, Ordering::Release);
        }
    }

    #[cfg(any(test, vow_demand_replay_clock))]
    pub(crate) fn set_demand_test_time(&self, now: Option<Instant>) {
        if let Some(gate) = self.demand.get() {
            gate.set_observation(Observer::Callback, now);
        }
    }

    #[cfg(any(test, vow_demand_replay_clock))]
    pub(crate) fn set_demand_worker_test_time(&self, now: Option<Instant>) {
        if let Some(gate) = self.demand.get() {
            gate.set_observation(Observer::Publication, now);
        }
    }

    /// A lost render callback invalidates speculative reads. The original is
    /// already in its physical slot and can still be published normally at due.
    pub(crate) fn interrupt_demand_callback(&self) {
        if let Some(gate) = self.demand.get() {
            gate.output_epoch.fetch_add(1, Ordering::AcqRel);
            gate.callback_ticket.store(0, Ordering::Release);
        }
    }

    /// Stopping or replacing the output also invalidates normal publication.
    pub(crate) fn break_demand_continuity(&self) {
        self.end_demand_callback();
        if let Some(gate) = self.demand.get() {
            let epoch = gate.output_epoch.fetch_add(OUTPUT_CHANGE, Ordering::AcqRel);
            let state = gate.generation.load(Ordering::Acquire);
            if state & KIND == ACTIVE && gate.registered_epoch.load(Ordering::Relaxed) / OUTPUT_CHANGE == epoch / OUTPUT_CHANGE {
                let _ = gate.generation.compare_exchange(
                    state,
                    (state & !KIND) | RETIRED,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                );
            }
        }
    }

    /// Run under the consumer guard following any old-route floor discard.
    pub(crate) fn skip_cancelled_prefix(&self) {
        let Some(gate) = self.demand.get() else {
            return;
        };
        if gate.hole_live.load(Ordering::Acquire) {
            let origin = gate.hole_start.load(Ordering::Relaxed);
            if self.read_cursor().wrapping_sub(origin) < FRAME_SAMPLES {
                self.discard_before(origin.wrapping_add(FRAME_SAMPLES));
            }
        }
    }

    /// Sample before reading route/device authority. An intervening stop must
    /// invalidate this arm even if its device generation is later reused.
    pub(crate) fn demand_registration_epoch(&self) -> u64 {
        self.demand
            .get_or_init(|| Box::new(DemandTail::default()))
            .output_epoch
            .load(Ordering::Acquire)
    }

    /// The caller holds the ordinary producer/publication lock. Even unread
    /// tail PCM belongs to the physical write cursor captured by a route reset.
    pub(crate) fn push_demand_timed_with(
        &self,
        route: u64,
        device: u64,
        registration_epoch: u64,
        condition: crate::codec::DemandCondition,
        clock_origin: Instant,
        deadline: Instant,
        expires: Instant,
        pcm: &[i16],
        publish: impl FnOnce(usize, usize),
    ) -> Option<usize> {
        if pcm.len() != FRAME_SAMPLES || deadline > expires {
            return None;
        }
        let gate = self.demand.get()?;
        if gate.output_epoch.load(Ordering::Acquire) != registration_epoch {
            return None;
        }
        let origin = *gate.origin.get_or_init(|| clock_origin);
        let deadline_ns = DemandTail::ticks(origin, deadline)?;
        let expires_ns = DemandTail::ticks(origin, expires)?;
        if deadline_ns == 0 || expires_ns == 0 {
            return None;
        }
        let state = gate.generation.load(Ordering::Relaxed);
        let start = self.write.0.load(Ordering::Relaxed);
        let read = self.read.0.load(Ordering::Acquire);
        if gate.hole_blocks(read)
            || state & KIND != 0
            || state.checked_add(KIND + 1).is_none()
            || self.samples.len().checked_sub(start.wrapping_sub(read))? < pcm.len()
        {
            return None;
        }
        let frames = match condition {
            crate::codec::DemandCondition::StableCallback { device: observed, frames }
                if observed != device || frames == 0 => return None,
            crate::codec::DemandCondition::RecoveryDebt => 0,
            crate::codec::DemandCondition::StableCallback { frames, .. } => frames,
        };
        gate.start.store(start, Ordering::Relaxed);
        gate.callback_frames.store(frames, Ordering::Relaxed);
        gate.route.store(route, Ordering::Relaxed);
        gate.device.store(device, Ordering::Relaxed);
        gate.registered_epoch
            .store(registration_epoch, Ordering::Relaxed);
        gate.deadline_ns.store(deadline_ns, Ordering::Relaxed);
        gate.expires_ns.store(expires_ns, Ordering::Relaxed);
        gate.regular_end.store(start, Ordering::Relaxed);
        gate.generation.store(state + 1, Ordering::Release);
        let written = self.push_with(pcm, publish);
        debug_assert_eq!(written, pcm.len());
        Some(start)
    }

    pub(crate) fn publish_demand_with(
        &self,
        route: u64,
        verified_device: Option<u64>,
        start: usize,
        publish: impl FnOnce(),
    ) -> bool {
        let Some(gate) = self.demand.get() else {
            return false;
        };
        let Some(state) = gate.key(route, start) else {
            return false;
        };
        if state & KIND != ACTIVE {
            return false;
        }
        // Claim before checking the deadline. If preempted while taking
        // ownership, the worker must withhold expired PCM and all its credit.
        if gate
            .generation
            .compare_exchange(
                state,
                (state & !KIND) | PUBLISHING,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_err()
        {
            return false;
        }
        let expires = gate.expires_ns.load(Ordering::Relaxed);
        let registered = gate.registered_epoch.load(Ordering::Relaxed);
        let current = gate.output_epoch.load(Ordering::Acquire);
        // Ordinary publication reveals the existing interval exactly once, even
        // if its initial samples were read before a callback collision. Debt
        // attribution still needs the original uninterrupted device evidence.
        let current_output = if gate.callback_frames.load(Ordering::Relaxed) != 0 {
            registered / OUTPUT_CHANGE == current / OUTPUT_CHANGE
        } else {
            registered == current && verified_device == Some(gate.device.load(Ordering::Relaxed))
        };
        if !current_output || !gate.observation(Observer::Publication).is_some_and(|time| time <= expires) {
            gate.generation
                .store((state & !KIND) | RETIRED, Ordering::Release);
            return false;
        }
        publish();
        gate.regular_end
            .store(self.write_cursor(), Ordering::Release);
        gate.generation.store(idle_after(state), Ordering::Release);
        true
    }

    pub(crate) fn cancel_demand(&self, route: u64, start: usize) -> Option<usize> {
        let gate = self.demand.get()?;
        let state = gate.key(route, start)?;
        self.break_demand_continuity();
        gate.hole_start.store(start, Ordering::Relaxed);
        gate.hole_live.store(true, Ordering::Release);
        gate.regular_end
            .store(self.write_cursor(), Ordering::Release);
        gate.generation.store(idle_after(state), Ordering::Release);
        Some(start.wrapping_add(FRAME_SAMPLES))
    }

    pub(crate) fn reset_demand(&self) {
        self.suppress_before(self.write_cursor());
    }

    fn suppress_before(&self, floor: usize) {
        let Some(gate) = self.demand.get() else {
            return;
        };
        let state = gate.generation.load(Ordering::Relaxed);
        self.break_demand_continuity();
        gate.floor.store(floor, Ordering::Relaxed);
        gate.has_reset_floor.store(true, Ordering::Release);
        if state & KIND != 0 {
            gate.generation.store(idle_after(state), Ordering::Release);
        }
        gate.regular_end
            .store(self.write_cursor(), Ordering::Release);
    }

    // A descriptor is registered before its physical release. Snapshot the
    // write cursor first. In case of replacement, use only normal eligibility.
    fn demand_bounds(&self, read: usize) -> (usize, usize) {
        self.demand_bounds_at(read, self.write_cursor().wrapping_sub(read))
    }

    fn demand_bounds_at(&self, read: usize, physical: usize) -> (usize, usize) {
        let Some(gate) = self.demand.get() else {
            return (physical / CHANNELS, physical / CHANNELS);
        };
        let state = gate.generation.load(Ordering::Acquire);
        let (nominal, usable) = if state & KIND == 0 {
            (physical, physical)
        } else {
            let origin = gate.start.load(Ordering::Relaxed);
            let active = state & KIND == ACTIVE
                && gate.callback_ticket.load(Ordering::Acquire) == state
                && gate.registered_epoch.load(Ordering::Relaxed)
                    == gate.output_epoch.load(Ordering::Acquire);
            if gate.generation.load(Ordering::Acquire) == state {
                let prefix = remaining(read, origin, physical);
                (
                    prefix,
                    if active {
                        remaining(read, origin.wrapping_add(FRAME_SAMPLES), physical)
                    } else {
                        prefix
                    },
                )
            } else {
                let limit = remaining(
                    read,
                    gate.regular_end.load(Ordering::Acquire),
                    remaining(read, origin, physical),
                );
                (limit, limit)
            }
        };
        if gate.has_reset_floor.load(Ordering::Acquire)
            && remaining(read, gate.floor.load(Ordering::Relaxed), physical) != 0
        {
            return (0, 0);
        }
        if gate.hole_blocks(read) {
            let prefix = remaining(read, gate.hole_start.load(Ordering::Relaxed), nominal);
            return (prefix / CHANNELS, prefix / CHANNELS);
        }
        (nominal / CHANNELS, usable / CHANNELS)
    }

    /// Physical and route-eligible samples share one snapshot of the consumer.
    pub(crate) fn output_depths(&self, floor: usize) -> (usize, usize) {
        let read = self.read_cursor();
        let physical = self.write_cursor().wrapping_sub(read);
        let ordinary = self.demand_bounds_at(read, physical).0 * CHANNELS;
        let fresh = read.wrapping_add(ordinary).wrapping_sub(floor);
        (physical, ordinary.min(fresh))
    }

    /// A consumer spending parked real PCM must not synthesize a sender write
    /// in the clock estimator. Unlike the read bound, this may lag the reader.
    pub(crate) fn ordinary_clock_cursor(&self) -> usize {
        let physical = self.write_cursor();
        let Some(gate) = self.demand.get() else {
            return physical;
        };
        let state = gate.generation.load(Ordering::Acquire);
        if state & KIND == 0 {
            physical
        } else {
            // Start is sampled before any promotion of the prepared tail.
            let origin = gate.start.load(Ordering::Relaxed);
            if gate.generation.load(Ordering::Acquire) == state {
                origin
            } else {
                physical
            }
        }
    }

    pub(crate) fn nominal_write_cursor(&self) -> usize {
        let read = self.read_cursor();
        read.wrapping_add(self.demand_bounds(read).0 * CHANNELS)
    }

    pub(crate) fn nominal_len(&self) -> usize {
        self.demand_bounds(self.read_cursor()).0 * CHANNELS
    }

    pub(crate) fn demand_read_plan(
        &self,
        start: usize,
        requested: usize,
        phase: u32,
        rate: u32,
        extra_step: i32,
        extra_budget: u32,
    ) -> DemandReadPlan {
        let (nominal, usable) = self.demand_bounds(start);
        let first = if usable > nominal {
            crate::playout::first_unfunded_output(
                nominal,
                requested,
                phase,
                rate,
                extra_step,
                extra_budget,
            )
        } else {
            requested
        };
        DemandReadPlan {
            nominal_frames: nominal,
            usable_frames: if first < requested { usable } else { nominal },
            first_extra_output: first,
        }
    }
}
