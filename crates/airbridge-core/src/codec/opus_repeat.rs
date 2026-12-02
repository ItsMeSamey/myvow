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
    received: Instant,
    data: [u8; MAX_PACKET],
    len: usize,
    tag: Option<AudioTag>,
    #[cfg(feature = "audio-latency")]
    presentation: Option<crate::latency::PresentationCommitment>,
    conflicting: bool,
}

fn repeat_index(sequence: u64) -> usize {
    (sequence % OPUS_REPEAT_WINDOW as u64) as usize
}

impl Playback {
    pub(super) fn ingest_opus_repeat(
        &mut self,
        word: u32,
        bytes: &[u8],
        tag: Option<AudioTag>,
        now: Instant,
        #[cfg(feature = "audio-latency")]
        presentation: Option<crate::latency::PresentationCommitment>,
    ) -> Arrival {
        let (Some(next), Some(deadline), Some(route)) =
            (self.next, self.deadline, self.measured_hold.route)
        else {
            return Arrival::Ignored;
        };
        let sequence = unwrap_sequence(u64::from(word & SEQUENCE_MASK), Some(next));
        if sequence < next
            || sequence - next >= OPUS_REPEAT_WINDOW as u64
            || (sequence == next && now > deadline)
            || !self.can_repeat_opus()
            || word & (SIGNAL | REPAIR | LONG_NEXT) != SIGNAL
            || self.blocks.iter().any(|block| block.sequence == sequence)
            || PrimaryFormat::Opus.slots(bytes) != Some(1)
            || !Decoder::valid_repeat_packet(bytes)
        {
            return Arrival::Ignored;
        }
        #[cfg(feature = "audio-latency")]
        let tag = tag.filter(|tag| tag.frame < FRAME_SAMPLES / CHANNELS).map(|mut tag| {
            tag.commitment = presentation;
            tag
        });

        let slot = &mut self.opus_repeats[repeat_index(sequence)];
        if let Some(repeat) = slot
            .as_mut()
            .filter(|repeat| repeat.route == route && repeat.sequence == sequence)
        {
            repeat.conflicting |= &repeat.data[..repeat.len] != bytes
                || !same_optional_audio_tag(repeat.tag, tag);
            return Arrival::Ignored;
        }
        // Within the live window no two ordinals have the same index.
        // A retired ordinal at this index can be overwritten.
        let mut data = [0; MAX_PACKET];
        data[..bytes.len()].copy_from_slice(bytes);
        *slot = Some(OpusRepeat {
            sequence,
            route,
            received: now,
            data,
            len: bytes.len(),
            tag,
            #[cfg(feature = "audio-latency")]
            presentation,
            conflicting: false,
        });
        Arrival::Repeat
    }

    #[cfg(feature = "audio-latency")]
    pub(super) fn matching_opus_repeat_presentation(
        &self,
        sequence: u64,
        bytes: &[u8],
    ) -> Option<Option<crate::latency::PresentationCommitment>> {
        // This preserves first-admission timing ownership, not repeat eligibility.
        // Even a subsequently conflicted/late copy cannot give the same native
        // source a newer commitment. Native audio still follows its usual path.
        self.opus_repeats[repeat_index(sequence)].as_ref()
            .filter(|repeat| repeat.sequence == sequence
                && self.measured_hold.route == Some(repeat.route)
                && &repeat.data[..repeat.len] == bytes)
            .map(|repeat| repeat.presentation)
    }

    pub(super) fn take_opus_repeat(
        &mut self,
        sequence: u64,
        deadline: Instant,
        ordinary_missing: bool,
        pcm: &mut [i16; FRAME_SAMPLES],
    ) -> Option<Block> {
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
            || repeat.received > deadline
        {
            return None;
        }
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
                received: repeat.received,
                first_received: repeat.received,
                expires: deadline,
                repeat_decision_limit: None,
                slots: 1,
                next_slots: 1,
                data: repeat.data,
                len: repeat.len,
                protected: false,
                tag: repeat.tag,
                #[cfg(feature = "audio-latency")]
                presentation: repeat.presentation,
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
