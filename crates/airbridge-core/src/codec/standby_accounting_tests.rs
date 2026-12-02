use super::*;
use crate::standby::Ticket;
use std::cell::Cell;

const ROUTE: u64 = 7;
const FRAMES: usize = FRAME_SAMPLES / CHANNELS;

struct Race {
    original_wins: bool,
    retired: Cell<bool>,
    output_epoch: Cell<u64>,
    claimed: Cell<bool>,
    finishes: Cell<usize>,
    offered_tag: Cell<Option<AudioTag>>,
}

impl StandbyOutput for Race {
    fn standby_route_current(&self, slot: StagedSlot) -> bool {
        !self.retired.get() && !self.standby_route_replaced(slot)
    }
    fn standby_route_replaced(&self, slot: StagedSlot) -> bool {
        self.output_epoch.get() != slot.route
    }

    fn standby_arm(&self, route: u64, fallback: &[i16]) -> Option<StagedSlot> {
        assert_eq!(fallback.len(), FRAME_SAMPLES);
        Some(StagedSlot::for_test(
            Ticket {
                bank: 0,
                generation: 128,
            },
            route,
            0,
        ))
    }
    fn standby_fallback(&self, _: StagedSlot) -> bool {
        self.claimed.get()
    }
    fn standby_offer(&self, _: StagedSlot, _: &[i16], tag: Option<AudioTag>) -> bool {
        self.offered_tag.set(tag);
        self.claimed.set(!self.original_wins);
        self.original_wins
    }
    fn standby_seal(&self, _: StagedSlot) {
        self.claimed.set(true);
    }
    fn standby_finish(&self, _: StagedSlot, _: Option<AudioTag>, _: OutputState) -> Option<u64> {
        self.finishes.set(self.finishes.get() + 1);
        (!self.retired.get()).then_some(ROUTE)
    }
}

fn record(seq: u64) -> Vec<u8> {
    let plan = PrimaryEncoding::new(START_RATE, 1);
    let mut bytes = [0; MAX_PACKET];
    let len = PrimaryEncoder::new()
        .unwrap()
        .encode(&[1700; FRAME_SAMPLES], plan, &mut bytes)
        .unwrap();
    [
        typed_header(seq, true, 1, plan.format, false).as_slice(),
        &bytes[..len],
    ]
    .concat()
}

fn room() -> OutputCapacity {
    OutputCapacity {
        writable_frames: FRAMES * 9,
        staging_advance: 0,
        route_frames: 494,
        playing_route: Some(ROUTE),
        callback_frames: FRAMES,
        stable_callback: None,
    }
}

fn poll(rx: &mut Playback, sink: &Race, at: Instant) {
    rx.drain_to_route_budget(
        at,
        Some(sink),
        1,
        || (ROUTE, room()),
        |_, _, _| 0,
        |route, _, _, _, _, _| Some(route),
    );
}

fn running(wins: bool) -> (Playback, Race, Instant) {
    let now = Instant::now();
    let mut rx = Playback::new(PrimaryDecoder::new().unwrap(), now);
    rx.set_protection_preference(100);
    let sink = Race {
        original_wins: wins,
        retired: Cell::new(false),
        output_epoch: Cell::new(ROUTE),
        claimed: Cell::new(false),
        finishes: Cell::new(0),
        offered_tag: Cell::new(None),
    };
    assert_eq!(
        rx.ingest_record(&record(0), now, None, false, Some(room())),
        Arrival::Accepted { signal: true }
    );
    let first = rx.deadline.unwrap();
    poll(&mut rx, &sink, first);
    let due = rx.deadline.unwrap();
    poll(&mut rx, &sink, due);
    assert!(
        rx.open_source.is_some(),
        "the late packet must race a real staged LC3 fallback"
    );
    assert_eq!(rx.next, Some(1));
    rx.take_decode_evidence();
    (rx, sink, due)
}

#[test]
fn claimed_before_original_offer_counts_one_late_and_no_network_loss() {
    let (mut rx, sink, due) = running(false);
    let now = due + Duration::from_millis(1);
    let bytes = record(1);
    assert_eq!(
        rx.ingest_record(&bytes, now, None, false, Some(room())),
        Arrival::Standby
    );
    poll(&mut rx, &sink, now);
    let evidence = rx.take_decode_evidence();
    assert_eq!(sink.finishes.get(), 1);
    assert_eq!(
        (
            evidence.standby_received_packets,
            evidence.standby_late_packets
        ),
        (0, 1)
    );
    assert_eq!(
        (evidence.plc_frames, evidence.original_frames),
        (FRAMES as u64, 0)
    );
    assert_eq!(rx.next, Some(2));
    assert!(rx.provisional.is_empty());
    assert_eq!(rx.target_extra, LATE_HOLD_STEP);
    assert_eq!(
        rx.arrivals.count, 2,
        "one native arrival-tail sample per source"
    );
    assert_eq!(
        rx.ingest_record(&bytes, now, None, false, Some(room())),
        Arrival::Ignored
    );
    assert_eq!(
        rx.ingest_record(&record(2), now, None, false, Some(room())),
        Arrival::Accepted { signal: true }
    );
    rx.finalize_missing(now + LATE_GRACE);
    assert_eq!(rx.take_lost_packets(), 0);
    assert_eq!(rx.take_decode_evidence().standby_late_packets, 0);
}

#[test]
fn original_winner_counts_once_and_never_conceals_next_source_on_same_intake() {
    let (mut rx, sink, due) = running(true);
    let now = due + Duration::from_millis(1);
    assert_eq!(
        rx.ingest_record(&record(1), now, None, false, Some(room())),
        Arrival::Standby
    );
    // Simulate a delayed scheduler waking after many ordinary deadlines: the
    // contested packet is complete and eligible within its original window.
    poll(&mut rx, &sink, now + FRAME_TIME * 3);
    let evidence = rx.take_decode_evidence();
    assert_eq!(sink.finishes.get(), 1);
    assert_eq!(rx.next, Some(2));
    assert_eq!(
        (
            evidence.standby_received_packets,
            evidence.standby_received_signal_packets,
            evidence.standby_late_packets
        ),
        (1, 1, 0)
    );
    assert_eq!(
        (evidence.original_frames, evidence.plc_frames),
        (FRAMES as u64, 0)
    );
}

#[test]
fn repeat_only_after_physical_claim_confirms_missing_native_but_earns_no_late_receipt() {
    let (mut rx, sink, due) = running(false);
    let now = due + Duration::from_millis(1);
    assert_eq!(
        rx.ingest_record(&record(1), now, None, true, Some(room())),
        Arrival::Repeat
    );
    sink.claimed.set(true);
    poll(&mut rx, &sink, now);
    let evidence = rx.take_decode_evidence();
    assert_eq!(
        (
            evidence.standby_late_packets,
            evidence.standby_received_packets,
            evidence.fec_frames
        ),
        (0, 0, 0)
    );
    assert_eq!(rx.take_lost_packets(), 0);
    rx.finalize_missing(now + LATE_GRACE);
    assert_eq!(rx.take_lost_packets(), 1);
    assert_eq!(rx.take_lost_packets(), 0);
}

#[test]
fn distant_confirmed_restart_settles_published_interval_before_predictor_reset() {
    let (mut rx, sink, due) = running(false);
    let now = due + Duration::from_millis(1);
    let future = record(50);
    assert_eq!(
        rx.ingest_record(&future, now, None, false, Some(room())),
        Arrival::SettleBeforeRestart
    );
    assert_eq!(rx.next, Some(1));
    poll(&mut rx, &sink, now);
    assert_eq!(sink.finishes.get(), 1);
    assert_eq!(rx.next, Some(2));
    assert_eq!(
        rx.ingest_record(&future, now, None, false, Some(room())),
        Arrival::Accepted { signal: true }
    );
    assert_eq!(rx.next, Some(50));
    assert!(rx.open_source.is_none());
    assert_eq!(rx.take_decode_evidence().plc_frames, FRAMES as u64);
}

#[test]
fn native_received_as_old_route_retires_does_not_earn_network_loss_or_extra_hold() {
    let (mut rx, sink, due) = running(false);
    let now = due + Duration::from_millis(1);
    let bytes = record(1);
    assert_eq!(
        rx.ingest_record(&bytes, now, None, false, Some(room())),
        Arrival::Standby
    );
    sink.claimed.set(true);
    sink.retired.set(true);
    poll(&mut rx, &sink, now);
    let evidence = rx.take_decode_evidence();
    assert_eq!(
        (
            evidence.standby_received_packets,
            evidence.standby_late_packets
        ),
        (1, 0)
    );
    assert!(rx.provisional.is_empty());
    assert_eq!(rx.target_extra, 0);
    assert_eq!(rx.take_lost_packets(), 0);
}

#[cfg(feature = "audio-latency")]
#[test]
fn eligible_repeat_preserves_its_own_tag_and_does_not_launder_late_native_provenance() {
    let tag = Some(AudioTag {
        commitment: Some(crate::latency::PresentationCommitment::for_test()),
        frame: 260,
        timing: crate::latency::CaptureTiming {
            time_ns: 15_000_000,
            uncertainty_ns: 3,
        },
    });
    for after_cutoff in [false, true] {
        for repeat_tag in [None, tag] {
            let (mut rx, sink, due) = running(true);
            let bytes = record(1);
            let repeat_at = due + Duration::from_millis(1);
            let cutoff = rx.open_source.unwrap().cutoff;
            let native_at = if after_cutoff { cutoff + Duration::from_micros(1) } else { cutoff };
            assert_eq!(
                rx.ingest_record(&bytes, repeat_at, repeat_tag, true, Some(room())),
                Arrival::Repeat
            );
            assert_eq!(
                rx.ingest_record(&bytes, native_at, tag, false, Some(room())),
                Arrival::Standby
            );
            poll(&mut rx, &sink, native_at);
            let e = rx.take_decode_evidence();
            if after_cutoff {
                assert_eq!(sink.offered_tag.get(), repeat_tag);
                assert_eq!((e.standby_received_packets, e.standby_late_packets), (0, 1));
                assert_eq!(
                    (e.original_frames, e.repeat_frames, e.fec_frames),
                    (0, FRAMES as u64, FRAMES as u64)
                );
                assert!(rx.schedule.original_frontier.is_none());
                assert_eq!(rx.target_extra, LATE_HOLD_STEP);
            } else {
                assert_eq!(sink.offered_tag.get(), tag);
                assert_eq!((e.standby_received_packets, e.standby_late_packets), (1, 0));
                assert_eq!(
                    (e.original_frames, e.repeat_frames, e.fec_frames),
                    (FRAMES as u64, 0, 0)
                );
                assert!(rx.schedule.original_frontier.is_some());
            }
            assert_eq!(rx.take_lost_packets(), 0);
            assert_eq!(e.plc_frames, 0);
            assert_eq!(rx.arrivals.count, 2);
        }
    }
}

#[test]
fn route_retired_after_repeat_offer_cannot_turn_a_received_native_into_adversity() {
    let (mut rx, sink, due) = running(true);
    let bytes = record(1);
    let repeat_at = due + Duration::from_millis(1);
    let native_at = rx.open_source.unwrap().cutoff + Duration::from_micros(1);
    assert_eq!(rx.ingest_record(&bytes, repeat_at, None, true, Some(room())), Arrival::Repeat);
    assert_eq!(rx.ingest_record(&bytes, native_at, None, false, Some(room())), Arrival::Standby);
    assert!(!rx.hold_recovery.adverse);
    sink.retired.set(true);
    poll(&mut rx, &sink, native_at);
    let e=rx.take_decode_evidence();
    assert_eq!((e.standby_received_packets,e.standby_late_packets),(1,0));
    assert_eq!(rx.target_extra,0);
    let settled_quality = rx.quality_sample(native_at);
    assert_eq!((rx.hold_recovery.adverse, settled_quality), (false, Some(0)));
    assert_eq!(rx.take_lost_packets(),0);
}

fn deliver_late_original(rx: &mut Playback, sink: &Race, sequence: u64) -> Instant {
    let due = rx.deadline.unwrap();
    if rx.open_source.is_none() {
        poll(rx, sink, due);
    }
    assert_eq!(rx.open_source.unwrap().sequence, sequence);
    let at = due + Duration::from_millis(1);
    assert_eq!(
        rx.ingest_record(&record(sequence), at, None, false, Some(room())),
        Arrival::Standby
    );
    poll(rx, sink, at);
    assert!(rx.open_source.is_none());
    assert_eq!(rx.next, Some(sequence + 1));
    at
}

fn offer_regular(rx: &mut Playback, route: u64) {
    let due = rx.deadline.unwrap();
    let seq = rx.next.unwrap();
    let capacity = OutputCapacity {
        playing_route: Some(route),
        ..room()
    };
    assert_eq!(
        rx.ingest_record(
            &record(seq),
            due - Duration::from_millis(1),
            None,
            false,
            Some(capacity)
        ),
        Arrival::Accepted { signal: true }
    );
}

fn publish_regular(rx: &mut Playback, sink: &Race, route: u64, accepts: bool) -> usize {
    let due = rx.deadline.unwrap();
    let mut width = None;
    rx.drain_to_route_budget(
        due,
        Some(sink),
        1,
        || {
            (
                route,
                OutputCapacity {
                    playing_route: Some(route),
                    ..room()
                },
            )
        },
        |_, _, _| 0,
        |epoch, pcm, concealed, _, _, _| {
            assert!(!concealed);
            assert_eq!(epoch, route);
            assert!(width.replace(pcm.len() / CHANNELS).is_none());
            accepts.then_some(epoch)
        },
    );
    width.expect("a regular native source was due")
}

#[test]
fn deferred_pressure_coalesces_consecutive_valid_late_winners_and_slews_on_regular_audio() {
    for consecutive in [1_u64, 2, 3] {
        let (mut rx, sink, _) = running(true);
        for n in 1..=consecutive {
            deliver_late_original(&mut rx, &sink, n);
            assert_eq!((rx.target_extra, rx.applied_extra), (0, 0));
            assert!(rx.schedule.deferred_pressure.is_some());
        }
        assert_eq!(sink.finishes.get(), consecutive as usize);
        let dupe_at = rx.deadline.unwrap() - Duration::from_millis(2);
        assert_eq!(
            rx.ingest_record(&record(consecutive), dupe_at, None, false, Some(room())),
            Arrival::Ignored
        );
        offer_regular(&mut rx, ROUTE);
        assert_eq!(
            publish_regular(&mut rx, &sink, ROUTE, true),
            FRAMES + SLEW_FRAMES
        );
        assert_eq!(
            (rx.target_extra, rx.applied_extra),
            (LATE_HOLD_STEP, SLEW_FRAMES)
        );
        assert!(rx.schedule.deferred_pressure.is_none());
        offer_regular(&mut rx, ROUTE);
        assert_eq!(
            publish_regular(&mut rx, &sink, ROUTE, true),
            FRAMES + SLEW_FRAMES
        );
        assert_eq!(
            (rx.target_extra, rx.applied_extra),
            (LATE_HOLD_STEP, 2 * SLEW_FRAMES)
        );
        let e = rx.take_decode_evidence();
        assert_eq!(e.standby_received_packets, consecutive);
        assert_eq!(e.standby_late_packets, 0);
        assert_eq!(
            (e.plc_frames, e.fec_frames, e.original_frames),
            (0, 0, (consecutive + 2) * FRAMES as u64)
        );
        assert_eq!(rx.quality_sample(rx.deadline.unwrap()), Some(0));
        assert_eq!(rx.take_lost_packets(), 0);
    }
}

#[test]
fn deferred_pressure_cannot_raise_hold_after_reset_route_change_or_rejected_write() {
    for interruption in ["reset", "new route", "device stopped", "write rejected"] {
        let (mut rx, sink, _) = running(true);
        let at = deliver_late_original(&mut rx, &sink, 1);
        assert!(rx.schedule.deferred_pressure.is_some());
        if interruption == "reset" {
            rx.reset(at);
            assert!(rx.schedule.deferred_pressure.is_none());
            assert_eq!(
                rx.ingest_record(&record(90), at, None, false, Some(room())),
                Arrival::Accepted { signal: true }
            );
            assert_eq!(publish_regular(&mut rx, &sink, ROUTE, true), FRAMES);
        } else if interruption == "new route" || interruption == "device stopped" {
            let route = if interruption == "new route" {
                ROUTE + 1
            } else {
                ROUTE
            };
            sink.retired.set(interruption == "device stopped");
            offer_regular(&mut rx, route);
            assert_eq!(publish_regular(&mut rx, &sink, route, true), FRAMES);
            assert!(rx.schedule.deferred_pressure.is_none());
            sink.retired.set(false);
            offer_regular(&mut rx, ROUTE);
            assert_eq!(publish_regular(&mut rx, &sink, ROUTE, true), FRAMES);
        } else {
            offer_regular(&mut rx, ROUTE);
            publish_regular(&mut rx, &sink, ROUTE, false);
        }
        assert_eq!(
            (rx.target_extra, rx.applied_extra),
            (0, 0),
            "{interruption}"
        );
        assert!(rx.late_hold_until.is_none(), "{interruption}");
    }
}

#[test]
fn exact_repeat_after_primary_deadline_cannot_earn_deferred_lateness() {
    let (mut rx, sink, due) = running(true);
    let now = due + Duration::from_millis(1);
    assert_eq!(
        rx.ingest_record(&record(1), now, None, true, Some(room())),
        Arrival::Repeat
    );
    poll(&mut rx, &sink, now);
    let e = rx.take_decode_evidence();
    assert_eq!(
        (e.repeat_frames, e.original_frames, e.plc_frames),
        (FRAMES as u64, 0, 0)
    );
    assert!(rx.schedule.deferred_pressure.is_none());
    offer_regular(&mut rx, ROUTE);
    assert_eq!(publish_regular(&mut rx, &sink, ROUTE, true), FRAMES);
    assert_eq!(rx.target_extra, 0);
}

#[test]
fn predecessor_repair_cannot_earn_deferred_lateness_for_the_missing_native() {
    let (mut rx, sink, due) = running(true);
    let now = due + Duration::from_millis(1);
    let mut carrier = record(2);
    let header = u32::from_le_bytes(carrier[..HEADER].try_into().unwrap()) | REPAIR;
    carrier[..HEADER].copy_from_slice(&header.to_le_bytes());
    carrier.insert(HEADER, 1);
    carrier.extend_from_slice(&record(1)[HEADER..]);
    assert_eq!(
        rx.ingest_record(&carrier, now, None, false, Some(room())),
        Arrival::Accepted { signal: true }
    );
    poll(&mut rx, &sink, now);
    let e = rx.take_decode_evidence();
    assert_eq!(
        (e.history_frames, e.original_frames, e.plc_frames),
        (FRAMES as u64, 0, 0)
    );
    assert!(rx.schedule.deferred_pressure.is_none());
    assert_eq!(publish_regular(&mut rx, &sink, ROUTE, true), FRAMES);
    assert_eq!(rx.target_extra, 0);
}

#[test]
fn exact_room_for_native_preserves_audio_and_defers_margin_until_room_is_available() {
    let (mut rx, sink, _) = running(true);
    deliver_late_original(&mut rx, &sink, 1);
    offer_regular(&mut rx, ROUTE);
    let due = rx.deadline.unwrap();
    let mut width = None;
    rx.drain_to_route_budget(
        due,
        Some(&sink),
        1,
        || {
            (
                ROUTE,
                OutputCapacity {
                    writable_frames: FRAMES,
                    ..room()
                },
            )
        },
        |_, _, _| 0,
        |route, pcm, concealed, _, _, _| {
            assert!(!concealed);
            assert!(width.replace(pcm.len() / CHANNELS).is_none());
            assert!(pcm.iter().any(|&sample| sample != 0));
            Some(route)
        },
    );
    assert_eq!(width, Some(FRAMES));
    assert_eq!(rx.next, Some(3));
    assert_eq!((rx.target_extra, rx.applied_extra), (0, 0));
    assert!(rx.schedule.deferred_pressure.is_some());
    offer_regular(&mut rx, ROUTE);
    assert_eq!(
        publish_regular(&mut rx, &sink, ROUTE, true),
        FRAMES + SLEW_FRAMES
    );
    assert_eq!(
        (rx.target_extra, rx.applied_extra),
        (LATE_HOLD_STEP, SLEW_FRAMES)
    );
    assert!(rx.schedule.deferred_pressure.is_none());
    let e = rx.take_decode_evidence();
    assert_eq!(
        (e.original_frames, e.plc_frames, e.fec_frames),
        (3 * FRAMES as u64, 0, 0)
    );
}

#[test]
fn deferred_pressure_at_cap_retires_without_renewing_existing_hold() {
    for (reserve, accepts) in [
        (MAX_EXTRA_FRAMES - 1, true),
        (MAX_EXTRA_FRAMES, true),
        (MAX_EXTRA_FRAMES + FRAMES_PER_MS, true),
        (MAX_EXTRA_FRAMES + FRAMES_PER_MS, false),
    ] {
        let (mut rx, sink, _) = running(true);
        let rescued_at = deliver_late_original(&mut rx, &sink, 1);
        assert!(rx.schedule.deferred_pressure.is_some());

        // Arrival jitter can already have funded this reserve by the time
        // an ordinary publication can apply the rescued source's request.
        rx.target_extra = reserve;
        rx.applied_extra = reserve;
        let existing_hold = rescued_at + LATE_HOLD_WINDOW - Duration::from_millis(100);
        rx.late_hold_until = Some(existing_hold);
        let decay = rx.decay_at;
        rx.hold_recovery.clear();
        offer_regular(&mut rx, ROUTE);
        let due = rx.deadline.unwrap();
        let width = publish_regular(&mut rx, &sink, ROUTE, accepts);
        assert!(rx.schedule.deferred_pressure.is_none());
        if reserve < MAX_EXTRA_FRAMES {
            assert_eq!(width, FRAMES + 1);
            assert_eq!(
                (rx.target_extra, rx.applied_extra),
                (MAX_EXTRA_FRAMES, MAX_EXTRA_FRAMES)
            );
            assert_eq!(rx.late_hold_until, Some(rescued_at + LATE_HOLD_WINDOW));
            assert_eq!(rx.decay_at, due + HOLD_DECAY);
            assert!(rx.hold_recovery.adverse);
        } else {
            assert_eq!(width, FRAMES);
            assert_eq!((rx.target_extra, rx.applied_extra), (reserve, reserve));
            assert_eq!(rx.late_hold_until, Some(existing_hold));
            assert_eq!(rx.decay_at, decay);
            assert!(!rx.hold_recovery.adverse);
        }
        let evidence = rx.take_decode_evidence();
        assert_eq!(evidence.standby_received_packets, 1);
        assert_eq!(evidence.plc_frames, 0);
    }
}

#[path = "pressure_ready_tests.rs"]
mod pressure_ready_tests;

#[test]
fn a_retired_native_winner_cannot_qualify_or_postpone_hold_decay() {
    for at_deadline in [false, true] {
        for retired in [false, true] {
            let (mut rx, sink, due) = running(true);
            let now = if at_deadline { due } else { due + Duration::from_millis(1) };
            assert_eq!(rx.ingest_record(&record(1), now, None, false, Some(room())), Arrival::Standby);
            let prior_decay = rx.decay_at;
            let prior_cursor = rx.hold_recovery.cursor;
            // Race accepts the native in standby_offer. Retirement suppresses
            // standby_finish, as when the old speaker is dropped between them.
            sink.retired.set(retired);
            poll(&mut rx, &sink, now);
            let evidence = rx.take_decode_evidence();
            assert_eq!(evidence.original_frames, FRAMES as u64);
            assert_eq!((evidence.standby_received_packets, evidence.standby_late_packets), (1, 0));
            assert_eq!(rx.quality_sample(now), Some(0));
            assert_eq!(rx.take_lost_packets(), 0);
            assert_eq!((rx.applied_extra, rx.target_extra), (0, 0));
            let late_on_current = !at_deadline && !retired;
            assert_eq!(rx.schedule.deferred_pressure.is_some(), late_on_current);
            assert_eq!(rx.hold_recovery.adverse, late_on_current);
            assert_eq!(rx.decay_at, if late_on_current { now + HOLD_DECAY } else { prior_decay });
            assert_eq!(rx.hold_recovery.cursor, prior_cursor + usize::from(at_deadline && !retired));
        }
    }
}

#[test]
fn a_replaced_speaker_cannot_inherit_slew_credit_from_a_discarded_write() {
    for ordinary_growth in [0, 2] {
        for replace in [false, true] {
            let (mut rx, sink, _) = running(true);
            deliver_late_original(&mut rx, &sink, 1);
            rx.target_extra = ordinary_growth;
            offer_regular(&mut rx, ROUTE);
            let due = rx.deadline.unwrap();
            rx.drain_to_route_budget(
                due, Some(&sink), 1, || (ROUTE, room()),
                |_, _, _| 0,
                |route, pcm, _, _, _, _| {
                    assert_eq!(pcm.len() / CHANNELS, FRAMES + SLEW_FRAMES);
                    // The complete old write succeeded. The same physical FIFO can
                    // lose its active witness, or a route reset can discard it.
                    sink.retired.set(true);
                    if replace {
                        sink.output_epoch.set(route + 1);
                    }
                    Some(route)
                },
            );
            let retained = if replace { ordinary_growth } else { SLEW_FRAMES };
            assert!(rx.schedule.deferred_pressure.is_none());
            assert_eq!((rx.target_extra, rx.applied_extra), (ordinary_growth, retained));
            assert_eq!(rx.deadline.unwrap(), due + FRAME_TIME + DEADLINE_CORRECTION + frame_duration(retained));

            sink.retired.set(false);
            let route = sink.output_epoch.get();
            offer_regular(&mut rx, route);
            let mut credit = None;
            rx.drain_to_route_budget(
                rx.deadline.unwrap(), Some(&sink), 1,
                || (route, OutputCapacity { playing_route: Some(route), ..room() }),
                |_, _, _| 0,
                |owner, pcm, concealed, recovery, _, _| {
                    assert_eq!(owner, route);
                    assert_eq!(pcm.len() / CHANNELS, FRAMES);
                    assert!(!concealed);
                    credit = Some(recovery);
                    Some(owner)
                },
            );
            assert_eq!(credit, Some(retained - ordinary_growth));
        }
    }
}
