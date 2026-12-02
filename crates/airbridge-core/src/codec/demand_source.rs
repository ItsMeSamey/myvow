use super::{AudioTag, CHANNELS, Delivery, FRAME_SAMPLES, FRAME_TIME, OutputCapacity, OutputState, Playback, PrimaryDecoder};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum DemandCondition {
    RecoveryDebt,
    StableCallback { device: u64, frames: usize },
}

/// The complete authentic source stays on its original route. Its renderer
/// may consume it only when needed and within the producer's decision window.
pub(crate) trait DemandOutput {
    fn active_debt_route(&self) -> Option<u64>;
    fn park_at(
        &self, route: u64, condition: DemandCondition, deadline: Instant, expires: Instant,
        pcm: &[i16], tag: Option<AudioTag>,
    ) -> Option<usize>;
    fn promote(&self, route: u64, start: usize, state: OutputState, recovery: usize) -> bool;
    fn cancel(&self, route: u64, start: usize);
}

#[derive(Clone, Copy)]
pub(super) struct Cue {
    sequence: u64,
    received: Instant,
    deadline: Instant,
    expires: Instant,
    pub(super) route: u64,
    pub(super) start: usize,
}

pub(super) struct CueBuffer {
    pub(super) parked: Option<Cue>,
    invalid: bool,
    detached: bool,
    declined: Option<(u64, Instant)>,
    pub(super) prepared: Option<(u64, Instant, Instant)>,
    pub(super) pcm: [i16; FRAME_SAMPLES],
    pub(super) timing: Option<(Instant, Duration)>,
}

impl Playback {
    pub(super) fn invalidate_cue(&mut self) {
        if let Some(buffer) = self.cue_buffer.as_mut() {
            buffer.invalid = buffer.parked.is_some();
            buffer.declined = None;
            buffer.prepared = None;
        }
    }

    pub(super) fn detach_cue(&mut self) {
        self.invalidate_cue();
        if let Some(buffer) = self.cue_buffer.as_mut() {
            // A new peer may legitimately start at the same sequence.
            buffer.detached = buffer.parked.is_some();
        }
    }

    pub(super) fn parked_cue(&self) -> Option<Cue> {
        self.cue_buffer.as_ref().and_then(|buffer| buffer.parked)
    }

    pub(super) fn reconcile_cue(&mut self, sink: &dyn DemandOutput, now: Instant) -> bool {
        let Some(buffer) = &mut self.cue_buffer else { return false };
        let Some(cue) = buffer.parked else { return false };
        let current = self.next == Some(cue.sequence);
        let index = self.blocks.iter().position(|block| block.sequence == cue.sequence);
        let expired = now > cue.expires;
        if !buffer.invalid && current && self.deadline == Some(cue.deadline) && !expired
            && index.is_some_and(|i| matches!(self.blocks[i].delivery, Delivery::Original)
                && self.blocks[i].received == cue.received)
        {
            return false;
        }
        sink.cancel(cue.route, cue.start);
        let same_source = current && !buffer.detached;
        buffer.parked = None;
        buffer.invalid = false;
        buffer.detached = false;
        if !same_source { return false; }

        // A callback may have consumed this authentic source before the worker
        // returned. Even a newer queue expiry cannot authorize a second copy.
        // Keep its native receipt. End the old prediction timeline without
        // inventing a PLC, route credit, or a full frame of presentation.
        if let Some(i) = index {
            self.blocks.swap_remove(i);
            if expired {
                self.decode_evidence.reorder_discarded_slots += 1;
                self.decode_evidence.direct_expiry_discarded_slots += 1;
            }
        }
        self.restart_after_discard(cue.sequence + 1, now, true);
        true
    }

    pub(super) fn prepare_cue(
        &mut self, sink: &dyn DemandOutput, index: Option<usize>, now: Instant, deadline: Instant,
        due: Instant, expires: Instant, capacity: OutputCapacity, room: usize,
    ) -> bool {
        let Some(index) = index else { return false };
        if self.parked_cue().is_some() || self.open_source.is_some()
            || self.fade_in || self.concealed != 0 || self.expected_slots != 1
            || self.schedule.restart_history.is_some() || self.schedule.waiting_for_output
            || self.schedule.buffered_source || self.effective_target_extra() > self.applied_extra
            || now >= deadline || due != deadline || expires < deadline
            || deadline.saturating_duration_since(now) > 2 * FRAME_TIME
            || capacity.callback_frames == 0
            || capacity.route_frames > capacity.callback_frames.saturating_mul(2)
            || capacity.writable_frames < FRAME_SAMPLES / CHANNELS
            || capacity.route_frames.saturating_add(FRAME_SAMPLES / CHANNELS) > room
        {
            return false;
        }
        let (route, condition) = if let Some(route) = capacity.playing_route {
            let Some((device, frames)) = capacity.stable_callback else { return false };
            let same_supply = self.schedule.original_frontier.is_some_and(|prior| {
                Some(prior.next) == self.next
                    && prior.route == route
                    && prior.supply_callback == capacity.stable_callback
                    && !prior.grew_output
            });
            // A full callback can consume the prefix before the worker runs again.
            // Stage at most one original. A matching callback still checks its
            // own entry time and shortage before it can read the parked PCM.
            if !same_supply
                || capacity.staging_advance != 0
                || self.effective_target_extra() != self.applied_extra
                || self.schedule.deferred_pressure.is_some()
                // The peak observed on this route can outlive an earlier
                // callback size. Only the matching physical request may
                // claim this parked original at its source deadline.
                || frames > capacity.callback_frames
                || !crate::playout::needs_stable_callback_source(capacity.route_frames, frames)
            {
                return false;
            }
            (route, DemandCondition::StableCallback { device, frames })
        } else {
            let Some(route) = sink.active_debt_route() else { return false };
            (route, DemandCondition::RecoveryDebt)
        };
        let block = &self.blocks[index];
        if self.next != Some(block.sequence) || self.last_original_end != Some(block.sequence)
            || !matches!(block.delivery, Delivery::Original) || block.slots != 1
            || !block.format.is_lc3() || !block.signal || block.received > now
        {
            return false;
        }
        let buffer = self.cue_buffer.get_or_insert_with(|| Box::new(CueBuffer {
            parked: None, invalid: false, detached: false, declined: None, prepared: None,
            pcm: [0; FRAME_SAMPLES], timing: None,
        }));
        if buffer.declined == Some((block.sequence, deadline)) { return false; }
        // A queued native and an unresolved loss slot share one checkpoint.
        // Neither can start while the other owns the decoder.
        if self.standby_decoder.is_none() {
            self.standby_decoder = PrimaryDecoder::new().ok();
        }
        let Some(shadow) = self.standby_decoder.as_mut() else { return false };
        let key = (block.sequence, block.received, deadline);
        // Registration can lose a race with the reader. Retry the registration
        // using the same PCM and predictor while this original remains the head.
        if buffer.prepared != Some(key) {
            buffer.prepared = None;
            if !self.decoder.copy_lc3_state_to(shadow) { return false; }
            let observed = super::sample_stage(block.sequence).then(Instant::now);
            if shadow.decode_original(block.format, block.parts().primary(), &mut buffer.pcm) != 1 {
                buffer.declined = Some((block.sequence, deadline));
                return false;
            }
            buffer.timing = observed.map(|t| (t, t.elapsed()));
            buffer.prepared = Some(key);
        }
        #[cfg(feature = "audio-latency")]
        let tag = block.tag.filter(|tag| super::identifiable_decoded_frame(tag.frame, 1, block.format, false));
        #[cfg(not(feature = "audio-latency"))]
        let tag = block.tag;
        if let Some(start) = sink.park_at(route, condition, deadline, expires, &buffer.pcm, tag) {
            buffer.parked = Some(Cue { sequence: block.sequence, received: block.received, deadline, expires, route, start });
            buffer.invalid = false;
            buffer.detached = false;
            true
        } else {
            false
        }
    }
}
