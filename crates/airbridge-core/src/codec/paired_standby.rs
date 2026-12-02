use super::*;
use std::time::Instant;

const PAIR_SLOTS: usize = 2;

struct LatePrimary {
    format: PrimaryFormat,
    payload: [u8; MAX_PACKET],
    len: usize,
    received: Instant,
}

pub(super) struct PairStandby {
    first: u64,
    slot: StagedSlot,
    published: usize,
    expires: Instant,
    originals: [Option<LatePrimary>; PAIR_SLOTS],
}

impl Playback {
    pub(super) fn prepare_pair_checkpoint(
        &mut self,
        sequence: u64,
        capacity: Option<OutputCapacity>,
    ) -> bool {
        if self.pair_standby.is_some()
            || self.concealed != 1
            || self.fade_in
            || self.quiet.engaged()
            || self.expected_slots != 1
            || self.open_source.is_some()
            || self.parked_cue().is_some()
            || self.schedule.buffered_source
            || self.schedule.restart_history.is_some()
            || self.schedule.deferred_pressure.is_some()
            || self.applied_extra != self.effective_target_extra()
            || !self.pair_tail_is_unambiguous(sequence, PAIR_SLOTS as u64)
            || !capacity.is_some_and(|capacity| {
                capacity.playing_route.is_some()
                    && capacity.route_frames + PAIR_SLOTS * FRAME_SAMPLES / CHANNELS <= OUTPUT_CEILING
                    && capacity.writable_frames >= PAIR_SLOTS * FRAME_SAMPLES / CHANNELS
            })
        {
            return false;
        }
        if self.pair_decoder.is_none() {
            self.pair_decoder = PrimaryDecoder::new().ok();
        }
        self.pair_decoder.as_mut().is_some_and(|decoder| self.decoder.copy_lc3_state_to(decoder))
    }

    fn pair_tail_is_unambiguous(&self, sequence: u64, distance: u64) -> bool {
        match self.blocks.as_slice() {
            [] => true,
            [block] => block.sequence == sequence + distance
                && block.format == PrimaryFormat::Lc3Stereo10
                && block.previous_at(sequence, 1).is_none()
                && block.slots == 1
                && matches!(block.delivery, Delivery::Original),
            _ => false,
        }
    }

    pub(super) fn begin_pair(&mut self, sequence: u64, slot: StagedSlot, now: Instant) {
        self.pair_standby = Some(PairStandby {
            first: sequence,
            slot,
            published: 1,
            expires: now + LATE_GRACE,
            originals: [None, None],
        });
    }

    pub(super) fn pair_awaits_second_fallback(&self, sequence: u64, absent: bool, slots: u8) -> bool {
        self.pair_standby.as_ref().is_some_and(|pair| {
            pair.published == 1 && sequence == pair.first + 1 && slots == 1 && absent
                && self.applied_extra == self.effective_target_extra()
                && self.pair_tail_is_unambiguous(sequence, 1)
        })
    }

    pub(super) fn finish_pair_write(&mut self, sequence: u64, route: Option<u64>) -> bool {
        let Some(pair) = &mut self.pair_standby else { return false };
        if pair.published != 1 || sequence != pair.first + 1 || route != Some(pair.slot.route) {
            return false;
        }
        pair.published = PAIR_SLOTS;
        true
    }

    pub(super) fn receive_pair_original(
        &mut self,
        sequence: u64,
        format: PrimaryFormat,
        slots: u8,
        signal: bool,
        repeat: bool,
        tag: Option<AudioTag>,
        primary: &[u8],
        now: Instant,
    ) -> bool {
        let Some(pair) = &mut self.pair_standby else { return false };
        let Some(offset) = sequence.checked_sub(pair.first).filter(|n| *n < pair.published as u64) else {
            return false;
        };
        if now >= pair.expires || slots != 1 || !signal || repeat || tag.is_some() || format != PrimaryFormat::Lc3Stereo10
            || primary.len() > MAX_PACKET
        {
            return false;
        }
        let stored = &mut pair.originals[offset as usize];
        if stored.is_none() {
            let mut payload = [0; MAX_PACKET];
            payload[..primary.len()].copy_from_slice(primary);
            *stored = Some(LatePrimary { format, payload, len: primary.len(), received: now });
        }
        true
    }

    pub(super) fn expire_pair_for_restart(&mut self, now: Instant) -> bool {
        let Some(pair) = &mut self.pair_standby else { return false };
        pair.expires = pair.expires.min(now);
        true
    }

    pub(super) fn settle_pair(
        &mut self,
        sink: &dyn StandbyOutput,
        now: Instant,
        force: bool,
    ) {
        let Some(pair) = &self.pair_standby else { return };
        let intact = now < pair.expires
            && sink.standby_unread(pair.slot)
            && sink.standby_route_current(pair.slot)
            && self.next == Some(pair.first + pair.published as u64);
        let complete = pair.published == PAIR_SLOTS && pair.originals.iter().all(Option::is_some);
        if !force && intact && !complete { return; }

        let pair = self.pair_standby.take().unwrap();
        let mut replacement = [0; PAIR_SLOTS * FRAME_SAMPLES];
        let selected = intact && complete && {
            let decoder = self.pair_decoder.as_mut().expect("pair has a checkpoint");
            pair.originals.iter().flatten().zip(replacement.chunks_exact_mut(FRAME_SAMPLES))
                .all(|(source, pcm)| decoder.decode_source(source.format, &source.payload[..source.len], pcm) == (1, false))
                && sink.standby_offer(pair.slot, &replacement, None)
        };
        if selected {
            std::mem::swap(&mut self.decoder, self.pair_decoder.as_mut().unwrap());
            self.concealed = 0;
            self.last_original_end = Some(pair.first + PAIR_SLOTS as u64);
            self.decode_evidence.original_frames += (replacement.len() / CHANNELS) as u64;
            self.decode_evidence.standby_received_packets += PAIR_SLOTS as u64;
            self.decode_evidence.standby_received_signal_packets += PAIR_SLOTS as u64;
            self.good += PAIR_SLOTS as u32;
            for sequence in pair.first..pair.first + PAIR_SLOTS as u64 {
                self.quality.resolve(sequence, crate::quality::Outcome::Received);
                self.provisional.retain(|slot| slot.repeat_rate.is_some() || slot.sequence != sequence);
            }
        } else {
            sink.standby_seal(pair.slot);
            self.decode_evidence.plc_frames += (pair.published * FRAME_SAMPLES / CHANNELS) as u64;
            for (offset, original) in pair.originals.into_iter().enumerate() {
                if let Some(original) = original {
                    let sequence = pair.first + offset as u64;
                    if sink.standby_route_current(pair.slot) {
                        self.observe_missed_original(
                            sequence, 1, original.format, &original.payload[..original.len],
                            original.received, pair.slot.route,
                        );
                    }
                    let before = self.provisional.len();
                    self.provisional.retain(|slot| slot.repeat_rate.is_some() || slot.sequence != sequence);
                    if before != self.provisional.len() {
                        self.credit_late_native(sequence, 1, 1, original.received);
                        self.decode_evidence.standby_late_packets += 1;
                    }
                }
            }
        }
    }
}
