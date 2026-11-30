use super::*;
use crate::standby::Ticket;
use std::cell::{Cell, RefCell};

const ROUTE: u64 = 7;
const FRAMES: usize = FRAME_SAMPLES / CHANNELS;

/// Exercise the ordinary receive-worker dispatch. The physical ring's concurrent
/// read/promotion is tested separately. Here we retain every codec submission and
/// its debt charge so a duplicate write or predictive-history advance is visible.
#[derive(Default)]
struct Output {
    owes_recovery: Cell<bool>,
    awaiting_reader: Cell<bool>,
    pending: RefCell<Option<Vec<i16>>>,
    window: Cell<Option<(Instant, Instant)>>,
    played: RefCell<Vec<(Vec<i16>, usize)>>,
    offered: Cell<usize>,
    promotes: Cell<usize>,
    refuse_promotion: Cell<bool>,
    refuse_park: Cell<bool>,
    cancelled: Cell<usize>,
    provisional: Cell<bool>,
}

impl DemandOutput for Output {
    fn active_debt_route(&self) -> Option<u64> {
        self.owes_recovery.get().then_some(ROUTE)
    }

    fn park_at(
        &self, route: u64, _condition: DemandCondition, deadline: Instant, expires: Instant, pcm: &[i16],
        _tag: Option<AudioTag>,
    ) -> Option<usize> {
        assert_eq!(route, ROUTE);
        assert!(deadline <= expires);
        assert!(!self.provisional.get(), "two sources own the same predictor");
        if self.refuse_park.get() {return None;}
        assert!(self.pending.replace(Some(pcm.to_vec())).is_none());
        self.window.set(Some((deadline, expires)));
        self.offered.set(self.offered.get() + 1);
        Some(0)
    }

    fn promote(&self, route: u64, cursor: usize, _: OutputState, recovery: usize) -> bool {
        assert_eq!((route, cursor), (ROUTE, 0));
        if self.refuse_promotion.get() {
            return false;
        }
        let original = self.pending.take().expect("the same native source was parked");
        self.played.borrow_mut().push((original, recovery));
        self.promotes.set(self.promotes.get() + 1);
        true
    }

    fn cancel(&self, route: u64, cursor: usize) {
        assert_eq!((route, cursor), (ROUTE, 0));
        assert!(self.pending.take().is_some(), "cancelled a source twice");
        self.cancelled.set(self.cancelled.get() + 1);
    }
}

impl StandbyOutput for Output {
    fn first_device_callback_pending(&self) -> bool { self.awaiting_reader.get() }

    fn demand_output(&self) -> Option<&dyn DemandOutput> { Some(self) }

    fn standby_route_current(&self, slot: StagedSlot) -> bool { slot.route == ROUTE }
    fn standby_route_replaced(&self, slot: StagedSlot) -> bool { slot.route != ROUTE }

    fn standby_arm(&self, route: u64, _: &[i16]) -> Option<StagedSlot> {
        assert!(self.pending.borrow().is_none(), "cue still owns shared scratch");
        assert!(!self.provisional.replace(true));
        Some(StagedSlot::for_test(Ticket { bank: 0, generation: 128 }, route, 0))
    }
    fn standby_fallback(&self, _: StagedSlot) -> bool { false }
    fn standby_offer(&self, _: StagedSlot, _: &[i16], _: Option<AudioTag>) -> bool { true }
    fn standby_seal(&self, _: StagedSlot) {}
    fn standby_finish(&self, _: StagedSlot, _: Option<AudioTag>, _: OutputState) -> Option<u64> {
        assert!(self.provisional.replace(false));
        Some(ROUTE)
    }
}

impl Output {
    fn play_first_half(&self, at: Instant) -> Vec<i16> {
        let (due, expires) = self.window.get().expect("a physical cue was parked");
        assert!(due <= at && at <= expires);
        let mut pending = self.pending.borrow_mut();
        let pcm = pending.as_mut().expect("the route has authentic PCM");
        assert_eq!(pcm.len(), FRAME_SAMPLES);
        let heard: Vec<i16> = pcm.drain(..FRAMES / 2 * CHANNELS).collect();
        assert!(heard.iter().any(|&sample| sample != 0));
        self.played.borrow_mut().push((heard.clone(), 0));
        heard
    }

    fn poll(&self, rx: &mut Playback, at: Instant) {
        // A route with actual pending recovery is intentionally ineligible for an
        // ordinary funded wait. Only the new, native-only route can observe it.
        rx.drain_to_route_budget(at, Some(self), 1, || (ROUTE, OutputCapacity {
            writable_frames: 8 * FRAMES,
            staging_advance: 0,
            route_frames: if self.owes_recovery.get() { 140 } else { 494 },
            playing_route: (!self.awaiting_reader.get() && !self.owes_recovery.get()).then_some(ROUTE),
            callback_frames: if self.awaiting_reader.get() { 0 } else { FRAMES },
            stable_callback: None,
        }), |_, _, _| 0, |route, pcm, _, recovery, _, _| {
            self.played.borrow_mut().push((pcm.to_vec(), recovery));
            Some(route)
        });
    }
}

fn records(count: usize) -> Vec<Vec<u8>> {
    let mut encoder = crate::lc3::Encoder::new().unwrap();
    (0..count).map(|n| {
        let pcm: [i16; FRAME_SAMPLES] = std::array::from_fn(|i| {
            let t = (n * FRAMES + i / CHANNELS) as f64 / f64::from(SAMPLE_RATE);
            let frequency = if i % CHANNELS == 0 { 431.0 } else { 947.0 };
            (8000.0 * (std::f64::consts::TAU * frequency * t).sin()) as i16
        });
        let mut encoded = [0; 50];
        assert!(encoder.encode(CHANNELS, &pcm, &mut encoded));
        [typed_header(n as u64, true, 1, PrimaryFormat::Lc3Stereo10, false).as_slice(),
         &encoded].concat()
    }).collect()
}

fn running(first: &[u8], start: Instant) -> (Playback, Output) {
    let out = Output::default();
    let mut rx = Playback::new(PrimaryDecoder::new().unwrap(), start);
    assert_eq!(rx.ingest(first, start), Arrival::Accepted { signal: true });
    let due = rx.deadline.unwrap();
    out.poll(&mut rx, due);
    assert_eq!(rx.next, Some(1));
    assert_eq!(out.played.take().len(), 1);
    rx.take_decode_evidence();
    (rx, out)
}

#[test]
fn native_cue_preserves_stereo_predictor_and_releases_the_same_six_frames_once() {
    let encoded = records(3);
    let start = Instant::now();
    let run = |cue: bool| {
        let (mut rx, out) = running(&encoded[0], start);
        rx.applied_extra = 42;
        rx.target_extra = 0;
        let due = rx.deadline.unwrap();
        let before = due - Duration::from_millis(2);
        out.owes_recovery.set(cue);
        assert_eq!(rx.ingest(&encoded[1], before), Arrival::Accepted { signal: true });
        out.poll(&mut rx, before);
        out.poll(&mut rx, due - Duration::from_nanos(1));
        assert_eq!(out.offered.get(), usize::from(cue));
        assert!(out.played.borrow().is_empty());
        assert_eq!(rx.next, Some(1));
        assert_eq!(rx.take_decode_evidence().original_frames, 0);
        out.poll(&mut rx, due);
        assert_eq!(out.promotes.get(), usize::from(cue));
        let next_due = rx.deadline.unwrap();
        out.owes_recovery.set(false);
        assert_eq!(rx.ingest(&encoded[2], next_due), Arrival::Accepted { signal: true });
        out.poll(&mut rx, next_due);
        let result = out.played.take();
        assert_eq!(result.len(), 2);
        assert!(result[0].0.chunks_exact(CHANNELS).any(|frame| frame[0] != frame[1]));
        assert_eq!(result[0].1, SLEW_FRAMES);
        let evidence = rx.take_decode_evidence();
        assert_eq!((evidence.original_frames, evidence.plc_frames), (2 * FRAMES as u64, 0));
        (result, next_due)
    };
    assert_eq!(run(true), run(false));
}

#[test]
fn only_a_valid_original_at_the_exact_decoder_head_can_own_a_cue() {
    let encoded = records(3);
    for kind in ["absent", "repeat", "successor", "corrupt lane"] {
        let (mut rx, out) = running(&encoded[0], Instant::now());
        out.owes_recovery.set(true);
        let due = rx.deadline.unwrap();
        let before = due - Duration::from_millis(1);
        match kind {
            "absent" => {}
            "repeat" => { rx.ingest_repeat(&encoded[1], before, None); }
            "successor" => { rx.ingest(&encoded[2], before); }
            "corrupt lane" => {
                let mut broken = encoded[1].clone();
                let second_lane = HEADER + (broken.len() - HEADER) / CHANNELS;
                broken[second_lane..].fill(0xff);
                rx.ingest(&broken, before);
            }
            _ => unreachable!(),
        }
        out.poll(&mut rx, before);
        assert_eq!(out.offered.get(), 0, "{kind}");
        assert!(out.played.borrow().is_empty(), "{kind}");
        assert_eq!(rx.next, Some(1), "{kind}");
        assert_eq!(rx.take_decode_evidence().plc_frames, 0, "{kind}");
    }
}

#[test]
fn predictor_reset_cancels_unpublished_cue() {
    let encoded = records(2);
    let (mut rx, out) = running(&encoded[0], Instant::now());
    out.owes_recovery.set(true);
    let before = rx.deadline.unwrap() - Duration::from_millis(1);
    rx.ingest(&encoded[1], before);
    out.poll(&mut rx, before);
    assert!(out.pending.borrow().is_some());
    rx.reset(before);
    out.poll(&mut rx, before + FRAME_TIME);
    assert_eq!((out.cancelled.get(), out.promotes.get()), (1, 0));
    assert!(out.played.borrow().is_empty());
}

#[test]
fn late_native_for_an_open_provisional_source_cannot_arm_a_second_cue() {
    let encoded = records(2);
    let (mut rx, out) = running(&encoded[0], Instant::now());
    let due = rx.deadline.unwrap();
    out.poll(&mut rx, due);
    assert!(out.provisional.get());
    out.owes_recovery.set(true);
    let late = due + Duration::from_millis(1);
    assert_eq!(rx.ingest(&encoded[1], late), Arrival::Standby);
    out.poll(&mut rx, late);
    assert!(!out.provisional.get());
    assert_eq!((out.offered.get(), out.promotes.get()), (0, 0));
    assert_eq!(rx.take_decode_evidence().original_frames, FRAMES as u64);
}

#[test]
fn a_retired_cue_charges_no_debt_and_never_replays_its_prefix() {
    let encoded = records(2);
    let (mut rx, out) = running(&encoded[0], Instant::now());
    rx.applied_extra = 42;
    rx.target_extra = 0;
    out.owes_recovery.set(true);
    let due = rx.deadline.unwrap();
    let before = due - Duration::from_millis(1);
    rx.ingest(&encoded[1], before);
    out.poll(&mut rx, before);
    assert_eq!(out.offered.get(), 1);
    let prior_originals = rx.hold_recovery.originals;
    let prior_adverse = rx.hold_recovery.adverse;
    let prior_missing = rx.missing;
    out.refuse_promotion.set(true);
    out.poll(&mut rx, due);
    out.poll(&mut rx, due + Duration::from_micros(20));
    assert_eq!(rx.applied_extra, 42);
    assert_eq!(rx.hold_recovery.originals, prior_originals);
    assert_eq!(rx.hold_recovery.adverse, prior_adverse);
    assert_eq!(rx.missing, prior_missing);
    assert_eq!(rx.next, Some(2));
    assert_eq!((out.cancelled.get(), out.promotes.get()), (1, 0));
    assert!(out.played.borrow().is_empty());
}

#[test]
fn an_expired_cue_preserves_ordinary_expiry_and_cannot_publish() {
    let encoded = records(2);
    let start = Instant::now();
    let run = |cue: bool| {
        let (mut rx, out) = running(&encoded[0], start);
        rx.applied_extra = 42;
        rx.target_extra = 0;
        out.owes_recovery.set(cue);
        let due = rx.deadline.unwrap();
        let before = due - Duration::from_millis(1);
        rx.ingest(&encoded[1], before);
        let expires = rx.blocks.iter().find(|b| b.sequence == 1)
            .expect("the head is queued").decision_expiry(due);
        out.poll(&mut rx, before);
        assert_eq!(out.offered.get(), usize::from(cue));
        out.poll(&mut rx, expires + Duration::from_nanos(1));
        assert_eq!(out.cancelled.get(), usize::from(cue));
        assert_eq!(out.promotes.get(), 0);
        assert!(out.played.borrow().is_empty());
        let evidence = rx.take_decode_evidence();
        (
            rx.next, rx.deadline, rx.missing, rx.applied_extra, rx.hold_recovery.originals,
            rx.hold_recovery.adverse, evidence.original_frames, evidence.plc_frames,
        )
    };
    assert_eq!(run(true), run(false));
}

fn pending_original(encoded: &[Vec<u8>]) -> (Playback, Output, Instant) {
    let (mut rx, out) = running(&encoded[0], Instant::now());
    out.owes_recovery.set(true);
    rx.applied_extra = 42;
    rx.target_extra = 0;
    let due = rx.deadline.unwrap();
    let before = due - Duration::from_millis(1);
    assert_eq!(rx.ingest(&encoded[1], before), Arrival::Accepted { signal: true });
    out.poll(&mut rx, before);
    assert_eq!(out.offered.get(), 1);
    (rx, out, due)
}

fn assert_half_retired(mut rx: Playback, out: Output, encoded: &[u8], heard: Vec<i16>, at: Instant) {
    let originals = rx.hold_recovery.originals;
    let adverse = rx.hold_recovery.adverse;
    let missing = rx.missing;
    out.poll(&mut rx, at);
    assert_eq!(rx.next, Some(2), "a consumed original cannot be admissible again");
    assert_eq!(rx.applied_extra, 42);
    assert_eq!(rx.hold_recovery.originals, originals);
    assert_eq!(rx.hold_recovery.adverse, adverse);
    assert_eq!(rx.missing, missing);
    assert_eq!(rx.ingest(encoded, at + Duration::from_nanos(1)), Arrival::Ignored);
    out.poll(&mut rx, at + Duration::from_nanos(1));
    assert_eq!((out.cancelled.get(), out.promotes.get(), out.offered.get()), (1, 0, 1));
    assert_eq!(out.played.take(), vec![(heard, 0)]);
}

#[test]
fn extending_queued_expiry_does_not_replay_a_physically_started_original() {
    let encoded = records(2);
    let (mut rx, out, due) = pending_original(&encoded);
    let heard = out.play_first_half(due);
    let (_, original_expiry) = out.window.get().unwrap();
    let block = rx.blocks.iter_mut().find(|b| b.sequence == 1).unwrap();
    block.expires = original_expiry + FRAME_TIME;
    assert!(block.decision_expiry(due) > original_expiry);
    assert_half_retired(rx, out, &encoded[1], heard, original_expiry + Duration::from_nanos(1));
}

#[test]
fn changed_receipt_cannot_rearm_a_source_after_the_speaker_claimed_its_prefix() {
    let encoded = records(2);
    let (mut rx, out, due) = pending_original(&encoded);
    let block = rx.blocks.iter_mut().find(|b| b.sequence == 1).unwrap();
    block.received += Duration::from_micros(10);
    assert!(block.received < due);
    // The route can claim at D even before the worker observes the changed identity.
    let heard = out.play_first_half(due);
    assert_half_retired(rx, out, &encoded[1], heard, due + Duration::from_micros(1));
}

#[test]
fn decoder_epoch_reset_accepts_reused_sequence_without_playing_the_old_suffix() {
    let mut encoded = records(3);
    let (mut rx, out, due) = pending_original(&encoded);
    let heard = out.play_first_half(due);
    let reset = due + Duration::from_micros(1);
    rx.reset(reset);
    out.owes_recovery.set(false);
    // Use a different payload at n on the new timeline. Compare with an entirely
    // fresh decoder to expose either a stale suffix or a stale LC3 predictor.
    encoded[2][..HEADER].copy_from_slice(&typed_header(1, true, 1, PrimaryFormat::Lc3Stereo10, false));
    let fresh = &encoded[2];
    let mut clean_rx = Playback::new(PrimaryDecoder::new().unwrap(), reset);
    let clean_out = Output::default();
    assert_eq!(clean_rx.ingest(fresh, reset), Arrival::Accepted { signal: true });
    assert_eq!(rx.ingest(fresh, reset), Arrival::Accepted { signal: true });
    let new_due = clean_rx.deadline.unwrap();
    assert_eq!(rx.deadline, Some(new_due));
    clean_out.poll(&mut clean_rx, new_due);
    out.poll(&mut rx, new_due);
    let mut want = vec![(heard, 0)];
    let fresh_output = clean_out.played.take();
    assert_eq!(fresh_output.len(), 1);
    assert_eq!(fresh_output[0].0.len(), FRAME_SAMPLES);
    want.extend(fresh_output);
    assert_eq!(out.played.take(), want);
    assert_eq!((out.cancelled.get(), out.promotes.get()), (1, 0));
    assert_eq!(rx.next, Some(2));
}

#[test]
fn distant_original_settles_the_parked_source_before_restarting_the_predictor() {
    let mut encoded = records(3);
    let (mut rx, out, due) = pending_original(&encoded);
    let heard = out.play_first_half(due);
    let now = due + Duration::from_micros(125);
    let far_sequence = 1 + 2 * MAX_REORDER;
    encoded[2][..HEADER].copy_from_slice(&typed_header(
        far_sequence, true, 1, PrimaryFormat::Lc3Stereo10, false,
    ));
    let far = &encoded[2];
    let capacity = OutputCapacity {
        writable_frames: 8 * FRAMES,
        staging_advance: 0,
        route_frames: 140,
        playing_route: None,
        callback_frames: FRAMES,
        stable_callback: None,
    };
    let accept = |rx: &mut Playback| rx.ingest_record(far, now, None, false, Some(capacity));
    assert_eq!(accept(&mut rx), Arrival::SettleBeforeRestart);
    assert_eq!((rx.next, rx.deadline), (Some(1), Some(due)));
    assert!(out.pending.borrow().is_some());
    assert!(rx.blocks.iter().all(|block| block.sequence != far_sequence));

    // The worker dispatches exactly one source between the two intake attempts.
    out.poll(&mut rx, now);
    assert_eq!(rx.next, Some(2));
    assert_eq!((out.cancelled.get(), out.promotes.get()), (1, 0));
    assert_eq!(rx.applied_extra, 42);
    assert_eq!(accept(&mut rx), Arrival::Accepted { signal: true });
    assert_eq!(rx.next, Some(far_sequence));
    assert_eq!(out.played.take(), vec![(heard, 0)]);

    let mut clean = Playback::new(PrimaryDecoder::new().unwrap(), now);
    let clean_out = Output::default();
    assert_eq!(clean.ingest(far, now), Arrival::Accepted { signal: true });
    let clean_due = clean.deadline.unwrap();
    let far_due = rx.deadline.unwrap();
    clean_out.poll(&mut clean, clean_due);
    out.poll(&mut rx, far_due);
    assert_eq!(rx.next, Some(far_sequence + 1));
    let actual = out.played.take();
    let fresh = clean_out.played.take();
    assert_eq!((actual.len(), fresh.len()), (1, 1));
    assert_eq!(actual[0].0, fresh[0].0, "far original must decode from the reset predictor");
    // Reordered bookkeeping may still credit a network receipt for the old slot.
    // Retry after comparing fresh PCM so adaptation cannot affect the oracle.
    assert!(matches!(rx.ingest(&encoded[1], far_due), Arrival::Ignored | Arrival::Late));
    out.poll(&mut rx, far_due);
    assert!(out.played.borrow().is_empty());
}

#[test]
fn unstarted_speaker_preserves_every_contiguous_original_and_its_predictor() {
    let encoded = records(2);
    let mut reference = None;
    for delay_ms in [0, 10, 30, 80] {
        let at = Instant::now();
        let mut rx = Playback::new(PrimaryDecoder::new().unwrap(), at);
        let out = Output::default();
        out.awaiting_reader.set(true);
        assert_eq!(
            rx.ingest(&encoded[0], at),
            Arrival::Accepted { signal: true }
        );
        for ms in 0..=delay_ms + 32 {
            let now = at + Duration::from_millis(ms);
            if ms == delay_ms {
                assert_eq!(
                    rx.ingest(&encoded[1], now),
                    Arrival::Accepted { signal: true }
                );
            }
            out.poll(&mut rx, now);
        }
        assert_eq!(rx.next, Some(2));
        assert_eq!(rx.next_wake(), None, "polling an unopened speaker");
        let audio = out.played.take();
        assert_eq!(
            audio.len(),
            2,
            "padding entered startup queue at {delay_ms} ms"
        );
        assert!(audio[0].0.iter().any(|&s| s != 0));
        if let Some(reference) = &reference {
            assert_eq!(&audio, reference);
        } else {
            reference = Some(audio);
        }
        let evidence = rx.take_decode_evidence();
        assert_eq!(evidence.original_frames, (FRAMES * 2) as u64);
        assert_eq!(evidence.plc_frames, 0);
        assert_eq!(rx.take_lost_packets(), 0);
    }
}

#[test]
fn startup_wait_ends_on_a_proven_gap_or_an_actual_reader() {
    let encoded = records(3);
    for missing_first in [false, true] {
        let at = Instant::now();
        let mut rx = Playback::new(PrimaryDecoder::new().unwrap(), at);
        let out = Output::default();
        out.awaiting_reader.set(true);
        rx.ingest(&encoded[0], at);
        for ms in 0..80 {
            out.poll(&mut rx, at + Duration::from_millis(ms));
        }
        assert_eq!(rx.next, Some(1));
        assert_eq!(rx.next_wake(), None);
        assert_eq!(
            out.played.take().len(),
            1,
            "first note was withheld from startup"
        );
        let start = at + Duration::from_millis(80);
        if missing_first {
            assert_eq!(
                rx.ingest(&encoded[2], start),
                Arrival::Accepted { signal: true }
            );
            for ms in 0..25 {
                out.poll(&mut rx, start + Duration::from_millis(ms));
            }
            assert_eq!(rx.last_original_end, Some(3));
            assert_eq!(rx.next, Some(3));
            let evidence = rx.take_decode_evidence();
            assert_eq!(evidence.plc_frames, FRAMES as u64);
            assert_eq!(evidence.original_frames, (FRAMES * 2) as u64);
        } else {
            out.awaiting_reader.set(false);
            out.poll(&mut rx, start);
            assert_eq!(rx.deadline, Some(start + JITTER_HOLD));
            assert_eq!(rx.next, Some(1));
        }
    }
}

#[test]
fn an_unopened_speaker_waits_for_an_overtaken_original_in_the_first_resumed_batch() {
    let at = Instant::now();
    let encoded = records(3);
    let out = Output::default();
    out.awaiting_reader.set(true);
    let mut rx = Playback::new(PrimaryDecoder::new().unwrap(), at);
    rx.ingest(&encoded[0], at);
    for ms in 0..30 {
        out.poll(&mut rx, at + Duration::from_millis(ms));
    }
    let second = at + Duration::from_millis(30);
    assert_eq!(
        rx.ingest(&encoded[2], second),
        Arrival::Accepted { signal: true }
    );
    out.poll(&mut rx, second);
    out.poll(&mut rx, second + Duration::from_millis(2));
    assert_eq!(rx.next, Some(1), "the reader has consumed no source");
    assert_eq!(
        rx.ingest(&encoded[1], second + Duration::from_millis(3)),
        Arrival::Accepted { signal: true }
    );
    for ms in 3..32 {
        out.poll(&mut rx, second + Duration::from_millis(ms));
    }
    assert_eq!(out.played.take().len(), 3);
    let evidence = rx.take_decode_evidence();
    assert_eq!(evidence.original_frames, 3 * FRAMES as u64);
    assert_eq!(evidence.plc_frames, 0);
}

#[test]
fn failed_registration_retries_the_same_prepared_source() {
    let encoded = records(3);
    for retry in [false, true] {
        let (mut rx, out) = running(&encoded[0], Instant::now());
        out.owes_recovery.set(true);
        out.refuse_park.set(true);
        let due = rx.deadline.unwrap();
        let before = due - Duration::from_millis(2);
        rx.ingest(&encoded[1], before);
        out.poll(&mut rx, before);
        let key = rx.cue_buffer.as_ref().unwrap().prepared.unwrap();
        let expected = rx.cue_buffer.as_ref().unwrap().pcm;
        assert_eq!(out.offered.get(), 0);
        assert_eq!(rx.take_decode_evidence().original_frames, 0);
        out.refuse_park.set(!retry);
        out.poll(&mut rx, before + Duration::from_millis(1));
        assert_eq!(rx.cue_buffer.as_ref().unwrap().prepared, Some(key));
        assert_eq!(out.offered.get(), usize::from(retry));
        out.poll(&mut rx, due);
        assert_eq!(out.played.take(), vec![(expected.to_vec(), 0)]);
        assert!(rx.cue_buffer.as_ref().unwrap().prepared.is_none());
        assert_eq!(rx.take_decode_evidence().original_frames, FRAMES as u64);
    }
}
