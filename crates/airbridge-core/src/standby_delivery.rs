use crate::codec::{AudioTag, FRAME_SAMPLES, OutputState, StandbyOutput};
use crate::standby::{Ticket, Winner};
use crate::{Shared, playout};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

#[cfg(feature = "audio-latency")]
#[derive(Default)]
struct StandbyMark {
    ticket_generation: AtomicU64,
    delivery_generation: AtomicU64,
    source: crate::latency::TagSlot,
}

#[derive(Default)]
pub(crate) struct DeliveryState {
    exposed: AtomicBool,
    #[cfg(feature = "audio-latency")]
    mark_activity: AtomicU64,
    generation: AtomicU64,
    // A rendered region stays pinned until the callback has matched its markers.
    completed_read: AtomicUsize,
    #[cfg(feature = "audio-latency")]
    marks: [StandbyMark; crate::standby::BANKS],
}

impl Shared {
    #[cfg(feature = "audio-latency")]
    fn stage_standby_marker(&self, slot: StagedSlot, tag: Option<AudioTag>) {
        // Store the optional marker before the original's release CAS. A callback
        // can see this marker only if it reads the corresponding original winner.
        if let Some(tag) = tag.filter(|t| t.frame < FRAME_SAMPLES / crate::CHANNELS
            && self.latency.presentation_current(t.commitment)) {
            let mark = &self.standby_delivery.marks[slot.ticket.bank];
            mark.source.store(crate::latency::LocatedTag {
                cursor: slot.cursor.wrapping_add(tag.frame * crate::CHANNELS),
                timing: tag.timing,
                epoch: slot.latency_epoch,
                route_epoch: slot.route,
                commitment: tag.commitment,
            });
            mark.delivery_generation
                .store(slot.delivery_generation, Ordering::Relaxed);
            mark.ticket_generation
                .store(slot.ticket.generation, Ordering::Release);
            // Only the producer advances the generation. The consumer may
            // clear its active bit after the final unread marker is matched.
            let activity = &self.standby_delivery.mark_activity;
            activity.store(
                activity.load(Ordering::Relaxed).wrapping_add(2) | 1,
                Ordering::Release,
            );
        }
    }

    pub(crate) fn finish_standby_read(&self) {
        let state = &self.standby_delivery;
        let read = self.playback.read_cursor();
        if read == state.completed_read.load(Ordering::Relaxed) {
            return;
        }
        #[cfg(feature = "audio-latency")]
        {
            let activity = state.mark_activity.load(Ordering::Acquire);
            if activity & 1 != 0 {
                let mut retained = false;
                for mark in &state.marks {
                    let generation = mark.ticket_generation.load(Ordering::Acquire);
                    if generation == 0 {
                        continue;
                    }
                    let consumed = mark.source.load().is_some_and(|tag| {
                        let distance = read.wrapping_sub(tag.cursor);
                        distance != 0 && distance <= isize::MAX as usize
                    });
                    // A fallback bank can be reassigned while this consumer finishes.
                    if !consumed
                        || mark
                            .ticket_generation
                            .compare_exchange(generation, 0, Ordering::AcqRel, Ordering::Relaxed)
                            .is_err()
                    {
                        retained = true;
                    }
                }
                if !retained {
                    // Do not skip a marker concurrently published by the worker.
                    let _ = state.mark_activity.compare_exchange(
                        activity,
                        activity & !1,
                        Ordering::AcqRel,
                        Ordering::Relaxed,
                    );
                }
            }
        }
        state.completed_read.store(read, Ordering::Release);
    }

    pub(crate) fn invalidate_standby(&self) {
        let state = &self.standby_delivery;
        if !state.exposed.load(Ordering::Acquire) || !state.exposed.swap(false, Ordering::AcqRel) {
            return;
        }
        self.standby_delivery
            .generation
            .fetch_add(1, Ordering::AcqRel);
        if let Some(gate) = self.playback.standby() {
            gate.reset();
        }
    }

    #[cfg(feature = "audio-latency")]
    pub(crate) fn standby_marker(
        &self,
        rendered: &playout::Rendered,
        route_epoch: u64,
        epoch: u64,
    ) -> Option<(usize, crate::latency::LocatedTag)> {
        let mapping = rendered.source?;
        let gate = self.playback.standby()?;
        let delivery = &self.standby_delivery;
        if delivery.mark_activity.load(Ordering::Acquire) & 1 == 0 {
            return None;
        }
        let generation = delivery.generation.load(Ordering::Acquire);
        let candidate = delivery
            .marks
            .iter()
            .enumerate()
            .filter_map(|(bank, mark)| {
                let ticket_generation = mark.ticket_generation.load(Ordering::Acquire);
                if ticket_generation == 0 {
                    return None;
                }
                let mut tag = mark.source.load()?;
                if mark.delivery_generation.load(Ordering::Relaxed) != generation
                    || gate.winner(Ticket {
                        bank,
                        generation: ticket_generation,
                    }) != Some(Winner::Original)
                {
                    return None;
                }
                if tag.route_epoch != route_epoch || tag.epoch != epoch
                    || !self.latency.presentation_current(tag.commitment)
                {
                    return None;
                }
                let (frame, interpolation) = mapping.output_for(tag.cursor)?;
                tag.timing.uncertainty_ns = tag.timing.uncertainty_ns.checked_add(interpolation)?;
                Some((frame, tag))
            })
            .max_by_key(|(frame, _)| *frame);
        candidate.filter(|(_, tag)| delivery.generation.load(Ordering::Acquire) == generation
            && self.latency.presentation_current(tag.commitment))
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct StagedSlot {
    pub(crate) ticket: Ticket,
    pub(crate) route: u64,
    pub(crate) cursor: usize,
    pub(crate) device_generation: u64,
    prefilled: bool,
    delivery_generation: u64,
    #[cfg(feature = "audio-latency")]
    pub(crate) latency_epoch: u64,
}

impl StagedSlot {
    #[cfg(test)]
    pub(crate) fn for_test(ticket: Ticket, route: u64, cursor: usize) -> Self {
        Self {
            ticket,
            route,
            cursor,
            device_generation: 0,
            prefilled: false,
            delivery_generation: 0,
            #[cfg(feature = "audio-latency")]
            latency_epoch: 0,
        }
    }
    fn live_on(self, shared: &Shared) -> bool {
        shared.playback_live()
            && !shared.stopped.load(Ordering::Acquire)
            && (shared.playout.playing_route() == Some(self.route)
                || self.prefilled && shared.standby_route_exists(self.route))
            && shared.playout.device_generation() == self.device_generation
            && shared.standby_delivery.generation.load(Ordering::Acquire)
                == self.delivery_generation
    }
}

impl Shared {
    fn arm_standby_slots(&self, route: u64, fallback: &[i16], slots: usize) -> Option<StagedSlot> {
        if fallback.len() != FRAME_SAMPLES {
            return None;
        }
        // Reset and every writer share this lock. A concurrent reader can only
        // increase the writable space. It never waits for this publication.
        let _publication = self.playback_publication.lock().unwrap();
        self.standby_delivery.exposed.store(true, Ordering::Release);
        let delivery_generation = self.standby_delivery.generation.load(Ordering::Acquire);
        let completed = self.standby_delivery.completed_read.load(Ordering::Acquire);
        let device_generation = self.playout.device_generation();
        let floor = self.playback_floor.load(Ordering::Acquire);
        let prefilled = self.playback.output_depths(floor).1 >= FRAME_SAMPLES && self.standby_route_exists(route);
        if self.stopped.load(Ordering::Acquire)
            || !self.playback_live() || !self.playback_owner.publication_ready()
            || !prefilled && self.playout.playing_route() != Some(route)
            || self.playback_reading.load(Ordering::Acquire)
            || self.playback.len() > playout::BUFFER_SAMPLES - FRAME_SAMPLES
        {
            return None;
        }
        let gate = self.playback.prepare_standby()?;
        let cursor = self.playback.write_cursor();
        let slot = StagedSlot {
            ticket: if slots == 1 { gate.arm(cursor, completed)? } else { gate.arm_slots(cursor, completed, slots)? },
            route,
            cursor,
            device_generation,
            prefilled,
            delivery_generation,
            #[cfg(feature = "audio-latency")]
            latency_epoch: self.latency.epoch.load(Ordering::Acquire),
        };

        // A device callback can retire its route independently of this mutex.
        if !slot.live_on(self) || !gate.pending(slot.ticket) {
            gate.seal_fallback(slot.ticket);
            return None;
        }
        // Register the choice before the release-store that publishes its PCM.
        // Every sample already in the physical ring remains immutable.
        let written = self.playback.push_with(fallback, |_, _| {});
        debug_assert_eq!(written, FRAME_SAMPLES);
        Some(slot)
    }
}

impl StandbyOutput for Shared {
    fn first_device_callback_pending(&self) -> bool {
        self.playout.first_device_callback_pending()
    }

    fn standby_route_exists(&self, route: u64) -> bool {
        self.playback_live()
            && !self.stopped.load(Ordering::Acquire)
            && self.playout.demand_output_receipt().is_some_and(|receipt| receipt.route == route)
    }

    fn standby_unread(&self, slot: StagedSlot) -> bool {
        let ahead = slot.cursor.wrapping_sub(self.playback.read_cursor());
        ahead <= playout::BUFFER_SAMPLES
            && slot.live_on(self)
            && self.playback.standby().is_some_and(|gate| gate.pending(slot.ticket))
    }

    fn demand_output(&self) -> Option<&dyn crate::codec::DemandOutput> {
        Some(self)
    }

    fn standby_route_current(&self, slot: StagedSlot) -> bool { slot.live_on(self) }
    fn standby_route_replaced(&self, slot: StagedSlot) -> bool {
        self.playout.recovery_epoch() != slot.route
    }

    fn standby_arm(&self, route: u64, fallback: &[i16]) -> Option<StagedSlot> {
        self.arm_standby_slots(route, fallback, 1)
    }

    fn standby_arm_pair(&self, route: u64, fallback: &[i16]) -> Option<StagedSlot> {
        self.arm_standby_slots(route, fallback, 2)
    }

    fn standby_fallback(&self, slot: StagedSlot) -> bool {
        let Some(gate) = self.playback.standby() else {
            return true;
        };
        !slot.live_on(self)
            || (!gate.pending(slot.ticket) && gate.winner(slot.ticket) != Some(Winner::Original))
    }

    fn standby_offer(&self, slot: StagedSlot, pcm: &[i16], tag: Option<AudioTag>) -> bool {
        if pcm.len() != FRAME_SAMPLES && (pcm.len() != 2 * FRAME_SAMPLES || tag.is_some()) {
            return false;
        }
        let _publication = self.playback_publication.lock().unwrap();
        let Some(gate) = self.playback.standby() else {
            return false;
        };
        if !slot.live_on(self) || !gate.pending(slot.ticket) {
            return false;
        }

        #[cfg(feature = "audio-latency")]
        self.stage_standby_marker(slot, tag);
        #[cfg(not(feature = "audio-latency"))]
        let _ = tag;
        gate.offer_original(slot.ticket, pcm)
    }

    fn standby_seal(&self, slot: StagedSlot) {
        if let Some(gate) = self.playback.standby() {
            gate.seal_fallback(slot.ticket);
        }
    }

    fn standby_finish(
        &self,
        slot: StagedSlot,
        _tag: Option<AudioTag>,
        state: OutputState,
    ) -> Option<u64> {
        let _publication = self.playback_publication.lock().unwrap();
        let gate = self.playback.standby()?;
        if (self.playback_owner.retained() && !self.playback_live())
            || self.playout.recovery_epoch() != slot.route
            || self.playout.device_generation() != slot.device_generation
        {
            return None;
        }
        if self.standby_delivery.generation.load(Ordering::Acquire) != slot.delivery_generation {
            return None;
        }
        gate.winner(slot.ticket)?;
        self.playout.set_buffered_source(slot.route, state.buffered);
        if state.interrupts_clean_playback {
            self.playout.interrupt_buffered_qualification();
        }
        Some(slot.route)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Config, Mode, PairingKey, Session};

    fn active_route() -> Session {
        let session = Session::start(Config {
            bind: "127.0.0.1:0".parse().unwrap(),
            mode: Mode::Host,
            key: PairingKey::generate().unwrap(),
        })
        .unwrap();
        session.shutdown();
        let shared = &session.inner;
        shared.connected.store(true, Ordering::Release);
        shared.stopped.store(false, Ordering::Release);
        assert_eq!(
            shared.enqueue_playback(&[121; 3 * FRAME_SAMPLES]),
            3 * FRAME_SAMPLES
        );
        assert_eq!(
            session.pull_playback(&mut [0; FRAME_SAMPLES]),
            FRAME_SAMPLES
        );
        assert!(shared.playout.playing_route().is_some());
        session
    }

    fn output_state() -> OutputState {
        OutputState {
            buffered: false,
            interrupts_clean_playback: false,
            measured_recovery: None,
            timing_recovery: 0,
        }
    }

    #[test]
    fn whole_stereo_slot_has_one_publication_and_route_reset_retires_it() {
        let session = active_route();
        let shared = &session.inner;
        let route = shared.playout.playing_route().unwrap();
        let head = shared.playback.write_cursor();
        let capacity = shared.playback.len();
        let fallback = [38; FRAME_SAMPLES];
        let original = [-12; FRAME_SAMPLES];
        assert!(
            shared
                .standby_arm(route, &fallback[..FRAME_SAMPLES - 2])
                .is_none()
        );
        let slot = shared.standby_arm(route, &fallback).unwrap();
        assert!(shared.standby_arm(route, &fallback).is_none());
        assert!(!shared.standby_fallback(slot));
        assert!(!shared.standby_offer(slot, &original[..FRAME_SAMPLES - 2], None));
        assert!(shared.standby_offer(slot, &original, None));
        shared.standby_seal(slot);
        assert_eq!(
            shared.standby_finish(slot, None, output_state()),
            Some(route)
        );
        assert_eq!(
            shared.playback.write_cursor(),
            head.wrapping_add(FRAME_SAMPLES)
        );
        shared.playback.discard(capacity);
        let mut heard = [0; FRAME_SAMPLES];
        assert_eq!(shared.playback.pop(&mut heard), FRAME_SAMPLES);
        assert_eq!(heard, original);

        let next = shared.standby_arm(route, &fallback).unwrap();
        session.reset_playback();
        assert!(shared.standby_fallback(next));
        assert!(!shared.standby_offer(next, &original, None));
        assert!(shared.standby_finish(next, None, output_state()).is_none());
    }

    #[test]
    fn paired_overlay_is_one_winner_with_the_publication_floor() {
        for reset in [false, true] {
            let session = active_route();
            let shared = &session.inner;
            let route = shared.playout.playing_route().unwrap();
            let prior = shared.playback.len();
            let cursor = shared.playback.write_cursor();
            let slot = shared.standby_arm_pair(route, &[11; FRAME_SAMPLES]).unwrap();
            assert_eq!(shared.enqueue_playback(&[19; FRAME_SAMPLES]), FRAME_SAMPLES);
            assert_eq!(shared.playback.write_cursor(), cursor.wrapping_add(2 * FRAME_SAMPLES));
            let original: Vec<_> = [-3; FRAME_SAMPLES].into_iter()
                .chain([-7; FRAME_SAMPLES]).collect();
            if reset {
                session.reset_playback();
                assert!(!shared.standby_offer(slot, &original, None));
                assert!(shared.standby_finish(slot, None, output_state()).is_none());
            } else {
                assert!(shared.standby_offer(slot, &original, None));
                shared.playback.discard(prior);
                let mut heard = [0; 2 * FRAME_SAMPLES];
                assert_eq!(shared.playback.pop(&mut heard[..FRAME_SAMPLES + 2]), FRAME_SAMPLES + 2);
                assert_eq!(shared.playback.pop(&mut heard[FRAME_SAMPLES + 2..]), FRAME_SAMPLES - 2);
                assert_eq!(heard.as_slice(), original);
            }
        }
    }

    #[test]
    fn partial_first_stereo_read_selects_fallback_for_the_entire_slot() {
        let session = active_route();
        let shared = &session.inner;
        let route = shared.playout.playing_route().unwrap();
        let prior = shared.playback.len();
        let slot = shared.standby_arm(route, &[18; FRAME_SAMPLES]).unwrap();
        shared.playback.discard(prior);
        let mut head = [0; 2];
        assert_eq!(shared.playback.pop(&mut head), head.len());
        assert_eq!(head, [18; 2]);
        assert!(shared.standby_fallback(slot));
        assert!(!shared.standby_offer(slot, &[-250; FRAME_SAMPLES], None));
        assert_eq!(
            shared.standby_finish(slot, None, output_state()),
            Some(route)
        );
        let mut rest = [0; FRAME_SAMPLES - 2];
        assert_eq!(shared.playback.pop(&mut rest), rest.len());
        assert!(rest.iter().all(|&val| val == 18));
    }
    #[cfg(feature = "audio-latency")]
    #[test]
    fn first_speaker_read_can_match_only_the_winning_sources_mark() {
        for original_wins in [false, true] {
            let session = active_route();
            let shared = &session.inner;
            let prior = shared.playback.len();
            let route = shared.playout.playing_route().unwrap();
            let slot = shared.standby_arm(route, &[15; FRAME_SAMPLES]).unwrap();
            let tag = AudioTag {
                frame: 0,
                commitment: shared.latency.presentation_admission(
                    shared.audio_evidence.link_generation.load(Ordering::Acquire)),
                timing: crate::latency::CaptureTiming {
                    time_ns: 73_000_000,
                    uncertainty_ns: 120,
                },
            };
            assert_eq!(shared.enqueue_playback(&[75; FRAME_SAMPLES]), FRAME_SAMPLES);
            shared.playback.discard(prior);
            if original_wins {
                assert!(shared.standby_offer(slot, &[2000; FRAME_SAMPLES], Some(tag)));
            } else {
                // Pause the worker after staging metadata, immediately before its CAS.
                shared.stage_standby_marker(slot, Some(tag));
            }
            // Native callback, including its metadata lookup, precedes worker finish.
            let first = session.pull_playback_timed(&mut [0; 32]);
            assert_eq!(first.samples, 32);
            assert_eq!(
                first
                    .marker
                    .map(|(frame, value)| (frame, value.timing.time_ns)),
                original_wins.then_some((0, tag.timing.time_ns))
            );
            if !original_wins {
                assert!(!shared.standby_offer(slot, &[2000; FRAME_SAMPLES], Some(tag)));
            }
            assert_eq!(
                shared.standby_finish(slot, Some(tag), output_state()),
                Some(route)
            );
            assert!(session.pull_playback_timed(&mut [0; 32]).marker.is_none());
        }
    }

    #[cfg(feature = "audio-latency")]
    #[test]
    fn short_speaker_read_still_times_its_real_original_prefix() {
        let session = active_route();
        let shared = &session.inner;
        let prior = shared.playback.len();
        let route = shared.playout.playing_route().unwrap();
        let slot = shared.standby_arm(route, &[43; FRAME_SAMPLES]).unwrap();
        shared.playback.discard(prior);
        let timing = crate::latency::CaptureTiming {
            time_ns: 93_000_000,
            uncertainty_ns: 192,
        };
        assert!(shared.standby_offer(
            slot,
            &[712; FRAME_SAMPLES],
            Some(AudioTag { frame: 2, timing, commitment: shared.latency.presentation_admission(
                shared.audio_evidence.link_generation.load(Ordering::Acquire)) })
        ));
        let output = session.pull_playback_timed(&mut [0; FRAME_SAMPLES * 3]);
        assert!(output.samples >= 3 * crate::CHANNELS && output.samples < FRAME_SAMPLES * 3);
        assert_eq!(
            output.marker.map(|(_, mark)| mark.timing.time_ns),
            Some(timing.time_ns)
        );
        assert_ne!(
            shared.standby_delivery.generation.load(Ordering::Acquire),
            slot.delivery_generation
        );
    }

    #[cfg(feature = "audio-latency")]
    #[test]
    fn binding_presentation_fence_preserves_standby_pcm_and_rejects_old_marker() {
        let mut ordinary_pcm = None;
        for cutover in 0..3 {
            let session = active_route();
            let shared = &session.inner;
            let binding = shared.audio_evidence.link_generation.load(Ordering::Acquire);
            let route = shared.playout.playing_route().unwrap();
            let prior = shared.playback.len();
            let slot = shared.standby_arm(route, &[15; FRAME_SAMPLES]).unwrap();
            let tag = AudioTag {
                frame: 0,
                timing: crate::latency::CaptureTiming {
                    time_ns: 73_000_000,
                    uncertainty_ns: 120,
                },
                commitment: shared.latency.presentation_admission(binding),
            };
            assert!(tag.commitment.is_some());
            assert_eq!(shared.enqueue_playback(&[75; FRAME_SAMPLES]), FRAME_SAMPLES);
            shared.playback.discard(prior);
            if cutover == 1 {
                shared.latency.bind_feedback_link(binding + 1, 0, false);
            }
            assert!(shared.standby_offer(slot, &[2000; FRAME_SAMPLES], Some(tag)));
            if cutover == 2 {
                shared.latency.bind_feedback_link(binding + 1, 0, false);
            }
            let mut pcm = [0; 32];
            let output = session.pull_playback_timed(&mut pcm);
            assert_eq!(output.samples, pcm.len());
            assert_eq!(output.marker.is_some(), cutover == 0);
            assert_eq!(shared.playout.playing_route(), Some(route));
            if let Some(expected) = ordinary_pcm {
                assert_eq!(pcm, expected);
            } else {
                ordinary_pcm = Some(pcm);
            }
        }
    }

    #[test]
    fn stop_and_resume_on_the_same_device_cannot_reopen_an_old_ticket() {
        let session = active_route();
        let shared = &session.inner;
        let route = shared.playout.playing_route().unwrap();
        let slot = shared.standby_arm(route, &[357; FRAME_SAMPLES]).unwrap();
        session.discard_inactive_playback();
        let generation = shared.standby_delivery.generation.load(Ordering::Acquire);
        assert_ne!(generation, slot.delivery_generation);
        session.discard_inactive_playback();
        assert_eq!(
            shared.standby_delivery.generation.load(Ordering::Acquire),
            generation
        );
        assert_eq!(
            shared.enqueue_playback(&[121; 3 * FRAME_SAMPLES]),
            3 * FRAME_SAMPLES
        );
        assert_eq!(
            session.pull_playback(&mut [0; FRAME_SAMPLES]),
            FRAME_SAMPLES
        );
        assert_eq!(shared.playout.playing_route(), Some(route));
        assert!(shared.standby_fallback(slot));
        assert!(!shared.standby_offer(slot, &[-333; FRAME_SAMPLES], None));
        assert!(shared.standby_finish(slot, None, output_state()).is_none());
    }
}
