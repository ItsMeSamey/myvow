use super::*;
use crate::silence_run::SilenceSpan;

// Stop feeding an idle output route when capture stops without closing the link.
// An ordinary checkpoint arrives several times within this interval.
const IDLE_TTL: Duration = Duration::from_millis(1100);
// A delayed checkpoint never causes unbounded decoding. Ordinarily a checkpoint
// promotes the speculative decoder in one swap without any re-decoding.
const MAX_PADDING: u64 = 112;

#[derive(Clone, Copy)]
struct Padding {
    at: u64,
    count: u64,
    shadow: bool,
    profile: (PrimaryFormat, u8),
}

#[derive(Clone, Copy)]
pub(super) struct Proof {
    pub(super) span: SilenceSpan,
    refreshed: Instant,
}

#[derive(Clone, Copy)]
struct Opening {
    first: u64,
    due: Instant,
    previous_output: Option<Instant>,
}

#[derive(Default)]
pub(super) struct QuietHistory {
    pub(super) spans: Vec<Proof>,
    // Idle output already supplied after the last certified source position.
    // Its playback clock may run ahead of capture. Only a subsequent certificate
    // can spend these intervals, never a useful primary.
    padding: Option<Padding>,
    parked: Option<u64>,
    // Before a newly awakened timeline is first published, an overtaken real
    // primary immediately preceding its certificate remains playable.
    opening: Option<Opening>,
    last_output: Option<Instant>,
    catchup_run: Option<u64>,
    // A real, canonical zero primary precedes suppression. If its following
    // notice is lost, do not retire future source positions during the wait.
    anticipated: Option<Proof>,
}

impl QuietHistory {
    pub(super) fn engaged(&self) -> bool {
        self.anticipated.is_some() || !self.spans.is_empty()
    }

    pub(super) fn anticipate(&mut self, sequence: u64, block: &Block, now: Instant, valid: bool) {
        self.anticipated = None;
        self.last_output = Some(now);
        if self
            .opening
            .is_some_and(|opening| sequence >= opening.first)
        {
            self.opening = None;
        }
        self.spans
            .retain(|p| p.span.end.saturating_add(MAX_READY_SLOTS as u64) >= sequence);
        if !valid || block.signal || block.protected || block.slots != 1 {
            return;
        }
        if let Some(unit_bytes) = canonical_unit(block.format, block.parts().primary()) {
            let next = sequence + 1;
            self.anticipated = Some(Proof {
                span: SilenceSpan {
                    first: next,
                    end: next,
                    format: block.format,
                    unit_bytes,
                },
                refreshed: now,
            });
        }
    }

    fn add(&mut self, span: SilenceSpan, now: Instant, floor: u64) -> bool {
        if self.spans.iter().any(|p| {
            p.span.first != span.first && p.span.first < span.end && span.first < p.span.end
        }) {
            return false;
        }
        if let Some(proof) = self.spans.iter_mut().find(|p| p.span.first == span.first) {
            if proof.span.format != span.format
                || proof.span.unit_bytes != span.unit_bytes
                || span.end <= proof.span.end
            {
                return false;
            }
            proof.span.end = span.end;
            proof.refreshed = now;
            return true;
        }
        self.spans
            .retain(|p| p.span.end.saturating_add(MAX_READY_SLOTS as u64) >= floor);
        if self.spans.len() >= MAX_READY_SLOTS {
            return false;
        }
        let index = self.spans.partition_point(|p| p.span.first < span.first);
        self.spans.insert(
            index,
            Proof {
                span,
                refreshed: now,
            },
        );
        true
    }

    // The reorder limit applies to ordinary packets. A long certified quiet
    // interval between queued original blocks consumes no packet storage.
    pub(super) fn bridges(&self, next: u64, sequence: u64, queued: usize) -> bool {
        if queued >= MAX_READY_SLOTS || self.spans.is_empty() {
            return false;
        }
        let quiet: u64 = self
            .spans
            .iter()
            .map(|p| {
                p.span
                    .end
                    .min(sequence)
                    .saturating_sub(p.span.first.max(next))
            })
            .sum();
        (sequence - next).saturating_sub(quiet) < MAX_REORDER
    }
}

pub(super) enum QuietPoll {
    Ordinary,
    Wait,
    Rendered,
}

// playback_capacity supplies a stable device generation and size only on the
// current playing route with no active recovery. Keep both identities.
fn quiet_reserve(capacity: Option<OutputCapacity>) -> Option<(u64, u64, usize, usize)> {
    let capacity = capacity?;
    let route = capacity.playing_route?;
    let (device, callback) = capacity.stable_callback?;
    let peak = capacity.callback_frames;
    if callback == 0 || callback > peak || peak > FRAME_SAMPLES / CHANNELS
        || capacity.staging_advance != 0
    {
        return None;
    }
    // Keep enough PCM for the largest request observed on the active route,
    // even when two recent full pulls have established a smaller current size.
    let reserve = crate::PLAYOUT_TARGET_FRAMES.max(crate::playout::paired_callback_reserve(peak));
    (capacity.route_frames >= reserve).then_some((route, device, callback, peak))
}

impl Playback {
    pub(crate) fn note_silence(&mut self, span: SilenceSpan, now: Instant) {
        if span.first >= span.end
            || !self
                .quiet
                .add(span, now, self.next.or(self.highest_received).unwrap_or(0))
        {
            return;
        }
        self.schedule.opus_retry = None;
        self.opus_repeats = std::array::from_fn(|_| None);
        self.opus_repeat_ready = false;
        self.apply_startup_silence(span.first, span.end);
        self.expire_pair_for_restart(now);
        self.quality.omit_silence(span.first, span.end, now);
        self.provisional.retain(|p| {
            if let Some(key) = p.repeat_rate {
                let rate = self.repeat_rates[usize::from(key)].as_mut().unwrap();
                if p.packet < span.end && span.first < p.packet.saturating_add(u64::from(rate.slots)) {
                    // Silence cannot redeem a previously proven transmitted repeat.
                    rate.live = false;
                }
                true
            } else {
                !(span.first..span.end).contains(&p.sequence)
            }
        });
        self.unconfirmed_tail
            .retain(|&(source, _)| !(span.first..span.end).contains(&source));
        if let Some((first, end)) = self.deadline_misses.pending {
            if span.first < end && first < span.end {
                self.deadline_misses.confirm_through(span.first);
                self.deadline_misses.end();
                if end > span.end {
                    self.deadline_misses.pending = Some((span.end, end));
                }
            }
        }
        // A reordered certificate can resolve outstanding accounting even after
        // a later original played. It cannot reopen the retired source timeline.
        if self
            .last_original_end
            .is_some_and(|played| played > span.end)
            || self
                .quiet
                .parked
                .is_some_and(|committed| span.end <= committed)
        {
            return;
        }
        if let (Some(next), Some(mut padded)) = (self.next, self.quiet.padding) {
            if next == padded.at && (span.first..span.end).contains(&next) {
                let first_real = self
                    .blocks
                    .iter()
                    .map(|b| b.sequence)
                    .filter(|&seq| seq >= next)
                    .min()
                    .unwrap_or(span.end);
                let matched = (span.end.min(first_real) - next).min(padded.count);
                padded.shadow &= padded.profile == (span.format, span.unit_bytes);
                if padded.shadow && matched == padded.count {
                    // The two decoders have the same origin. Every speculative
                    // step has now been confirmed and there is no overshoot.
                    std::mem::swap(&mut self.decoder, self.standby_decoder.as_mut().unwrap());
                } else {
                    for _ in 0..matched {
                        Self::decode_quiet(&mut self.decoder, span, &mut [0; FRAME_SAMPLES]);
                    }
                }
                self.next = Some(next + matched);
                if matched < padded.count {
                    self.quiet.catchup_run = Some(span.first);
                }
                padded.at += matched;
                padded.count -= matched;
                self.quiet.padding = (padded.count > 0).then_some(padded);
            }
        }
        if self.deadline.is_none() && self.blocks.is_empty() {
            let floor = self.stalled_after.as_ref().map(|p| p.next).or(self.next);
            if floor.is_some_and(|floor| floor > span.end && self.quiet.parked.is_none()) {
                // A speculative concealment cursor can pass an early resume.
                // Only this certificate ending at the returning source may
                // recover it; real originals have their own retirement floor.
                if !self
                    .stalled_after
                    .as_ref()
                    .is_some_and(|b| b.drained_concealment)
                {
                    return;
                }
            }
            // A real packet before this certificate can still arrive during
            // normal reorder hold. Preserve that opportunity even if the proof
            // covers hours. The decoder itself handles elapsed pure silence.
            let due = now + self.hold();
            self.quiet.catchup_run = Some(span.first);
            self.quiet.opening = Some(Opening {
                first: span.first,
                due,
                previous_output: self.quiet.last_output,
            });
            let committed = if self
                .stalled_after
                .as_ref()
                .is_some_and(|b| b.drained_concealment)
            {
                self.last_original_end
            } else {
                self.next
            };
            let initial = if self.quiet.last_output.is_none() && self.highest_received.is_none() {
                span.end - 1
            } else {
                span.first
            };
            self.next = Some(committed.unwrap_or(initial).clamp(span.first, span.end));
            self.deadline = Some(due);
            self.stalled_after = None;
            self.quiet.parked = None;
            self.quiet.padding = None;
        }
    }

    pub(super) fn admit_quiet_boundary(
        &mut self,
        sequence: u64,
        now: Instant,
        repeat: bool,
    ) -> bool {
        if !self.quiet.engaged() || repeat {
            return false;
        }
        if let Some(proof) = self
            .quiet
            .spans
            .iter()
            .find(|p| p.span.end == sequence)
            .copied()
        {
            if self.next.is_some_and(|next| next > sequence)
                && self
                    .last_original_end
                    .is_none_or(|end| end <= proof.span.first)
                && self.highest_received.is_none_or(|seen| seen <= sequence)
            {
                // All idle notices may have been lost. Local concealment may
                // then have advanced beyond the first resumed packet. Retire
                // any open standby before recovering this still-unheard source.
                if self.finish_standby_for_restart(now) {
                    return true;
                }
                self.finish_startup_prefix();
                Self::decode_quiet(&mut self.decoder, proof.span, &mut [0; FRAME_SAMPLES]);
                self.next = Some(sequence);
                self.deadline = Some(now + self.hold());
                self.stalled_after = None;
                self.concealed = 0;
                self.fade_in = false;
            }
        }
        if self.quiet.opening.is_some_and(|opening| {
            now <= opening.due
                && sequence < opening.first
                && opening.first - sequence <= MAX_REORDER
        }) && self.next.is_some_and(|next| sequence < next)
            && self
                .last_original_end
                .is_none_or(|committed| sequence >= committed)
        {
            self.next = Some(sequence);
        }
        if self.quiet.parked.is_some_and(|end| sequence >= end) {
            self.deadline = Some(now + self.hold());
            self.quiet.parked = None;
        }
        false
    }

    fn decode_quiet(
        decoder: &mut PrimaryDecoder,
        span: SilenceSpan,
        pcm: &mut [i16; FRAME_SAMPLES],
    ) -> bool {
        if span.format == PrimaryFormat::Opus {
            let (packet, length) = opus_quiet_packet(span.unit_bytes).expect("validated Opus profile");
            return decoder.decode_original(span.format, &packet[..length], pcm) == 1;
        }
        let mut encoded = [0; MAX_PACKET];
        let minimum = span
            .format
            .minimum_lc3_bytes()
            .expect("validated LC3 silence profile");
        let size = silence::expand(&[span.unit_bytes], minimum, &mut encoded)
            .expect("validated canonical LC3 unit size");
        decoder.decode_original(span.format, &encoded[..size], pcm) == 1
    }

    /// A scheduler or output device may have slept through a long certified
    /// pause. Do not replay that wall-clock interval ahead of queued audio.
    /// The pinned 10 ms LC3 decoder keeps a three-frame synthesis history
    /// (current plus 20 ms). Each canonical unit has zero spectrum, no pitch
    /// filter, and suspends PLC without advancing its noise generator. After
    /// two full cycles the same input returns to the same history phase.
    /// Check the whole decoded warm-up: even one nonzero overlap sample must
    /// still be published by the ordinary path.
    fn elapse_quiet(&mut self, proof: Proof, next: u64, deadline: Instant, now: Instant) -> bool {
        if !proof.span.format.is_lc3() {
            return false;
        }
        const CYCLE: u64 = 3;
        const WARM: u64 = 2 * CYCLE;
        let until_end = (proof.refreshed + self.hold()).saturating_duration_since(now);
        let future = until_end.as_nanos().div_ceil(FRAME_TIME.as_nanos()) as u64;
        let first_real = self
            .blocks
            .iter()
            .map(|b| b.sequence)
            .min()
            .unwrap_or(proof.span.end);
        let limit = proof.span.end.saturating_sub(future).min(first_real);
        let overdue = now.saturating_duration_since(deadline).as_nanos() / FRAME_TIME.as_nanos();
        let overdue = u64::try_from(overdue).unwrap_or(u64::MAX);
        let elapsed = limit.saturating_sub(next).min(overdue) / CYCLE * CYCLE;
        if elapsed < WARM || self.quiet.padding.is_some() {
            return false;
        }
        if self.standby_decoder.is_none() {
            self.standby_decoder = PrimaryDecoder::new().ok();
        }
        let Some(shadow) = self.standby_decoder.as_mut() else {
            return false;
        };
        if !self.decoder.copy_lc3_state_to(shadow) {
            return false;
        }
        let mut pcm = [0; FRAME_SAMPLES];
        for _ in 0..WARM {
            Self::decode_quiet(shadow, proof.span, &mut pcm);
            if pcm.iter().any(|&sample| sample != 0) {
                return false;
            }
        }
        std::mem::swap(&mut self.decoder, shadow);
        self.quiet.catchup_run = Some(proof.span.first);
        self.next = Some(next + elapsed);
        self.deadline = Some(deadline + Duration::from_millis(elapsed * 10));
        self.concealed = 0;
        self.fade_in = false;
        true
    }

    pub(super) fn resumed_source_due(&self, next: u64, deadline: Instant) -> Instant {
        if self.open_source.is_some() || self.parked_cue().is_some() {
            return deadline;
        }
        let Some(proof) = self.quiet.spans.iter().find(|p| p.span.end == next) else {
            return deadline;
        };
        let Some(first) = self
            .blocks
            .iter()
            .filter(|b| b.sequence >= next && b.sequence - next < MAX_REORDER)
            .min_by_key(|b| b.sequence)
        else {
            return deadline;
        };
        // If the first returning primary was lost, its neighbor can carry the
        // closure and repair. Work back in source time from that actual receipt.
        let offset = FRAME_TIME * (first.sequence - next) as u32;
        let Some(received) = first.first_received.checked_sub(offset) else {
            return deadline;
        };
        if self.quiet.catchup_run != Some(proof.span.first) && deadline >= received {
            return deadline;
        }
        // Catch-up ends on the real capture clock. Punctual tagged quiet and
        // a rest received ahead in a burst keep their scheduled cadence.
        deadline.max((received + self.hold()).min(first.expires))
    }

    fn overdue_opus_quiet(&self, proof: Proof, deadline: Instant, now: Instant) -> bool {
        if proof.span.format != PrimaryFormat::Opus || self.quiet.padding.is_some()
            || deadline + FRAME_TIME > now || proof.refreshed + self.hold() > now
        {
            return false;
        }
        self.blocks.iter().min_by_key(|b| b.sequence).is_some_and(|first| {
            first.sequence == proof.span.end
                && first.format == PrimaryFormat::Opus && first.slots == 1
                && first.signal && matches!(first.delivery, Delivery::Original)
                // A closure received ahead of the source cadence can describe
                // an intentional rest, even if this decode worker wakes late.
                && deadline + FRAME_TIME <= first.first_received && now <= first.expires
                && Decoder::valid_repeat_packet(first.parts().primary())
        })
    }

    pub(super) fn render_quiet<Owner>(
        &mut self,
        now: Instant,
        deadline: Instant,
        next: u64,
        snapshot: &mut impl FnMut() -> (Owner, Option<OutputCapacity>),
        output: &mut impl FnMut(
            Owner,
            &[i16],
            bool,
            usize,
            Option<AudioTag>,
            OutputState,
        ) -> Option<u64>,
    ) -> QuietPoll {
        if self.open_source.is_some()
            || self.parked_cue().is_some()
            || self.blocks.iter().any(|b| b.sequence == next)
        {
            self.quiet.padding = None;
            return QuietPoll::Ordinary;
        }
        let Some(proof) = self
            .quiet
            .spans
            .iter()
            .rev()
            .find(|p| p.span.first <= next && next <= p.span.end)
            .or_else(|| {
                self.quiet
                    .anticipated
                    .as_ref()
                    .filter(|p| p.span.end == next)
            })
        else {
            self.quiet.padding = None;
            return QuietPoll::Ordinary;
        };
        let proof = *proof;
        let span = proof.span;
        let padding = next == span.end;
        if padding && !self.blocks.is_empty() {
            // There may be real losses between the certified end and the first
            // queued packet. They retain their normal repair opportunity.
            self.quiet.padding = None;
            return QuietPoll::Ordinary;
        }
        let unannounced = span.first == span.end;
        let budget = if unannounced {
            u64::from(MAX_CONCEAL)
        } else {
            MAX_PADDING
        };
        if padding
            && (now.saturating_duration_since(proof.refreshed) >= IDLE_TTL
                || self.quiet.padding.is_some_and(|p| p.count >= budget))
        {
            self.quiet.parked = Some(next);
            self.deadline = None;
            return QuietPoll::Wait;
        }
        if now < deadline {
            return QuietPoll::Wait;
        }
        let deadline = if let Some(opening) = self
            .quiet
            .opening
            .filter(|o| o.first == span.first && now >= o.due)
        {
            self.quiet.opening = None;
            let resumed = opening
                .previous_output
                .map_or(deadline, |at| deadline.min(at + FRAME_TIME));
            self.deadline = Some(resumed);
            resumed
        } else {
            deadline
        };
        if !padding && self.elapse_quiet(proof, next, deadline, now) {
            return QuietPoll::Rendered;
        }
        let (owner, capacity) = snapshot();
        if padding
            && unannounced
            && capacity.is_some_and(|c| c.callback_frames == 0 && c.playing_route.is_none())
        {
            // Keep room for the next real packet while nobody has started
            // consuming output. A primary or certificate can reopen playout.
            self.quiet.parked = Some(next);
            self.deadline = None;
            return QuietPoll::Wait;
        }
        let frames = FRAME_SAMPLES / CHANNELS;
        if capacity.is_some_and(|c| {
            c.writable_frames < frames || c.route_frames.saturating_add(frames) > OUTPUT_CEILING
        }) {
            self.schedule.wake = Some(now + crate::ACTIVE_RECEIVE_WAIT);
            return QuietPoll::Wait;
        }
        let mut pcm = [0i16; FRAME_SAMPLES];
        let mut elapsed = false;
        if !padding {
            let decoded = Self::decode_quiet(&mut self.decoder, span, &mut pcm);
            // Keep every Opus predictor step. An exact dictionary packet can
            // still contain overlap or comfort noise from the preceding note.
            elapsed = decoded && self.overdue_opus_quiet(proof, deadline, now)
                && pcm.iter().all(|&sample| sample == 0)
                && quiet_reserve(capacity).is_some_and(|scope| {
                    // A callback can drain the reserve or a new device can
                    // take over during decode. An ordinary write still uses
                    // the original publication owner if this check fails.
                    quiet_reserve(snapshot().1) == Some(scope)
                });
            self.next = Some(next + 1);
            self.fade_in = false;
        } else {
            let mut padded = self
                .quiet
                .padding
                .filter(|p| p.at == next)
                .unwrap_or_else(|| {
                    if self.standby_decoder.is_none() {
                        self.standby_decoder = PrimaryDecoder::new().ok();
                    }
                    let shadow = self
                        .standby_decoder
                        .as_mut()
                        .is_some_and(|shadow| self.decoder.copy_quiet_state_to(shadow));
                    Padding {
                        at: next,
                        count: 0,
                        shadow,
                        profile: (span.format, span.unit_bytes),
                    }
                });
            if padded.shadow {
                Self::decode_quiet(self.standby_decoder.as_mut().unwrap(), span, &mut pcm);
            }
            padded.count += 1;
            self.quiet.padding = Some(padded);
        }
        if elapsed {
            self.quiet.catchup_run = Some(span.first);
            self.decode_evidence.retired_silent_frames += frames as u64;
        } else {
            self.quiet.last_output = Some(now);
            output(
                owner,
                &pcm,
                // An unverified future interval is fallback audio. It counts as
                // neither received data nor a proven packet loss.
                padding,
                0,
                None,
                OutputState {
                    buffered: false,
                    interrupts_clean_playback: padding,
                    measured_recovery: None,
                    timing_recovery: 0,
                },
            );
        }
        self.schedule.protection = None;
        self.schedule.original_frontier = None;
        self.concealed = 0;
        self.expected_slots = 1;
        // Never enqueue a catch-up burst of placeholders after a delayed worker.
        self.deadline = Some(if padding {
            (deadline + FRAME_TIME).max(now + FRAME_TIME / 2)
        } else {
            deadline + FRAME_TIME
        });
        QuietPoll::Rendered
    }
}

#[cfg(test)]
#[path = "opus_quiet_retirement_tests.rs"]
mod opus_quiet_retirement_tests;

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn packet(
        sequence: u64,
        signal: bool,
        plan: PrimaryEncoding,
        encoder: &mut PrimaryEncoder,
    ) -> Vec<u8> {
        let mut input = [0; FRAME_SAMPLES];
        if signal {
            for (frame, pair) in input.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                pair[0] = (13_000.0 * (frame as f32 * 0.21).sin()) as i16;
                pair[1] = (-9_000.0 * (frame as f32 * 0.037).cos()) as i16;
            }
        }
        let mut encoded = [0; MAX_PACKET];
        let n = encoder.encode(&input, plan, &mut encoded).unwrap();
        [
            typed_header(sequence, signal, 1, plan.format, false).as_slice(),
            &encoded[..n],
        ]
        .concat()
    }

    pub(super) fn render(playback: &mut Playback, now: Instant) -> Vec<i16> {
        let mut samples = Vec::new();
        playback.drain(now, |pcm, _| samples.extend_from_slice(pcm));
        samples
    }

    #[test]
    fn an_overshooting_output_clock_never_changes_the_resumed_native_samples() {
        for rate in [24_000, 64_000] {
            for confirmed in [1, 3, 8, 17] {
                let start = Instant::now();
                let plan = PrimaryEncoding::new(rate, 1);
                let mut encoder = PrimaryEncoder::new().unwrap();
                let mut baseline = Playback::new(PrimaryDecoder::new().unwrap(), start);
                let mut sparse = Playback::new(PrimaryDecoder::new().unwrap(), start);
                let mut unit = None;
                for i in 0..12 {
                    let bytes = packet(i, i < 3, plan, &mut encoder);
                    let at = start + FRAME_TIME * i as u32;
                    for rx in [&mut baseline, &mut sparse] {
                        rx.ingest(&bytes, at);
                        render(rx, at + JITTER_HOLD);
                    }
                    unit = canonical_unit(plan.format, &bytes[HEADER..]);
                }
                let mut span = SilenceSpan {
                    first: 12,
                    end: 13,
                    format: plan.format,
                    unit_bytes: unit.unwrap(),
                };
                sparse.note_silence(span, start + FRAME_TIME * 12);
                let end = 12 + confirmed;
                for i in 12..end {
                    let bytes = packet(i, false, plan, &mut encoder);
                    let at = start + FRAME_TIME * i as u32;
                    baseline.ingest(&bytes, at);
                    render(&mut baseline, at + JITTER_HOLD);
                }
                // Thirteen additional physical silence callbacks arrive before
                // the sender announces where it actually resumed.
                for i in 12..end + 13 {
                    render(&mut sparse, start + FRAME_TIME * i as u32 + JITTER_HOLD);
                }
                let resumed = packet(end, true, plan, &mut encoder);
                let at = start + FRAME_TIME * end as u32;
                assert_eq!(
                    baseline.ingest(&resumed, at),
                    Arrival::Accepted { signal: true }
                );
                let expected = render(&mut baseline, at + JITTER_HOLD);
                span.end = end;
                let late = at + FRAME_TIME * 13;
                sparse.note_silence(span, late);
                assert_eq!(
                    sparse.ingest(&resumed, late),
                    Arrival::Accepted { signal: true }
                );
                let actual = render(&mut sparse, late + JITTER_HOLD);
                assert!(expected.iter().any(|&v| v != 0));
                assert_eq!(actual, expected, "rate {rate}, confirmed {confirmed}");
                assert_eq!(sparse.take_lost_packets(), 0);
            }
        }
    }

    #[test]
    fn a_closed_range_across_wrap_keeps_queued_audio_and_an_earlier_reordered_original() {
        let start = Instant::now();
        let plan = PrimaryEncoding::new(64_000, 1);
        let mut encoder = PrimaryEncoder::new().unwrap();
        let mut rx = Playback::new(PrimaryDecoder::new().unwrap(), start);
        let first = SEQUENCE_MODULUS - 2;
        let seed = packet(first - 2, true, plan, &mut encoder);
        let before = packet(first - 1, true, plan, &mut encoder);
        let after = packet(first + 4, true, plan, &mut encoder);
        rx.ingest(&seed, start);
        rx.note_silence(
            SilenceSpan {
                first,
                end: first + 4,
                format: plan.format,
                unit_bytes: 40,
            },
            start,
        );
        for bytes in [&after, &before] {
            assert_eq!(rx.ingest(bytes, start), Arrival::Accepted { signal: true });
        }
        assert_eq!(rx.blocks.len(), 3);
        for i in 0..7 {
            render(&mut rx, start + JITTER_HOLD + FRAME_TIME * i);
        }
        assert_eq!(rx.last_original_end, Some(first + 5));
        let decoded = rx.take_decode_evidence();
        assert_eq!(
            decoded.original_frames,
            3 * (FRAME_SAMPLES / CHANNELS) as u64
        );
        assert_eq!(decoded.reorder_discarded_slots, 0);
        assert_eq!(rx.take_lost_packets(), 0);
    }

    #[test]
    fn burst_arrivals_cannot_shorten_the_rest_before_a_resumed_program() {
        let start = Instant::now();
        let plan = PrimaryEncoding::new(64_000, 1);
        let mut encoder = PrimaryEncoder::new().unwrap();
        let mut baseline = Playback::new(PrimaryDecoder::new().unwrap(), start);
        let mut sparse = Playback::new(PrimaryDecoder::new().unwrap(), start);
        let first = 32;
        let mut quiet_unit = None;
        for i in 0..first {
            let bytes = packet(i, i < 2, plan, &mut encoder);
            let at = start + FRAME_TIME * i as u32;
            for rx in [&mut baseline, &mut sparse] {
                rx.ingest(&bytes, at);
                render(rx, at + JITTER_HOLD);
            }
            quiet_unit = canonical_unit(plan.format, &bytes[HEADER..]);
        }
        // A burst carries a ten-slot rest and its next real primary before the
        // first quiet slot is due. Each on-time callback must still get its rest.
        let quiet_unit =
            quiet_unit.expect("plain boundary must be canonical before entering sparse silence");
        let end = first + 10;
        let arrived = start + FRAME_TIME * first as u32;
        for i in first..end {
            let bytes = packet(i, false, plan, &mut encoder);
            assert_eq!(
                canonical_unit(plan.format, &bytes[HEADER..]),
                Some(quiet_unit)
            );
            baseline.ingest(&bytes, arrived);
        }
        let resumed = packet(end, true, plan, &mut encoder);
        let span = SilenceSpan {
            first,
            end,
            format: plan.format,
            unit_bytes: quiet_unit,
        };
        sparse.note_silence(span, arrived);
        for rx in [&mut baseline, &mut sparse] {
            rx.ingest(&resumed, arrived);
        }
        for i in first..=end {
            let at = start + JITTER_HOLD + FRAME_TIME * i as u32;
            let ordinary = render(&mut baseline, at);
            let actual = render(&mut sparse, at);
            assert_eq!(actual.len(), FRAME_SAMPLES);
            assert_eq!(actual, ordinary, "source {i} of burst");
        }
    }

    #[test]
    fn a_dormant_receiver_accepts_a_useful_packet_overtaken_by_its_later_proof() {
        let start = Instant::now();
        let plan = PrimaryEncoding::new(64_000, 1);
        let mut encoder = PrimaryEncoder::new().unwrap();
        let mut rx = Playback::new(PrimaryDecoder::new().unwrap(), start);
        let seed = packet(0, true, plan, &mut encoder);
        rx.ingest(&seed, start);
        for i in 0..10 {
            render(&mut rx, start + JITTER_HOLD + FRAME_TIME * i);
        }
        assert!(rx.deadline.is_none());
        let wake = start + Duration::from_secs(8);
        let before = packet(8, true, plan, &mut encoder);
        let after = packet(60, true, plan, &mut encoder);
        rx.note_silence(
            SilenceSpan {
                first: 9,
                end: 60,
                format: plan.format,
                unit_bytes: 40,
            },
            wake,
        );
        rx.ingest(&after, wake);
        assert_eq!(
            rx.ingest(&before, wake + Duration::from_millis(1)),
            Arrival::Accepted { signal: true }
        );
        assert!(render(&mut rx, wake + JITTER_HOLD).iter().any(|&s| s != 0));
        assert_eq!(rx.last_original_end, Some(9));
    }

    #[test]
    fn a_late_resume_never_conceals_its_successors_before_capture_sends_them() {
        let start = Instant::now();
        let plan = PrimaryEncoding::new(64_000, 1);
        let mut encoder = PrimaryEncoder::new().unwrap();
        let mut rx = Playback::new(PrimaryDecoder::new().unwrap(), start);
        let boundary = packet(0, false, plan, &mut encoder);
        rx.ingest(&boundary, start);
        let unit_bytes = canonical_unit(plan.format, &boundary[HEADER..]).unwrap();
        // All standalone notices are lost. Source clock advances only 40 slots
        // in 700 ms; the physical reader would otherwise be 300 ms ahead.
        for i in 0..70 {
            render(&mut rx, start + JITTER_HOLD + FRAME_TIME * i);
        }
        let wake = start + FRAME_TIME * 70;
        let end = 40;
        rx.note_silence(
            SilenceSpan {
                first: 1,
                end,
                format: plan.format,
                unit_bytes,
            },
            wake,
        );
        for index in 0..4 {
            let sequence = end + u64::from(index);
            let at = wake + FRAME_TIME * index;
            let bytes = packet(sequence, true, plan, &mut encoder);
            assert_eq!(
                rx.ingest(&bytes, at),
                Arrival::Accepted { signal: true },
                "source {sequence}"
            );
            render(&mut rx, at + JITTER_HOLD);
            render(&mut rx, at + JITTER_HOLD + Duration::from_millis(1));
            assert_eq!(
                rx.next,
                Some(sequence + 1),
                "cursor advanced before the next capture"
            );
        }
        assert_eq!(rx.last_original_end, Some(end + 4));
    }

    #[test]
    fn a_lost_first_resumed_packet_leaves_the_next_repair_and_capture_on_the_live_clock() {
        let start = Instant::now();
        let plan = PrimaryEncoding::new(64_000, 1);
        let mut encoder = PrimaryEncoder::new().unwrap();
        let mut rx = Playback::new(PrimaryDecoder::new().unwrap(), start);
        let boundary = packet(0, false, plan, &mut encoder);
        let unit_bytes = canonical_unit(plan.format, &boundary[HEADER..]).unwrap();
        rx.ingest(&boundary, start);
        for i in 0..70 {
            render(&mut rx, start + JITTER_HOLD + FRAME_TIME * i);
        }
        let wake = start + FRAME_TIME * 70;
        let end = 40;
        let _missing = packet(end, true, plan, &mut encoder);
        let second = wake + FRAME_TIME;
        rx.note_silence(
            SilenceSpan {
                first: 1,
                end,
                format: plan.format,
                unit_bytes,
            },
            second,
        );
        for i in 1..5 {
            let seq = end + u64::from(i);
            let at = wake + FRAME_TIME * i;
            assert_eq!(
                rx.ingest(&packet(seq, true, plan, &mut encoder), at),
                Arrival::Accepted { signal: true },
                "source {seq}"
            );
            render(&mut rx, at + JITTER_HOLD);
            render(&mut rx, at + JITTER_HOLD + Duration::from_millis(1));
            assert_eq!(
                rx.next,
                Some(seq + 1),
                "cursor advanced past a subsequent capture"
            );
        }
        rx.finalize_missing(wake + FRAME_TIME * 5 + LATE_GRACE);
        assert_eq!(
            rx.take_lost_packets(),
            1,
            "only the genuinely lost first primary"
        );
    }

    #[test]
    fn a_worker_sleeping_through_hours_of_silence_resumes_in_a_bounded_number_of_turns() {
        for park in [false, true] {
            let start = Instant::now();
            let plan = PrimaryEncoding::new(64_000, 1);
            let mut encoder = PrimaryEncoder::new().unwrap();
            let mut rx = Playback::new(PrimaryDecoder::new().unwrap(), start);
            let seed = packet(0, false, plan, &mut encoder);
            rx.ingest(&seed, start);
            render(&mut rx, start + JITTER_HOLD);
            let unit_bytes = canonical_unit(plan.format, &seed[HEADER..]).unwrap();
            let mut span = SilenceSpan {
                first: 1,
                end: 2,
                format: plan.format,
                unit_bytes,
            };
            rx.note_silence(span, start + FRAME_TIME);
            render(&mut rx, start + FRAME_TIME + JITTER_HOLD);
            if park {
                render(&mut rx, start + IDLE_TTL + FRAME_TIME);
                assert!(rx.deadline.is_none());
            }
            let elapsed = Duration::from_secs(8 * 3600);
            let wake = start + elapsed;
            span.end = 1 + (elapsed.as_millis() / FRAME_TIME.as_millis()) as u64;
            rx.note_silence(span, wake);
            let signal = packet(span.end, true, plan, &mut encoder);
            assert_eq!(rx.ingest(&signal, wake), Arrival::Accepted { signal: true });
            let mut heard = false;
            for i in 0..5 {
                heard |= render(&mut rx, wake + JITTER_HOLD + FRAME_TIME * i)
                    .iter()
                    .any(|&s| s != 0);
            }
            assert!(heard);
            assert_eq!(rx.last_original_end, Some(span.end + 1));
            assert_eq!(rx.take_lost_packets(), 0);
        }
    }
}
