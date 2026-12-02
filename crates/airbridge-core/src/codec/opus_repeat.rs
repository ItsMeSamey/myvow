use super::*;

pub(crate) fn is_opus_record(body: &[u8]) -> bool {
    body.first_chunk::<HEADER>()
        .and_then(|header| PrimaryFormat::from_header(u32::from_le_bytes(*header)))
        == Some(PrimaryFormat::Opus)
}

pub(super) struct OpusRepeat {
    block: Block,
    route: u64,
    conflicting: bool,
}

impl Playback {
    pub(super) fn ingest_opus_repeat(
        &mut self,
        word: u32,
        bytes: &[u8],
        tag: Option<AudioTag>,
        now: Instant,
    ) -> Arrival {
        let (Some(next), Some(deadline), Some(route)) =
            (self.next, self.deadline, self.measured_hold.route)
        else {
            return Arrival::Ignored;
        };
        let sequence = unwrap_sequence(u64::from(word & SEQUENCE_MASK), Some(next));
        if sequence != next
            || now > deadline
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

        if let Some(repeat) = self
            .opus_repeat
            .as_mut()
            .filter(|repeat| repeat.route == route && repeat.block.sequence == sequence)
        {
            repeat.conflicting |=
                repeat.block.parts().primary() != bytes || repeat.block.tag != tag;
            return Arrival::Ignored;
        }
        let mut data = [0; MAX_PACKET];
        data[..bytes.len()].copy_from_slice(bytes);
        self.opus_repeat = Some(OpusRepeat {
            block: Block {
                signal: true,
                delivery: Delivery::Repeat,
                format: PrimaryFormat::Opus,
                sequence,
                received: now,
                first_received: now,
                expires: deadline,
                repeat_decision_limit: None,
                slots: 1,
                next_slots: 1,
                data,
                len: bytes.len(),
                protected: false,
                tag,
            },
            route,
            conflicting: false,
        });
        Arrival::Repeat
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
        let repeat = self.opus_repeat.take()?;
        if !ordinary_missing
            || repeat.conflicting
            || !self.can_repeat_opus()
            || self.measured_hold.route != Some(repeat.route)
            || repeat.block.sequence != sequence
            || repeat.block.received > deadline
        {
            return None;
        }
        self.decoder
            .decode_opus_repeat(
                &mut self.opus_repeat_decoder,
                repeat.block.parts().primary(),
                pcm,
            )
            .then_some(repeat.block)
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
