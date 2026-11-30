use super::*;
use crate::codec::{OutputState, StagedSlot, StandbyOutput};
use crate::standby::Winner;
use std::cell::Cell;

struct Speaker {
    queue: SampleRing,
    arms: Cell<usize>,
    commits: Cell<usize>,
    reading: Cell<bool>,
    cross_on_pair_offer: Cell<bool>,
    pair_crossing: Cell<Option<[i16; 2 * CHANNELS]>>,
    drain_before_arm: Cell<bool>,
    first_callback_pending: Cell<bool>,
}

impl Speaker {
    fn new() -> Self {
        Self {
            queue: SampleRing::playback(BUFFER_SAMPLES),
            arms: Cell::new(0),
            commits: Cell::new(0),
            reading: Cell::new(false),
            cross_on_pair_offer: Cell::new(false),
            pair_crossing: Cell::new(None),
            drain_before_arm: Cell::new(false),
            first_callback_pending: Cell::new(false),
        }
    }

    fn poll(&self, rx: &mut Playback, at: Instant) {
        self.poll_route(rx, at, Some(0));
    }

    fn poll_route(&self, rx: &mut Playback, at: Instant, playing_route: Option<u64>) {
        self.poll_budget(rx, at, playing_route, 4);
    }

    fn poll_budget(&self, rx: &mut Playback, at: Instant, playing_route: Option<u64>, budget: usize) {
        rx.drain_to_route_budget(
            at,
            Some(self),
            budget,
            || {
                (
                    0,
                    OutputCapacity {
                        playing_route,
                        callback_frames: if playing_route.is_some() { CALLBACK } else { 0 },
                        stable_callback: None,
                        ..crate::output_capacity(&self.queue, 0)
                    },
                )
            },
            |_, _, _| 0,
            |route, pcm, _, _, _, _| {
                assert_eq!(self.queue.push(pcm), pcm.len());
                Some(route)
            },
        );
    }

    fn pull(&self, samples: usize) -> Vec<i16> {
        let mut pcm = vec![0; samples];
        assert_eq!(self.queue.pop(&mut pcm), samples);
        pcm
    }
}

impl StandbyOutput for Speaker {
    fn first_device_callback_pending(&self) -> bool { self.first_callback_pending.get() }
    fn standby_route_exists(&self, route: u64) -> bool { route == 0 }
    fn standby_unread(&self, slot: StagedSlot) -> bool {
        slot.cursor.wrapping_sub(self.queue.read_cursor()) <= BUFFER_SAMPLES
            && self.queue.standby().unwrap().pending(slot.ticket)
    }
    fn standby_route_current(&self, slot: StagedSlot) -> bool { slot.route == 0 }
    fn standby_route_replaced(&self, slot: StagedSlot) -> bool { slot.route != 0 }

    fn standby_arm(&self, route: u64, fallback: &[i16]) -> Option<StagedSlot> {
        if self.drain_before_arm.replace(false) {
            self.pull(self.queue.len());
            return None;
        }
        if self.reading.get() { return None; }
        let cursor = self.queue.write_cursor();
        let ticket = self
            .queue
            .prepare_standby()?
            .arm(cursor, self.queue.read_cursor())?;
        assert_eq!(self.queue.push(fallback), fallback.len());
        self.arms.set(self.arms.get() + 1);
        Some(StagedSlot::for_test(ticket, route, cursor))
    }

    fn standby_arm_pair(&self, route: u64, fallback: &[i16]) -> Option<StagedSlot> {
        let cursor = self.queue.write_cursor();
        let ticket = self.queue.prepare_standby()?.arm_slots(cursor, self.queue.read_cursor(), 2)?;
        assert_eq!(self.queue.push(fallback), fallback.len());
        Some(StagedSlot::for_test(ticket, route, cursor))
    }

    fn standby_offer(&self, slot: StagedSlot, pcm: &[i16], _: Option<AudioTag>) -> bool {
        if pcm.len() == 2 * FRAME_SAMPLES && self.cross_on_pair_offer.replace(false) {
            let samples = self.pull(2 * CHANNELS).try_into().unwrap();
            self.pair_crossing.set(Some(samples));
        }
        self.queue
            .standby()
            .unwrap()
            .offer_original(slot.ticket, pcm)
    }

    fn standby_fallback(&self, slot: StagedSlot) -> bool {
        self.queue.standby().unwrap().winner(slot.ticket) == Some(Winner::Fallback)
    }

    fn standby_seal(&self, slot: StagedSlot) {
        self.queue.standby().unwrap().seal_fallback(slot.ticket);
    }

    fn standby_finish(&self, slot: StagedSlot, _: Option<AudioTag>, _: OutputState) -> Option<u64> {
        assert!(self.queue.standby().unwrap().winner(slot.ticket).is_some());
        self.commits.set(self.commits.get() + 1);
        Some(slot.route)
    }
}

fn reference(start: Instant, units: &[Vec<u8>], missing: bool) -> Vec<Vec<i16>> {
    let mut decoder = warm(start, units, false, 20).decoder;
    (2..5)
        .map(|seq| {
            let mut pcm = vec![0; FRAME_SAMPLES];
            if seq == 2 && missing {
                decoder.decode_plc(&mut pcm);
            } else {
                assert_eq!(
                    decoder.decode_source(PrimaryFormat::Lc3Stereo10, &units[seq], &mut pcm),
                    (1, false)
                );
            }
            pcm
        })
        .collect()
}

fn successors(rx: &Playback, units: &[Vec<u8>], expected: &[Vec<i16>]) {
    // Comparing before rate correction exposes every change in predictive history.
    let mut decoder = PrimaryDecoder::new().unwrap();
    assert!(rx.decoder.copy_lc3_state_to(&mut decoder));
    for seq in 3..5 {
        let mut pcm = vec![0; FRAME_SAMPLES];
        assert_eq!(
            decoder.decode_source(PrimaryFormat::Lc3Stereo10, &units[seq], &mut pcm),
            (1, false)
        );
        assert_eq!(pcm, expected[seq - 2], "native PCM for successor {seq}");
    }
}

#[test]
fn a_slewing_speaker_can_use_a_late_original_until_its_first_physical_sample() {
    let start = Instant::now();
    let units = encoded_units(1, 6);
    for delta in [-48isize, 0, 48] {
        for consumed in [true, false] {
            let expected = reference(start, &units, consumed);
            let mut rx = warm(start, &units, false, 20);
            let applied = rx.applied_extra;
            rx.target_extra = applied.checked_add_signed(delta).unwrap();
            let due = rx.deadline.unwrap();
            let speaker = Speaker::new();
            // The observed capture stall left 492 stereo frames ahead of
            // the hole. Its original reached the receiver 4.6 ms late.
            let prior = vec![31; 492 * CHANNELS];
            assert_eq!(speaker.queue.push(&prior), prior.len());
            speaker.poll(&mut rx, due);
            assert_eq!(speaker.arms.get(), 1);
            assert_eq!(speaker.pull(prior.len()), prior);
            let mut heard = if consumed { speaker.pull(CHANNELS) } else { Vec::new() };
            let at = due + Duration::from_micros(4600);
            assert_eq!(rx.ingest(&frame(2, 1, &units[2], None), at), Arrival::Standby);
            speaker.poll(&mut rx, at);
            heard.extend(speaker.pull(FRAME_SAMPLES - heard.len()));
            assert_eq!(heard, expected[0]);
            successors(&rx, &units, &expected);
            assert_eq!(rx.applied_extra, applied);
            let evidence = rx.take_decode_evidence();
            assert_eq!(evidence.plc_frames, if consumed { SOURCE_FRAMES } else { 0 });
        }
    }
}

#[test]
fn a_callback_crossing_the_capacity_snapshot_does_not_spend_an_unread_source() {
    let start = Instant::now();
    let units = encoded_units(1, 6);
    let mut receiver = warm(start, &units, false, 20);
    let mut reference = warm(start, &units, false, 20);
    let due = receiver.deadline.unwrap();
    let at = due + Duration::from_micros(1290);
    let actual = Speaker::new();
    let expected = Speaker::new();
    let prior = [123; FRAME_SAMPLES];
    for speaker in [&actual, &expected] {
        assert_eq!(speaker.queue.push(&prior), prior.len());
    }
    actual.reading.set(true);
    actual.poll_route(&mut receiver, due, None);
    assert_eq!(receiver.next, Some(2));
    assert_eq!(actual.queue.len(), FRAME_SAMPLES);
    assert!(receiver.next_wake().is_some_and(|retry| due < retry && retry < at));
    actual.reading.set(false);
    for (rx, speaker) in [(&mut receiver, &actual), (&mut reference, &expected)] {
        assert_eq!(rx.ingest(&frame(2, 1, &units[2], None), at), Arrival::Accepted { signal: true });
        speaker.poll(rx, at);
        assert_eq!(rx.take_decode_evidence().plc_frames, 0);
    }
    assert_eq!(actual.queue.len(), expected.queue.len());
    assert_eq!(actual.pull(actual.queue.len()), expected.pull(expected.queue.len()));

    let mut retired = warm(start, &units, false, 20);
    assert_eq!(actual.queue.push(&prior), prior.len());
    actual.poll_route(&mut retired, due, Some(1));
    assert_eq!(retired.take_decode_evidence().plc_frames, SOURCE_FRAMES);
}

#[test]
fn a_late_worker_keeps_a_wholly_unread_fallback_until_an_original_or_successor_needs_it() {
    let start = Instant::now();
    let units = encoded_units(1, 6);
    let prior = [77; FRAME_SAMPLES];
    for (after_admission, next_original, prefix_consumed) in [
        (209, 2, false), (80_000, 2, false), (80_000, 2, true), (80_000, 3, false)
    ] {
        let mut rx = warm(start, &units, false, 20);
        let expected = reference(start, &units, next_original != 2);
        let due = rx.deadline.unwrap();
        let admit = due + Duration::from_micros(10_068);
        let speaker = Speaker::new();
        assert_eq!(speaker.queue.push(&prior), prior.len());
        speaker.poll_route(&mut rx, admit, None);
        assert_eq!(speaker.arms.get(), 1);
        if prefix_consumed { assert_eq!(speaker.pull(prior.len()), prior); }
        let at = admit + Duration::from_micros(after_admission);
        if after_admission > 10_000 {
            speaker.poll(&mut rx, at - Duration::from_millis(1));
            assert_eq!(rx.next, Some(2));
            assert_eq!(speaker.arms.get(), 1);
        }
        rx.ingest(&frame(next_original, 1, &units[next_original as usize], None), at);
        speaker.poll_budget(&mut rx, at, Some(0), 1);
        if !prefix_consumed { assert_eq!(speaker.pull(prior.len()), prior); }
        assert_eq!(speaker.pull(FRAME_SAMPLES), expected[0]);
        assert_eq!(speaker.commits.get(), 1);
        assert_eq!(rx.take_decode_evidence().plc_frames, if next_original == 2 { 0 } else { SOURCE_FRAMES });
    }
}

#[test]
fn unrelated_future_packet_keeps_a_late_native_original_playable_once() {
    let start = Instant::now();
    let units = encoded_units(1, 6);
    let expected = reference(start, &units, false);
    let mut rx = warm(start, &units, false, 20);
    let due = rx.deadline.unwrap();
    let speaker = Speaker::new();
    rx.ingest(
        &frame(4, 1, &units[4], Some(&units[3])),
        due - Duration::from_micros(200),
    );
    speaker.poll(&mut rx, due);
    assert_eq!(speaker.arms.get(), 1);
    let at = due + Duration::from_micros(1300);
    rx.ingest(&frame(2, 1, &units[2], None), at);
    speaker.poll(&mut rx, at);
    assert_eq!(speaker.commits.get(), 1);
    assert_eq!(rx.next, Some(3));
    assert_eq!(speaker.pull(FRAME_SAMPLES), expected[0]);
    assert_eq!(speaker.queue.len(), 0);
    assert_eq!(rx.take_decode_evidence().plc_frames, 0);
    successors(&rx, &units, &expected);
}

#[test]
fn ready_exact_history_plays_immediately_without_a_standby_bank() {
    let start = Instant::now();
    let units = encoded_units(1, 6);
    let expected = reference(start, &units, false);
    let mut rx = warm(start, &units, false, 20);
    let due = rx.deadline.unwrap();
    let speaker = Speaker::new();
    rx.ingest(
        &frame_with_history(4, 1, &units[4], &[(2, &units[2])]),
        due - Duration::from_micros(200),
    );
    speaker.poll(&mut rx, due);
    assert_eq!((speaker.arms.get(), speaker.commits.get()), (0, 0));
    assert_eq!(speaker.pull(FRAME_SAMPLES), expected[0]);
    let evidence = rx.take_decode_evidence();
    assert_eq!(
        (evidence.history_frames, evidence.plc_frames),
        (SOURCE_FRAMES, 0)
    );
    successors(&rx, &units, &expected);
}

#[test]
fn bad_stereo_primary_preserves_a_later_valid_history_before_speaker_claim() {
    let start = Instant::now();
    let units = encoded_units(1, 6);
    let expected = reference(start, &units, false);
    let mut rx = warm(start, &units, false, 20);
    let due = rx.deadline.unwrap();
    let speaker = Speaker::new();
    speaker.poll(&mut rx, due);
    assert_eq!(speaker.arms.get(), 1);
    let mut broken = units[2].clone();
    let right = broken.len() / CHANNELS;
    broken[right..].fill(0xff);
    let mut validator = PrimaryDecoder::new().unwrap();
    assert!(rx.decoder.copy_lc3_state_to(&mut validator));
    assert_eq!(
        validator.decode_source(PrimaryFormat::Lc3Stereo10, &broken, &mut [0; FRAME_SAMPLES]),
        (0, true)
    );
    let corrupt_at = due + Duration::from_micros(300);
    rx.ingest(&frame(2, 1, &broken, None), corrupt_at);
    speaker.poll(&mut rx, corrupt_at);
    assert_eq!(
        speaker.commits.get(),
        0,
        "one corrupt lane forfeited an untouched source"
    );
    let good_at = due + Duration::from_micros(1350);
    rx.ingest(&frame(3, 1, &units[3], Some(&units[2])), good_at);
    speaker.poll(&mut rx, good_at);
    assert_eq!(speaker.commits.get(), 1);
    assert_eq!(speaker.pull(FRAME_SAMPLES), expected[0]);
    let evidence = rx.take_decode_evidence();
    assert_eq!(
        (
            evidence.original_frames,
            evidence.history_frames,
            evidence.plc_frames
        ),
        (0, SOURCE_FRAMES, 0)
    );
    successors(&rx, &units, &expected);
}

#[test]
fn a_real_first_stereo_sample_or_fixed_cutoff_preserves_exact_fallback_predictor() {
    let start = Instant::now();
    let units = encoded_units(1, 6);
    let expected = reference(start, &units, true);
    assert_ne!(reference(start, &units, false)[0], expected[0]);
    for consume_first in [true, false] {
        let mut rx = warm(start, &units, false, 20);
        let due = rx.deadline.unwrap();
        let speaker = Speaker::new();
        speaker.poll(&mut rx, due);
        assert_eq!(speaker.arms.get(), 1);
        let mut heard = Vec::new();
        let decided = if consume_first {
            heard = speaker.pull(CHANNELS);
            due + Duration::from_micros(400)
        } else {
            due + Duration::from_millis(3)
        };
        speaker.poll(&mut rx, decided);
        assert_eq!(speaker.commits.get(), 1);
        let arrived = decided + Duration::from_micros(80);
        rx.ingest(&frame(2, 1, &units[2], None), arrived);
        speaker.poll(&mut rx, arrived);
        heard.extend(speaker.pull(FRAME_SAMPLES - heard.len()));
        assert_eq!(
            heard, expected[0],
            "fallback on both lanes across the complete source"
        );
        assert_eq!(rx.take_decode_evidence().plc_frames, SOURCE_FRAMES);
        assert_eq!(rx.next, Some(3));
        assert_eq!(speaker.queue.len(), 0);
        successors(&rx, &units, &expected);
    }
}

#[test]
fn an_invalid_nearest_carrier_cannot_displace_a_valid_farther_original() {
    let start = Instant::now();
    let units = encoded_units(1, 6);
    let expected = reference(start, &units, false);
    let mut bad = units[2].clone();
    bad.fill(0xff);
    for near_first in [true, false] {
        let mut rx = warm(start, &units, false, 20);
        let due = rx.deadline.unwrap();
        let speaker = Speaker::new();
        speaker.poll(&mut rx, due);
        let near = frame_with_history(3, 1, &units[3], &[(1, &bad)]);
        let farther = frame_with_history(4, 1, &units[4], &[(2, &units[2])]);
        let at = due + Duration::from_micros(540);
        for record in if near_first {
            [&near, &farther]
        } else {
            [&farther, &near]
        } {
            rx.ingest(record, at);
        }
        speaker.poll(&mut rx, at);
        assert_eq!(speaker.commits.get(), 1);
        assert_eq!(speaker.pull(FRAME_SAMPLES), expected[0]);
        let evidence = rx.take_decode_evidence();
        assert_eq!(
            (evidence.history_frames, evidence.plc_frames),
            (SOURCE_FRAMES, 0)
        );
        successors(&rx, &units, &expected);
    }
}

#[test]
fn a_delayed_worker_uses_the_arrival_time_for_the_frozen_cutoff() {
    let start = Instant::now();
    let units = encoded_units(1, 6);
    for offset_us in [2999, 3000, 3001] {
        let mut rx = warm(start, &units, false, 20);
        let due = rx.deadline.unwrap();
        let speaker = Speaker::new();
        speaker.poll(&mut rx, due);
        assert_eq!(speaker.arms.get(), 1);
        let at = due + Duration::from_micros(offset_us);
        rx.ingest(&frame(2, 1, &units[2], None), at);
        speaker.poll(&mut rx, due + Duration::from_micros(3200));
        let expected = reference(start, &units, offset_us > 3000);
        assert_eq!(speaker.pull(FRAME_SAMPLES), expected[0]);
        assert_eq!(speaker.commits.get(), 1);
        assert_eq!(rx.next, Some(3));
        successors(&rx, &units, &expected);
    }
}

#[test]
fn a_delayed_worker_applies_the_frozen_cutoff_to_the_history_carrier() {
    let start = Instant::now();
    let units = encoded_units(1, 6);
    let carrier = frame(3, 1, &units[3], Some(&units[2]));
    for offset_us in [2999, 3000, 3001] {
        let mut rx = warm(start, &units, false, 20);
        let due = rx.deadline.unwrap();
        let speaker = Speaker::new();
        speaker.poll(&mut rx, due);
        assert_eq!(speaker.arms.get(), 1);
        let at = due + Duration::from_micros(offset_us);
        rx.ingest(&carrier, at);
        speaker.poll(&mut rx, due + Duration::from_micros(3200));
        let retained = offset_us <= 3000;
        let expected = reference(start, &units, !retained);
        assert_eq!(speaker.commits.get(), 1);
        assert_eq!(rx.next, Some(3));
        assert_eq!(speaker.pull(FRAME_SAMPLES), expected[0]);
        let evidence = rx.take_decode_evidence();
        assert_eq!(evidence.original_frames, 0);
        assert_eq!(evidence.history_frames, u64::from(retained) * SOURCE_FRAMES);
        assert_eq!(evidence.fec_frames, evidence.history_frames);
        assert_eq!(evidence.plc_frames, u64::from(!retained) * SOURCE_FRAMES);
        successors(&rx, &units, &expected);
    }
}

#[test]
fn a_timely_successor_repeat_cannot_backdate_history_supplied_by_its_late_upgrade() {
    let start = Instant::now();
    let units = encoded_units(1, 6);
    let expected = reference(start, &units, true);
    let mut rx = warm(start, &units, false, 20);
    let due = rx.deadline.unwrap();
    let speaker = Speaker::new();
    speaker.poll(&mut rx, due);
    assert_eq!(speaker.arms.get(), 1);
    assert_eq!(
        rx.ingest_repeat(
            &frame(3, 1, &units[3], None),
            due + Duration::from_millis(1),
            None
        ),
        Arrival::Repeat
    );
    rx.ingest(
        &frame(3, 1, &units[3], Some(&units[2])),
        due + Duration::from_millis(4),
    );
    speaker.poll(&mut rx, due + Duration::from_micros(4250));
    assert_eq!(speaker.commits.get(), 1);
    assert_eq!(speaker.pull(FRAME_SAMPLES), expected[0]);
    let evidence = rx.take_decode_evidence();
    assert_eq!(
        (evidence.history_frames, evidence.plc_frames),
        (0, SOURCE_FRAMES)
    );
    successors(&rx, &units, &expected);
}

#[test]
fn steady_plain_successor_preserves_unread_head_until_first_sample() {
    let start = Instant::now();
    let units = encoded_units(1, 44);
    for (priority, consumed) in [(0, false), (0, true), (100, false), (100, true)] {
        let mut rx = warm(start, &units, false, 0);
        rx.set_protection_preference(priority);
        let speaker = Speaker::new();
        for sequence in 2..40 {
            let due = rx.deadline.unwrap();
            rx.ingest(&frame(sequence, 1, &units[sequence as usize], None), due - FRAME_TIME);
            speaker.poll_budget(&mut rx, due, Some(0), 1);
            speaker.pull(speaker.queue.len());
        }
        rx.take_decode_evidence();
        let mut oracle = PrimaryDecoder::new().unwrap();
        assert!(rx.decoder.copy_lc3_state_to(&mut oracle));
        let mut expected = [0; FRAME_SAMPLES];
        if consumed {
            oracle.decode_plc(&mut expected);
        } else {
            assert_eq!(oracle.decode_source(PrimaryFormat::Lc3Stereo10, &units[40], &mut expected), (1, false));
        }
        let prior = [23; FRAME_SAMPLES];
        assert_eq!(speaker.queue.push(&prior), prior.len());
        let due = rx.deadline.unwrap();
        rx.ingest(&frame(41, 1, &units[41], None), due - Duration::from_micros(100));
        speaker.poll_budget(&mut rx, due + Duration::from_micros(350), Some(0), 1);
        assert_eq!(speaker.pull(FRAME_SAMPLES), prior);
        let mut heard = if consumed { speaker.pull(CHANNELS) } else { Vec::new() };
        let at = due + Duration::from_millis(2);
        let arrival = rx.ingest(&frame(40, 1, &units[40], None), at);
        speaker.poll_budget(&mut rx, at, Some(0), 1);
        heard.extend(speaker.pull(FRAME_SAMPLES - heard.len()));
        let mismatches = heard.iter().zip(expected).filter(|(l,r)| **l != *r).count();
        eprintln!("priority={priority} consumed={consumed} arrival={arrival:?} mismatches={mismatches}");
        assert_eq!(mismatches, 0);
        assert_eq!(rx.take_decode_evidence().plc_frames, if consumed {SOURCE_FRAMES} else {0});
        assert_eq!(rx.deadline, Some(due + FRAME_TIME));
        oracle.decode_source(PrimaryFormat::Lc3Stereo10, &units[41], &mut expected);
        let due = rx.deadline.unwrap();
        speaker.poll_budget(&mut rx, due, Some(0), 1);
        let output_frames = speaker.queue.len() / CHANNELS;
        assert!((FRAME_SAMPLES / CHANNELS..=FRAME_SAMPLES / CHANNELS + SLEW_FRAMES).contains(&output_frames));
        if priority == 0 && !consumed {
            assert_eq!((rx.applied_extra, rx.target_extra), (0, 0));
            assert_eq!(output_frames, FRAME_SAMPLES / CHANNELS);
        }
        let mut audible = vec![0; output_frames * CHANNELS];
        resample(&expected, &mut audible);
        assert_eq!(speaker.pull(audible.len()), audible);
    }
}

#[test]
fn funded_plain_successor_keeps_playing_when_the_callback_beats_publication() {
    let start = Instant::now();
    let units = encoded_units(1, 5);
    for priority in [0, 100] {
        let mut rx = warm(start, &units, false, 0);
        rx.set_protection_preference(priority);
        let mut oracle = PrimaryDecoder::new().unwrap();
        assert!(rx.decoder.copy_lc3_state_to(&mut oracle));
        let mut expected = [0; FRAME_SAMPLES];
        oracle.decode_plc(&mut expected);
        let speaker = Speaker::new();
        assert_eq!(speaker.queue.push(&[23; FRAME_SAMPLES]), FRAME_SAMPLES);
        let due = rx.deadline.unwrap();
        rx.ingest(&frame(3, 1, &units[3], None), due - Duration::from_micros(100));
        speaker.drain_before_arm.set(true);
        speaker.poll_budget(&mut rx, due, Some(0), 1);
        assert!(!speaker.drain_before_arm.get());
        assert_eq!(rx.next, Some(3));
        assert_eq!(speaker.pull(FRAME_SAMPLES), expected);
        assert_eq!(rx.deadline, Some(due + FRAME_TIME));
    }
}

#[test]
fn plain_forward_guard_keeps_a_successor_with_an_earlier_expiry() {
    let start = Instant::now();
    let units = encoded_units(1, 44);
    let mut rx = warm(start, &units, false, 0);
    let speaker = Speaker::new();
    for sequence in 2..40 {
        let due = rx.deadline.unwrap();
        rx.ingest(&frame(sequence, 1, &units[sequence as usize], None), due - FRAME_TIME);
        speaker.poll_budget(&mut rx, due, Some(0), 1);
        speaker.pull(speaker.queue.len());
    }
    rx.take_decode_evidence();
    let due = rx.deadline.unwrap();
    assert_eq!(speaker.queue.push(&[23; FRAME_SAMPLES]), FRAME_SAMPLES);
    rx.ingest(&frame(41, 1, &units[41], None), due - Duration::from_micros(100));
    rx.blocks.iter_mut().find(|b| b.sequence == 41).unwrap().expires = due + Duration::from_millis(5);
    speaker.poll_budget(&mut rx, due, Some(0), 4);
    speaker.poll_budget(&mut rx, due + FRAME_TIME, Some(0), 4);
    let evidence = rx.take_decode_evidence();
    assert_eq!(evidence.direct_expiry_discarded_slots, 0);
    assert_eq!(evidence.original_frames, SOURCE_FRAMES);
}

#[test]
fn an_unopened_speaker_does_not_hold_a_ready_successor() {
    let start = Instant::now();
    let units = encoded_units(1, 5);
    let mut rx = warm(start, &units, false, 0);
    let speaker = Speaker::new();
    speaker.first_callback_pending.set(true);
    speaker.queue.push(&[23; FRAME_SAMPLES]);
    let due = rx.deadline.unwrap();
    rx.ingest(&frame(3, 1, &units[3], None), due - Duration::from_micros(100));
    speaker.poll_budget(&mut rx, due, Some(0), 1);
    assert_eq!(speaker.arms.get(), 0);
    assert_eq!(rx.next, Some(3));
    assert_eq!(rx.deadline, Some(due + FRAME_TIME));
}

include!("short_due_test.rs");

#[test]
fn consecutive_unread_fallbacks_should_accept_their_late_originals() {
    for (known, case) in [(true, 0), (true, 1), (true, 2), (false, 0)] {
        let start = Instant::now();
        let units = encoded_units(1, 8);
        let mut rx = warm(start, &units, false, 20);
        let mut predictor = PrimaryDecoder::new().unwrap();
        assert!(rx.decoder.copy_lc3_state_to(&mut predictor));
        let mut expected_first = [0; FRAME_SAMPLES];
        predictor.decode_plc(&mut expected_first);
        let mut expected_pair = Vec::new();
        for sequence in 3..=4 {
            let mut pcm = [0; FRAME_SAMPLES];
            if case == 0 {
                assert_eq!(predictor.decode_source(PrimaryFormat::Lc3Stereo10, &units[sequence], &mut pcm), (1, false));
            } else {
                predictor.decode_plc(&mut pcm);
            }
            expected_pair.extend(pcm);
        }
        let mut expected_successor = [0; FRAME_SAMPLES];
        assert_eq!(predictor.decode_source(PrimaryFormat::Lc3Stereo10, &units[5], &mut expected_successor), (1, false));
        let speaker = Speaker::new();
        let prior = [31; FRAME_SAMPLES];
        assert_eq!(speaker.queue.push(&prior), FRAME_SAMPLES);
        let due = rx.deadline.unwrap();
        if known {
            rx.ingest(&frame(5, 1, &units[5], None), due - Duration::from_micros(100));
        }
        speaker.poll(&mut rx, due);
        let crossing = case == 2;
        let prior_remaining = if crossing { CHANNELS } else { 0 };
        let consume_prefix = || {
            assert_eq!(speaker.pull(FRAME_SAMPLES), prior);
            assert_eq!(
                speaker.pull(FRAME_SAMPLES - prior_remaining),
                expected_first[..FRAME_SAMPLES - prior_remaining],
            );
        };
        if !known {
            consume_prefix();
        }
        speaker.poll(&mut rx, due + FRAME_TIME);
        speaker.poll(&mut rx, due + 2 * FRAME_TIME);
        assert_eq!(rx.next, Some(5));
        assert_eq!(speaker.queue.len(), if known { 4 * FRAME_SAMPLES } else { 2 * FRAME_SAMPLES });
        if known {
            consume_prefix();
        }
        let mut actual = if case == 1 { speaker.pull(CHANNELS) } else { Vec::new() };
        speaker.cross_on_pair_offer.set(crossing);
        let late = due + 2 * FRAME_TIME + Duration::from_micros(150);
        let a = rx.ingest(&frame(3, 1, &units[3], None), late);
        let b = rx.ingest(&frame(4, 1, &units[4], None), late + Duration::from_micros(10));
        speaker.poll_budget(&mut rx, late + Duration::from_micros(10), Some(0), 1);
        if crossing {
            let pair = speaker.pair_crossing.take().expect("callback crossed the boundary before the race resolved");
            assert_eq!(&pair[..CHANNELS], &expected_first[FRAME_SAMPLES - CHANNELS..]);
            actual.extend_from_slice(&pair[CHANNELS..]);
        }
        actual.extend(speaker.pull(2 * FRAME_SAMPLES - actual.len()));
        let mismatches = actual.iter().zip(expected_pair).filter(|(l,r)| **l != *r).count();
        eprintln!("known={known} case={case} admission={a:?}/{b:?} stereo_scalar_mismatches={mismatches}");
        assert_eq!(mismatches, 0);
        assert_eq!(speaker.queue.len(), 0);
        let evidence = rx.take_decode_evidence();
        assert_eq!(evidence.plc_frames, if case == 0 { SOURCE_FRAMES } else { 3 * SOURCE_FRAMES });
        assert_eq!(evidence.original_frames, if case == 0 { 2 * SOURCE_FRAMES } else { 0 });
        assert_eq!(evidence.standby_late_packets, if case == 0 { 0 } else { 2 });
        let mut actual_successor = [0; FRAME_SAMPLES];
        assert_eq!(rx.decoder.decode_source(PrimaryFormat::Lc3Stereo10, &units[5], &mut actual_successor), (1, false));
        assert_eq!(actual_successor, expected_successor);
        assert_eq!(rx.deadline, Some(due + 3 * FRAME_TIME));
    }
}
