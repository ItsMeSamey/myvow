use super::*;

pub(crate) use crate::standby_delivery::StagedSlot;

/// Decoder state is worker-owned. Only complete, already prepared PCM competes.
pub(crate) trait StandbyOutput {
    fn first_device_callback_pending(&self) -> bool { false }
    fn wide_callback_due(&self, _now: Instant, _capacity: OutputCapacity) -> Option<Instant> { None }
    fn standby_route_exists(&self, _route: u64) -> bool { false }
    fn standby_unread(&self, _slot: StagedSlot) -> bool { false }
    fn demand_output(&self) -> Option<&dyn DemandOutput> { None }

    fn standby_route_current(&self, slot: StagedSlot) -> bool;
    /// True only when a different output epoch has discarded the old FIFO.
    fn standby_route_replaced(&self, slot: StagedSlot) -> bool;

    fn standby_arm(&self, route: u64, fallback: &[i16]) -> Option<StagedSlot>;
    fn standby_arm_pair(&self, _route: u64, _fallback: &[i16]) -> Option<StagedSlot> { None }
    fn standby_fallback(&self, slot: StagedSlot) -> bool;
    fn standby_offer(&self, slot: StagedSlot, pcm: &[i16], tag: Option<AudioTag>) -> bool;
    fn standby_seal(&self, slot: StagedSlot);
    fn standby_finish(
        &self,
        slot: StagedSlot,
        tag: Option<AudioTag>,
        state: OutputState,
    ) -> Option<u64>;
}

#[derive(Clone, Copy)]
pub(super) struct OpenSource {
    pub(super) sequence: u64,
    slot: StagedSlot,
    pub(super) cutoff: Instant,
    pub(super) funded: bool,
    pub(super) preserve_cadence: bool,
    pub(super) needs_validation: bool,
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Selection {
    Primary,
    Repeat,
    History(u64),
    Fallback,
}

pub(super) enum StandbyPoll {
    Ordinary,
    Wait,
    Settled(StagedSlot, Selection),
}

impl Playback {
    pub(super) fn arm_standby(
        &mut self,
        sink: &dyn StandbyOutput,
        sequence: u64,
        now: Instant,
        deadline: Instant,
        capacity: OutputCapacity,
    ) -> bool {
        if self.parked_cue().is_some() { return false; }
        // The staged slot can play immediately. Leave the choice open for
        // time already covered by earlier PCM, at most one source interval.
        let ahead = frame_duration(capacity.route_frames.min(FRAME_SAMPLES / CHANNELS));
        let window = Duration::from_millis(3).max(ahead);
        let cutoff = deadline + window * u32::from(self.protection_preference) / 100;
        if self.fade_in
            || self.concealed != 0
            || self.expected_slots != 1
            || self.schedule.restart_history.is_some()
        {
            return false;
        }
        let Some(frontier) = self
            .schedule
            .original_frontier
            .filter(|f| f.next == sequence)
        else {
            return false;
        };
        let route = frontier.route;
        // Exact predecessor history can already play without opening a choice.
        if self.blocks.iter().any(|b| b.previous_at(sequence, 1).is_some()) {
            return false;
        }
        let successor = self.blocks.iter().find(|b| b.sequence == sequence + 1);
        if successor.is_some_and(|b| !matches!(b.delivery, Delivery::Original)) {
            return false;
        }
        let forward = successor.filter(|b| b.received >= frontier.received);
        let preserve_cadence = forward.is_some();
        let funded = (self.protection_preference > 0 || preserve_cadence)
            && capacity.route_frames >= FRAME_SAMPLES / CHANNELS
            && sink.standby_route_exists(route);
        let cutoff = if let Some(next) = forward {
            let next_due = deadline + FRAME_TIME;
            // Only spend existing PCM. Backlog and aging records can require
            // early decode, and a pending slew can change the successor's cadence.
            if !funded || sink.first_device_callback_pending() || capacity.playing_route != Some(route)
                || self.blocks.len() != 1 || next.slots != 1
                || !next.format.is_lc3()
                || next.expires < next_due + 2 * crate::ACTIVE_RECEIVE_WAIT
                || self.applied_extra != self.effective_target_extra()
            {
                return false;
            }
            next_due
        } else { cutoff };
        if (preserve_cadence || !funded) && now >= cutoff { return false; }
        // A concurrent callback hides the active route and callback size
        // from the capacity snapshot. Its read can also start after that
        // snapshot. With a whole previous block queued on the same route,
        // recheck before irrevocably publishing concealment.
        let recheck = |schedule: &mut OutputSchedule| {
            if !preserve_cadence && funded && now < cutoff {
                schedule.wake = Some(cutoff.min(now + Duration::from_millis(1)));
                return true;
            }
            false
        };
        if capacity.playing_route.is_some_and(|active| active != route) { return false; }
        if (capacity.playing_route.is_none() || capacity.callback_frames == 0) && !funded { return false; }
        // Allocate on the decode worker only at the first protectable source.
        if let Some(buffer) = &mut self.cue_buffer { buffer.prepared = None; }
        if self.standby_decoder.is_none() {
            self.standby_decoder = PrimaryDecoder::new().ok();
        }
        let Some(shadow) = self.standby_decoder.as_mut() else {
            return false;
        };
        if !self.decoder.copy_lc3_state_to(shadow) {
            return false;
        }
        let mut fallback = [0; FRAME_SAMPLES];
        shadow.decode_plc(&mut fallback);
        let Some(slot) = sink.standby_arm(route, &fallback) else {
            return recheck(&mut self.schedule);
        };
        // The CAS-protected region starts at this physical publication. A
        // late worker must not expire it using a deadline from before it existed.
        let cutoff = if funded && !preserve_cadence {
            cutoff.max(now + ahead * u32::from(self.protection_preference) / 100)
        } else { cutoff };
        self.open_source = Some(OpenSource {
            sequence,
            slot,
            cutoff,
            funded,
            preserve_cadence,
            needs_validation: true,
        });
        self.schedule.wake = Some(cutoff);
        true
    }

    pub(super) fn resolve_standby(
        &mut self,
        sink: &dyn StandbyOutput,
        sequence: u64,
        index: Option<usize>,
        now: Instant,
    ) -> StandbyPoll {
        let Some(open) = self.open_source else {
            return StandbyPoll::Ordinary;
        };
        if open.sequence != sequence {
            sink.standby_seal(open.slot);
            self.open_source = None;
            return StandbyPoll::Ordinary;
        }
        let mut selected = Selection::Fallback;
        if !sink.standby_fallback(open.slot) {
            // After the scheduled window, keep at most this one source if
            // the speaker has not touched its already playable fallback.
            // A waiting successor, a physical claim or a restart settles it.
            let unread = now >= open.cutoff && open.funded && sink.standby_unread(open.slot);
            let wake = if now < open.cutoff {
                Some(open.cutoff)
            } else if unread && !self.blocks.iter().any(|block| block.sequence > sequence) {
                Some(now + crate::ACTIVE_RECEIVE_WAIT)
            } else { None };
            if !open.needs_validation {
                if let Some(at) = wake {
                    self.schedule.wake = Some(at);
                    return StandbyPoll::Wait;
                }
                sink.standby_seal(open.slot);
                self.open_source = None;
                return StandbyPoll::Settled(open.slot, Selection::Fallback);
            }
            self.open_source.as_mut().unwrap().needs_validation = false;
            let primary = index.and_then(|idx| {
                let block = &self.blocks[idx];
                (block.slots == 1 && block.format.is_lc3() && (block.received <= open.cutoff || unread)).then(
                    || {
                        (
                            match block.delivery {
                                Delivery::Repeat => Selection::Repeat,
                                Delivery::RepeatThenOriginal(at) if at > open.cutoff => {
                                    Selection::Repeat
                                }
                                _ => Selection::Primary,
                            },
                            block.format,
                            block.parts().primary(),
                            block.tag,
                        )
                    },
                )
            });
            // Prefer the nearest valid carrier, as ordinary source recovery does.
            // The wire permits only four predecessor slots; packet arrival order
            // must not change which usable rendition reaches the speaker.
            let repairs = (1..=repair::MAX_HISTORY).filter_map(|distance| {
                let carrier = sequence.checked_add(distance as u64)?;
                let block = self.blocks.iter().find(|b| b.sequence == carrier)?;
                let received = match block.delivery {
                    Delivery::RepeatThenOriginal(at) => at,
                    _ => block.received,
                };
                if received > open.cutoff && !unread {
                    return None;
                }
                let (format, bytes) = block.previous_at(sequence, 1)?;
                Some((Selection::History(block.sequence), format, bytes, None))
            });
            let mut pcm = [0; FRAME_SAMPLES];
            if let Some(shadow) = self.standby_decoder.as_mut() {
                for (choice, format, bytes, tag) in primary.into_iter().chain(repairs) {
                    if format.is_lc3()
                        && self.decoder.copy_lc3_state_to(shadow)
                        && shadow.decode_source(format, bytes, &mut pcm) == (1, false)
                    {
                        #[cfg(feature = "audio-latency")]
                        let tag = tag
                            .filter(|tag| identifiable_decoded_frame(tag.frame, 1, format, false));
                        if sink.standby_offer(open.slot, &pcm, tag) {
                            selected = choice;
                        }
                        break;
                    }
                }
            }
            if selected == Selection::Fallback && !sink.standby_fallback(open.slot) {
                if let Some(at) = wake {
                    self.schedule.wake = Some(at);
                    return StandbyPoll::Wait;
                }
            }
        }
        if selected == Selection::Fallback {
            sink.standby_seal(open.slot);
        }
        self.open_source = None;
        StandbyPoll::Settled(open.slot, selected)
    }
}
