use super::*;

// Match the ordinary Opus disorder window. Only the native LC3 queue can
// extend beyond it. Compressed storage is capped at 12 * MAX_PACKET bytes.
pub(super) const OPUS_REPEAT_WINDOW: usize = MAX_REORDER as usize;

pub(crate) fn is_opus_record(body: &[u8]) -> bool {
    body.first_chunk::<HEADER>()
        .and_then(|header| PrimaryFormat::from_header(u32::from_le_bytes(*header)))
        == Some(PrimaryFormat::Opus)
}

pub(super) struct OpusRepeat {
    sequence: u64,
    route: u64,
    first_received: Instant,
    data: [u8; MAX_PACKET],
    len: usize,
    tag: Option<AudioTag>,
    conflicting: bool,
    during_retry: bool,
}

// Local to this playback schedule. Reset, reanchor, route retirement and policy
// withdrawal revoke the receipt, even if the same numeric head returns.
#[derive(Clone, Copy)]
pub(super) struct OpusCapacityRetry {
    sequence: u64,
    deadline: Instant,
    opened: Instant,
    // The original short window bounds opening and gives its receipts precedence.
    first_window_end: Instant,
    expires: Instant,
    // First qualifying current-head receipt, which can follow a buffered future copy.
    received: Option<Instant>,
    // The recovery route and the physical callback's device generation.
    owner: (u64, u64),
}

fn repeat_index(sequence: u64) -> usize {
    (sequence % OPUS_REPEAT_WINDOW as u64) as usize
}

impl Playback {
    fn opus_retry_owner(&self, capacity: Option<OutputCapacity>) -> Option<(u64, u64)> {
        let capacity = capacity?;
        let route = capacity.playing_route?;
        let (device, _) = capacity.stable_callback?;
        (self.measured_hold.route == Some(route)
            && self.protection_preference == 100
            && self.floor_enabled
            && self.applied_extra == self.effective_target_extra()
            && self.can_repeat_opus())
            .then_some((route, device))
    }

    pub(super) fn open_opus_retry(
        &self,
        sequence: u64,
        deadline: Instant,
        now: Instant,
        wake: Instant,
        expires: Instant,
        capacity: OutputCapacity,
    ) -> Option<OpusCapacityRetry> {
        let owner = self.opus_retry_owner(Some(capacity))?;
        let first_window_end = wake.min(deadline + crate::ACTIVE_RECEIVE_WAIT).min(expires);
        (now <= first_window_end).then_some(OpusCapacityRetry {
            sequence,
            deadline,
            opened: now,
            first_window_end,
            expires,
            received: None,
            owner,
        })
    }

    pub(super) fn current_opus_retry(
        &self,
        retry: Option<OpusCapacityRetry>,
        sequence: u64,
        deadline: Instant,
        capacity: Option<OutputCapacity>,
    ) -> Option<OpusCapacityRetry> {
        retry.filter(|retry| {
            retry.sequence == sequence
                && retry.deadline == deadline
                && self.opus_retry_owner(capacity) == Some(retry.owner)
        })
    }

    pub(super) fn ingest_opus_repeat(
        &mut self,
        word: u32,
        bytes: &[u8],
        tag: Option<AudioTag>,
        now: Instant,
        capacity: Option<OutputCapacity>,
    ) -> Arrival {
        let (Some(next), Some(deadline), Some(route)) =
            (self.next, self.deadline, self.measured_hold.route)
        else {
            return Arrival::Ignored;
        };
        let sequence = unwrap_sequence(u64::from(word & SEQUENCE_MASK), Some(next));
        let during_retry = sequence == next && now > deadline;
        if sequence < next
            || sequence - next >= OPUS_REPEAT_WINDOW as u64
            || (during_retry && (!self.schedule.waiting_for_output
                || self.current_opus_retry(self.schedule.opus_retry, sequence, deadline, capacity)
                    .is_none_or(|retry| now < retry.opened || now > retry.expires)))
            || !self.can_repeat_opus()
            || word & (SIGNAL | REPAIR | LONG_NEXT) != SIGNAL
            || self.blocks.iter().any(|block| block.sequence == sequence)
            || PrimaryFormat::Opus.slots(bytes) != Some(1)
            || !Decoder::valid_repeat_packet(bytes)
        {
            return Arrival::Ignored;
        }
        #[cfg(feature = "audio-latency")]
        let tag = tag.filter(|tag| tag.frame < FRAME_SAMPLES / CHANNELS);

        let slot = &mut self.opus_repeats[repeat_index(sequence)];
        if let Some(repeat) = slot
            .as_mut()
            .filter(|repeat| repeat.route == route && repeat.sequence == sequence)
        {
            // A later class of receipt cannot invalidate a higher-priority
            // copy. A buffered future observation alone earns no retry priority.
            if during_retry && (repeat.first_received <= deadline
                || self.schedule.opus_retry.is_some_and(|retry| {
                    now > retry.first_window_end
                        && retry.received.is_some_and(|received| received <= retry.first_window_end)
                }))
            {
                return Arrival::Ignored;
            }
            repeat.conflicting |= &repeat.data[..repeat.len] != bytes || repeat.tag != tag;
            if !during_retry || repeat.conflicting || repeat.during_retry {
                return Arrival::Ignored;
            }
            repeat.during_retry = true;
        } else {
            // Within the live window no two ordinals have the same index.
            let mut data = [0; MAX_PACKET];
            data[..bytes.len()].copy_from_slice(bytes);
            *slot = Some(OpusRepeat {
                sequence,
                route,
                first_received: now,
                data,
                len: bytes.len(),
                tag,
                conflicting: false,
                during_retry,
            });
        }
        if during_retry {
            // Only a newly qualified observation reaches here. Later identical
            // copies keep this timestamp and the original source expiry intact.
            self.schedule.opus_retry.as_mut().expect("validated capacity retry").received = Some(now);
        }
        Arrival::Repeat
    }

    pub(super) fn take_opus_repeat(
        &mut self,
        sequence: u64,
        deadline: Instant,
        ordinary_missing: bool,
        now: Instant,
        retry_capacity: Option<OutputCapacity>,
        pcm: &mut [i16; FRAME_SAMPLES],
    ) -> Option<Block> {
        let retry = self.schedule.opus_retry.take();
        // Keep the copy out of the native queue until the ordinary source decision.
        // A candidate never supplies future-packet FEC or opens a longer wait.
        let slot = &mut self.opus_repeats[repeat_index(sequence)];
        if slot
            .as_ref()
            .is_none_or(|repeat| repeat.sequence != sequence)
        {
            return None;
        }
        let repeat = slot.take().unwrap();
        if !ordinary_missing
            || repeat.conflicting
            || !self.can_repeat_opus()
            || self.measured_hold.route != Some(repeat.route)
        {
            return None;
        }
        let received = if repeat.during_retry {
            let retry = self.current_opus_retry(retry, sequence, deadline, retry_capacity)?;
            let received = retry.received?;
            // Both the packet and its ordinary Ready decision belong to this
            // uncommitted head, bounded by the expiry frozen on its first refusal.
            if received < retry.opened || now < received || now > retry.expires {
                return None;
            }
            received
        } else {
            (repeat.first_received <= deadline).then_some(repeat.first_received)?
        };
        self.decoder
            .decode_opus_repeat(
                &mut self.opus_repeat_decoder,
                &repeat.data[..repeat.len],
                pcm,
            )
            .then_some(Block {
                ingress: None,
                signal: true,
                delivery: Delivery::Repeat,
                format: PrimaryFormat::Opus,
                sequence,
                received,
                first_received: repeat.first_received,
                expires: deadline,
                repeat_decision_limit: None,
                slots: 1,
                next_slots: 1,
                data: {
                    let mut data = [0; linear::MAX_SOURCE];
                    data[..repeat.len].copy_from_slice(&repeat.data[..repeat.len]);
                    data
                },
                len: repeat.len,
                protected: false,
                tag: repeat.tag,
            })
    }

    fn can_repeat_opus(&self) -> bool {
        self.opus_repeat_ready
            && !self.fade_in
            && self.expected_slots == 1
            && !self.quiet.engaged()
            && self.open_source.is_none()
            && self.schedule.restart_history.is_none()
            && !self.schedule.awaiting_first_reader
    }
}

#[cfg(test)]
#[path = "opus_repeat_tests.rs"]
mod tests;
