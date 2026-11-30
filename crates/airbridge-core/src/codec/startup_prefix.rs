use super::*;

// The first UDP original selects a provisional origin. Before its first source
// decision, contiguous originals can extend that origin without another hold.
pub(super) struct StartupPrefix {
    head: u64,
    due: Instant,
    pending: Vec<Block>,
}

impl StartupPrefix {
    pub(super) fn new(sequence: u64, due: Instant) -> Self {
        Self {
            head: sequence,
            due,
            pending: Vec::new(),
        }
    }
}

impl Playback {
    pub(super) fn admit_startup_original(
        &self,
        sequence: u64,
        slots: u8,
        next_slots: u8,
        now: Instant,
        capacity: Option<OutputCapacity>,
    ) -> bool {
        let Some(prefix) = &self.schedule.startup_prefix else {
            return false;
        };
        let end = sequence + u64::from(slots);
        if self.next != Some(prefix.head)
            || end > prefix.head
            || now > prefix.due
            || self
                .quiet
                .spans
                .iter()
                .any(|proof| proof.span.first < prefix.head && sequence < proof.span.end)
            || self.open_source.is_some()
            || self.parked_cue().is_some()
            || !self
                .blocks
                .iter()
                .any(|b| b.sequence == prefix.head && matches!(b.delivery, Delivery::Original))
        {
            return false;
        }
        let (earliest, first_slots) = prefix
            .pending
            .iter()
            .map(|b| (b.sequence, b.slots))
            .fold((sequence, slots), std::cmp::min);
        let limit = capacity.map_or(MAX_REORDER, |room| {
            let available = (READY_FRAMES + OUTPUT_CEILING).saturating_sub(room.route_frames);
            MAX_REORDER.min((available / (FRAME_SAMPLES / CHANNELS)) as u64)
        });
        let spacing = FRAME_TIME + DEADLINE_CORRECTION + frame_duration(SLEW_FRAMES);
        self.blocks.iter().chain(&prefix.pending).all(|b| {
            let other_end = b.sequence + u64::from(b.slots);
            let span = other_end - earliest.min(b.sequence);
            span <= limit
                && (end <= b.sequence || other_end <= sequence)
                && (end != b.sequence || next_slots == b.slots)
                && (other_end != sequence || b.next_slots == slots)
                && prefix.due
                    + spacing * b.sequence.saturating_sub(earliest) as u32
                    + FRAME_TIME * u32::from(b.slots.saturating_sub(first_slots))
                    <= b.expires
        })
    }

    pub(super) fn queue_startup_original(&mut self, incoming: Block) {
        let prefix = self.schedule.startup_prefix.as_mut().unwrap();
        self.quality
            .observe_startup_original(incoming.sequence, incoming.slots, incoming.received);
        if incoming.sequence + u64::from(incoming.slots) != prefix.head {
            prefix.pending.push(incoming);
            return;
        }
        prefix.head = incoming.sequence;
        self.blocks.push(incoming);
        while let Some(i) = prefix
            .pending
            .iter()
            .position(|b| b.sequence + u64::from(b.slots) == prefix.head)
        {
            let earlier = prefix.pending.swap_remove(i);
            prefix.head = earlier.sequence;
            self.blocks.push(earlier);
        }
        self.next = Some(prefix.head);
    }

    pub(super) fn apply_startup_silence(&mut self, first: u64, end: u64) {
        let Some(prefix) = &mut self.schedule.startup_prefix else {
            return;
        };
        if first >= prefix.head {
            return;
        }
        // A parked original can join only through consecutive real source
        // units. A new declaration closes paths that cross its quiet interval.
        prefix.pending.retain(|b| {
            if b.sequence >= end {
                return true;
            }
            self.decode_evidence.reorder_discarded_slots += u64::from(b.slots);
            false
        });
    }

    pub(super) fn finish_startup_prefix(&mut self) {
        if let Some(prefix) = self.schedule.startup_prefix.take() {
            // An unbridged prefix cannot delay the established source. Account
            // for its units explicitly when the first decision closes the gap.
            self.decode_evidence.reorder_discarded_slots += prefix
                .pending
                .iter()
                .map(|b| u64::from(b.slots))
                .sum::<u64>();
        }
    }
}
