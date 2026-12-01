use super::*;
use std::cell::Cell;

const FRAMES: usize = FRAME_SAMPLES / CHANNELS;

fn record(seq: u64) -> Vec<u8> {
    let plan = PrimaryEncoding::new(START_RATE, 1);
    let mut bytes = [0; MAX_PACKET];
    let n = PrimaryEncoder::new()
        .unwrap()
        .encode(&[4000; FRAME_SAMPLES], plan, &mut bytes)
        .unwrap();
    [
        typed_header(seq, true, 1, plan.format, false).as_slice(),
        &bytes[..n],
    ]
    .concat()
}

fn capacity(writable_frames: usize) -> OutputCapacity {
    OutputCapacity {
        staging_advance: 0,
        writable_frames,
        route_frames: 0,
        playing_route: None,
        callback_frames: 0,
        stable_callback: None,
    }
}

fn receive(rx: &mut Playback, seq: u64, time: Instant, repeat: bool) -> Arrival {
    rx.ingest_record(&record(seq), time, None, repeat, Some(capacity(FRAMES)))
}

fn poll(rx: &mut Playback, time: Instant, writable: usize) -> Vec<bool> {
    let free = Cell::new(writable);
    let mut outputs = Vec::new();
    rx.drain_to_output(
        time,
        || ((), capacity(free.get())),
        |_, _, _| 0,
        |_, pcm, concealed, _, _, _| {
            free.set(
                free.get()
                    .checked_sub(pcm.len() / CHANNELS)
                    .expect("physical ring overfill"),
            );
            outputs.push(concealed);
        },
    );
    outputs
}

fn poll_with_ready_original(
    rx: &mut Playback,
    time: Instant,
    sequence: u64,
    writable: usize,
) -> Vec<bool> {
    let mut ready = Some(record(sequence));
    let intake_at = rx.ready_intake_at();
    crate::ready_audio::schedule(
        rx,
        intake_at,
        time,
        |rx| {
            let Some(packet) = ready.take() else {
                return false;
            };
            assert_eq!(
                rx.ingest_record(&packet, time, None, false, Some(capacity(writable))),
                Arrival::Accepted { signal: true }
            );
            true
        },
        || time,
        |rx, now| poll(rx, now, writable),
    )
}

#[test]
fn finite_block_expires_and_fresh_audio_resumes() {
    let start = Instant::now();
    let mut rx = Playback::new(PrimaryDecoder::new().unwrap(), start);
    assert_eq!(
        receive(&mut rx, 10, start, false),
        Arrival::Accepted { signal: true }
    );
    for ms in (8..=124).step_by(4) {
        assert!(poll(&mut rx, start + Duration::from_millis(ms), FRAMES - 1).is_empty());
    }
    let evidence = rx.take_decode_evidence();
    assert_eq!(evidence.reorder_discarded_slots, 1);
    assert_eq!(evidence.direct_expiry_discarded_slots, 1);
    let resume = start + Duration::from_secs(2);
    assert_eq!(receive(&mut rx, 10, resume, false), Arrival::Ignored);
    assert!(poll(&mut rx, resume, FRAMES).is_empty());
    assert_eq!(
        receive(&mut rx, 11, resume, false),
        Arrival::Accepted { signal: true }
    );
    assert_eq!(poll(&mut rx, resume + JITTER_HOLD, FRAMES), [false]);
}

#[test]
fn overdue_poll_refreshes_capacity_for_each_delivery() {
    for ms in [40, 90] {
        for next in [None, Some(false), Some(true)] {
            let start = Instant::now();
            let mut rx = Playback::new(PrimaryDecoder::new().unwrap(), start);
            assert_eq!(
                receive(&mut rx, 0, start, false),
                Arrival::Accepted { signal: true }
            );
            if let Some(repeat) = next {
                receive(&mut rx, 1, start + FRAME_TIME, repeat);
            }
            let late = start + Duration::from_millis(ms);
            assert_eq!(poll(&mut rx, late, FRAMES), [false]);
            assert!(poll(&mut rx, late + FRAME_TIME, 0).is_empty());
            let counts = rx.take_decode_evidence();
            assert_eq!(
                (counts.original_frames, counts.fec_frames, counts.plc_frames),
                (FRAMES as u64, 0, 0)
            );
            assert_eq!(poll(&mut rx, late + FRAME_TIME * 2, FRAMES).len(), 1);
            let resumed = rx.take_decode_evidence();
            if next.is_none() {
                assert_eq!(resumed.plc_frames, FRAMES as u64);
            }
        }
    }
}

#[test]
fn delayed_worker_decodes_already_readable_originals_before_concealing() {
    let start = Instant::now();
    let mut rx = Playback::new(PrimaryDecoder::new().unwrap(), start);
    assert_eq!(
        receive(&mut rx, 0, start, false),
        Arrival::Accepted { signal: true }
    );
    assert_eq!(poll(&mut rx, start + JITTER_HOLD, FRAMES), [false]);
    rx.take_decode_evidence();

    // The delayed worker's blocking read returns the first of two waiting
    // originals. The second is still immediately readable on the same socket.
    let resumed = start + Duration::from_millis(33);
    assert_eq!(
        receive(&mut rx, 1, resumed, false),
        Arrival::Accepted { signal: true }
    );
    let played = poll_with_ready_original(&mut rx, resumed, 2, 2 * FRAMES);
    assert_eq!(played, [false, false]);
    let evidence = rx.take_decode_evidence();
    assert_eq!(evidence.original_frames, (2 * FRAMES) as u64);
    assert_eq!(evidence.plc_frames, 0);
}

#[test]
fn capacity_returning_before_retry_decodes_the_ready_original() {
    let start = Instant::now();
    let mut rx = Playback::new(PrimaryDecoder::new().unwrap(), start);
    assert_eq!(
        receive(&mut rx, 0, start, false),
        Arrival::Accepted { signal: true }
    );
    assert_eq!(poll(&mut rx, start + JITTER_HOLD, FRAMES), [false]);
    rx.take_decode_evidence();
    let blocked = start + Duration::from_millis(31);
    assert!(poll(&mut rx, blocked, 0).is_empty());
    assert_eq!(rx.next_wake(), Some(blocked + crate::ACTIVE_RECEIVE_WAIT));

    // Socket wait follows the capacity retry even though the original source is overdue.
    let elapsed = Duration::from_millis(1);
    let resumed = blocked + elapsed;
    assert_eq!(
        crate::decode_read_wait(rx.next_wake(), blocked, resumed),
        crate::ReceiveWait::Until(blocked + crate::ACTIVE_RECEIVE_WAIT),
    );
    // A control datagram wakes the worker while there is now playback space.
    // The missing original is next in the socket, and its source is already due.
    let played = poll_with_ready_original(&mut rx, resumed, 1, FRAMES);
    assert_eq!(played, [false]);
    let evidence = rx.take_decode_evidence();
    assert_eq!(evidence.original_frames, FRAMES as u64);
    assert_eq!(evidence.plc_frames, 0);
}

#[test]
fn duplicate_preserves_exact_expiry_and_reset_retires_sources() {
    for (late, reset) in [(false, false), (true, false), (false, true)] {
        let start = Instant::now();
        let mut rx = Playback::new(PrimaryDecoder::new().unwrap(), start);
        receive(&mut rx, 0, start, false);
        let before = start + Duration::from_millis(120);
        assert!(poll(&mut rx, before, 0).is_empty());
        assert_eq!(receive(&mut rx, 0, before, false), Arrival::Ignored);
        if reset {
            rx.reset(before);
        }
        let at = start + Duration::from_millis(124) + Duration::from_nanos(u64::from(late));
        let outputs = poll(&mut rx, at, FRAMES);
        assert_eq!(outputs.len(), usize::from(!late && !reset));
        let evidence = rx.take_decode_evidence();
        assert_eq!(evidence.reorder_discarded_slots, u64::from(late));
        assert_eq!(evidence.direct_expiry_discarded_slots, u64::from(late));
    }
}

#[test]
fn verified_silence_retires_only_against_a_ready_surplus() {
    let at = Instant::now();
    let mut rx = Playback::new(PrimaryDecoder::new().unwrap(), at);
    let plan = PrimaryEncoding::new(START_RATE, 1);
    let mut encoder = PrimaryEncoder::new().unwrap();
    for id in 0..20 {
        let mut bytes = [0; MAX_PACKET];
        let n = encoder
            .encode(&[0; FRAME_SAMPLES], plan, &mut bytes)
            .unwrap();
        let packet = [
            typed_header(id, false, 1, plan.format, false).as_slice(),
            &bytes[..n],
        ]
        .concat();
        rx.ingest_record(&packet, at, None, false, Some(capacity(5 * FRAMES)));
    }
    let mut output = 0;
    for tick in 0..60 {
        rx.drain_to_output(
            at + Duration::from_millis(tick * 4),
            || {
                (
                    (),
                    OutputCapacity {
                        staging_advance: 0,
                        writable_frames: 5 * FRAMES,
                        route_frames: crate::PLAYOUT_TARGET_FRAMES,
                        playing_route: None,
                        callback_frames: 0,
                        stable_callback: None,
                    },
                )
            },
            |_, _, _| 0,
            |_, pcm, concealed, _, _, _| {
                if !concealed {
                    assert!(pcm.iter().all(|&v| v == 0));
                    output += pcm.len() / CHANNELS;
                }
            },
        );
    }
    let evidence = rx.take_decode_evidence();
    assert!(evidence.retired_silent_frames >= FRAMES as u64);
    assert_eq!(
        evidence.original_frames,
        output as u64 + evidence.retired_silent_frames
    );
    assert_eq!(evidence.reorder_discarded_slots, 0);
}

#[test]
fn source_restarts_preserve_silence_cut_cooldown_until_route_reset() {
    let at = Instant::now();
    let mut rx = Playback::new(PrimaryDecoder::new().unwrap(), at);
    rx.schedule.last_silence_cut = Some(at);
    rx.schedule.prior_silent = true;
    rx.restart_decode(9, at + FRAME_TIME);
    assert_eq!(rx.schedule.last_silence_cut, Some(at));
    assert!(!rx.schedule.prior_silent);
    rx.expire_source(9, None, 1, at + FRAME_TIME);
    assert_eq!(rx.schedule.last_silence_cut, Some(at));
    rx.reset(at + FRAME_TIME);
    assert_eq!(rx.schedule.last_silence_cut, None);
}

#[test]
fn ready_mixed_lc3_keeps_complete_aggregates_at_the_slot_limit() {
    let now = Instant::now();
    let mut rx = Playback::new(PrimaryDecoder::new().unwrap(), now);
    let mut encoder = PrimaryEncoder::new().unwrap();
    // 29 slots start with a two-slot carrier. A 28-slot bound must retire
    // both slots of that carrier, keeping the following 27 complete slots.
    let widths = [2u8, 1, 2, 1, 2, 1, 2, 1, 2, 1, 2, 1, 2, 1, 2, 1, 2, 1, 2];
    let mut seq = 0u64;
    for (index, &width) in widths.iter().enumerate() {
        let next = widths.get(index + 1).copied().unwrap_or(1);
        let plan = PrimaryEncoding::new(START_RATE, width);
        let mut data = [0; MAX_PACKET];
        let samples = vec![1300; FRAME_SAMPLES * usize::from(width)];
        let n = encoder.encode(&samples, plan, &mut data).unwrap();
        let packet = [
            typed_header(seq, true, next, plan.format, false).as_slice(),
            &data[..n],
        ]
        .concat();
        rx.ingest_record(&packet, now, None, false, Some(capacity(4096)));
        seq += u64::from(width);
    }
    assert_eq!(seq, 29);
    assert_eq!(rx.next, Some(2));
    assert_eq!(rx.ready_span(2), Some((27, 1)));
    assert_eq!(rx.take_decode_evidence().reorder_discarded_slots, 2);
    assert!(rx
        .blocks
        .iter()
        .all(|b| b.expires <= b.first_received + MAX_READY_SLOTS as u32 * FRAME_TIME));
    let i = rx.blocks.iter().position(|b| b.sequence == 3).unwrap();
    rx.blocks[i].sequence = 2;
    assert_eq!(rx.ready_span(2), None);
    rx.blocks[i].sequence = 3;
    rx.blocks[i].next_slots = 2;
    assert_eq!(rx.ready_span(2), None);
    rx.blocks[i].next_slots = 1;
    rx.blocks[i].delivery = Delivery::Repeat;
    assert_eq!(rx.ready_span(2), None);
}

fn paid_sparse_head(start: Instant, repeat: bool) -> Playback {
    let mut rx = Playback::new(PrimaryDecoder::new().unwrap(), start);
    // The native integration witness earns this reserve with delayed originals.
    rx.target_extra = 16 * FRAMES_PER_MS;
    rx.applied_extra = rx.target_extra;
    fill_sparse_head(rx, start, 0, repeat)
}

fn fill_sparse_head(mut rx: Playback, start: Instant, base: u64, repeat: bool) -> Playback {
    for (n, id) in [0, 1, 2, 3, 4, 5, 7, 8, 9, 10, 11, 13]
        .into_iter()
        .enumerate()
    {
        let at = start + Duration::from_micros(n as u64 * 250);
        receive(&mut rx, base + id, at, repeat && id == 11);
        poll(&mut rx, at, FRAMES);
    }
    for _ in 0..20 {
        if rx.next == Some(base + 11) {
            break;
        }
        let at = rx.next_wake().unwrap();
        poll(&mut rx, at, FRAMES);
    }
    assert_eq!(rx.next, Some(base + 11));
    assert_eq!(rx.deadline, Some(start + Duration::from_micros(131_300)));
    let block = rx.blocks.iter().find(|b| b.sequence == base + 11).unwrap();
    assert_eq!(block.expires, start + Duration::from_micros(126_500));
    rx.take_decode_evidence();
    rx
}

fn poll_fifo(rx: &mut Playback, at: Instant, writable: usize, routed: usize) -> usize {
    let emitted = Cell::new(0);
    rx.drain_to_output(
        at,
        || {
            (
                (),
                OutputCapacity {
                    route_frames: routed + emitted.get(),
                    playing_route: Some(0),
                    callback_frames: 0,
                    stable_callback: None,
                    ..capacity(writable - emitted.get())
                },
            )
        },
        |_, _, _| 0,
        |_, pcm, _, _, _, _| emitted.set(emitted.get() + pcm.len() / CHANNELS),
    );
    emitted.get()
}

#[test]
fn paid_hold_stages_a_live_primary_without_advancing_the_next_missing_source() {
    let start = Instant::now();
    let head_at = start + Duration::from_micros(121_600);
    let expires = start + Duration::from_micros(126_500);
    for delay in [0, 1_000, 2_000, 3_000, 4_000, 4_900] {
        let mut rx = paid_sparse_head(start, false);
        assert_eq!(poll_fifo(&mut rx, head_at, FRAMES, 0), 0, "uncovered lead");
        assert_eq!(
            poll_fifo(&mut rx, head_at, FRAMES - 1, 864),
            0,
            "physical limit"
        );
        assert_eq!(
            poll_fifo(&mut rx, head_at, FRAMES, OUTPUT_CEILING),
            0,
            "route limit"
        );
        let at = head_at + Duration::from_micros(delay);
        assert_eq!(poll_fifo(&mut rx, at, FRAMES, 864), FRAMES);
        assert_eq!(poll_fifo(&mut rx, at, FRAMES, 864), 0);
        let next_due = start + Duration::from_millis(141);
        assert_eq!(rx.next, Some(12));
        assert_eq!(rx.deadline, Some(next_due));
        // The worker can miss the entire final 4ms before expiry after it has
        // staged the original. The next missing source still owns its deadline.
        assert!(poll(&mut rx, next_due - Duration::from_millis(2), FRAMES).is_empty());
        assert_eq!(
            receive(&mut rx, 12, next_due - Duration::from_millis(2), false),
            Arrival::Accepted { signal: true }
        );
        assert_eq!(poll(&mut rx, next_due, FRAMES), [false]);
        let counts = rx.take_decode_evidence();
        assert_eq!(
            (
                counts.original_frames,
                counts.direct_expiry_discarded_slots,
                counts.plc_frames
            ),
            (2 * FRAMES as u64, 0, 0)
        );
    }
    let mut paused = paid_sparse_head(start, false);
    paused.drain_to_output(
        head_at,
        || {
            (
                (),
                OutputCapacity {
                    route_frames: 864,
                    ..capacity(FRAMES)
                },
            )
        },
        |_, _, _| 0,
        |_, _, _, _, _, _| panic!("inactive route cannot pay early admission"),
    );
    assert_eq!(paused.next, Some(11));
    let mut rx = paid_sparse_head(start, false);
    assert_eq!(poll_fifo(&mut rx, head_at, 0, 864), 0);
    poll_fifo(&mut rx, expires + Duration::from_nanos(1), FRAMES, 864);
    let counts = rx.take_decode_evidence();
    assert_eq!(
        (counts.original_frames, counts.direct_expiry_discarded_slots),
        (0, 1)
    );
}

#[test]
fn paid_repeat_preserves_the_native_decision_and_its_first_receipt_limit() {
    let start = Instant::now();
    let base_expiry = start + Duration::from_micros(126_500);
    let due = start + Duration::from_micros(131_300);
    let hard = base_expiry + Duration::from_millis(16);
    for original_at in [
        None,
        Some(due - Duration::from_millis(2)),
        Some(due),
        Some(due + Duration::from_millis(1)),
    ] {
        let mut rx = paid_sparse_head(start, true);
        let early = base_expiry - Duration::from_millis(1);
        assert_eq!(receive(&mut rx, 11, early, true), Arrival::Ignored);
        assert_eq!(poll_fifo(&mut rx, early, FRAMES, 864), 0);
        // Two missed worker polls do not move the nominal provenance cutoff.
        let service = due + 2 * crate::ACTIVE_RECEIVE_WAIT;
        if let Some(at) = original_at {
            receive(&mut rx, 11, at, false);
        }
        let b = rx.blocks.iter().find(|b| b.sequence == 11).unwrap();
        assert_eq!(b.first_received, start + Duration::from_micros(2500));
        assert_eq!(b.expires, base_expiry);
        assert_eq!(b.decision_expiry(due), hard);
        assert_eq!(poll_fifo(&mut rx, service, FRAMES, 864), FRAMES);
        assert_eq!(poll_fifo(&mut rx, service, FRAMES, 864), 0);
        let direct = original_at.is_some_and(|at| at <= due);
        let counts = rx.take_decode_evidence();
        let originals = if direct { FRAMES as u64 } else { 0 };
        assert_eq!(
            (
                counts.original_frames,
                counts.repeat_frames,
                counts.fec_frames,
                counts.plc_frames,
                counts.direct_expiry_discarded_slots
            ),
            (
                originals,
                FRAMES as u64 - originals,
                FRAMES as u64 - originals,
                0,
                0
            )
        );
        assert!(rx.deadline.unwrap() >= start + Duration::from_millis(141));
    }
    let mut rx = paid_sparse_head(start, true);
    assert_eq!(poll_fifo(&mut rx, due, FRAMES, OUTPUT_CEILING), 0);
    assert_eq!(receive(&mut rx, 11, hard, true), Arrival::Ignored);
    poll_fifo(&mut rx, hard + Duration::from_nanos(1), FRAMES, 864);
    let counts = rx.take_decode_evidence();
    assert_eq!(
        (
            counts.original_frames,
            counts.repeat_frames,
            counts.direct_expiry_discarded_slots
        ),
        (0, 0, 1)
    );
}

#[test]
fn an_earned_adaptive_hold_preserves_a_sparse_original_on_idle_resume() {
    let start = Instant::now();
    let mut rx = Playback::new(PrimaryDecoder::new().unwrap(), start);
    let mut events: Vec<_> = (0..600u64)
        .map(|id| {
            let delay = if id >= 200 && id % 20 < 2 { 24 } else { 0 };
            (id * 10 + delay, record(id))
        })
        .collect();
    events.sort_by_key(|event| event.0);
    let mut events = events.into_iter().peekable();
    for ms in 0..6400 {
        let now = start + Duration::from_millis(ms);
        while events.peek().is_some_and(|e| e.0 == ms) {
            let (_, record) = events.next().unwrap();
            rx.ingest_record(&record, now, None, false, Some(capacity(2 * FRAMES)));
        }
        poll(&mut rx, now, 2 * FRAMES);
        if rx.feedback_due(now) {
            rx.feedback(now);
        }
    }
    assert!(!rx.active());
    assert_eq!(rx.hold(), Duration::from_millis(24));
    let restart = start + Duration::from_millis(6400);
    let mut rx = fill_sparse_head(rx, restart, 600, false);
    let at = restart + Duration::from_micros(121_600);
    assert_eq!(poll_fifo(&mut rx, at, FRAMES, 864), FRAMES);
    assert_eq!(rx.next, Some(612));
    assert_eq!(rx.deadline, Some(restart + Duration::from_millis(141)));
    assert_eq!(rx.take_decode_evidence().original_frames, FRAMES as u64);
}

// Appended to codec/scheduling_tests.rs for the measured-hold experiment.
#[test]
fn measured_miss_keeps_nominal_due_across_capacity_retry() {
    let start = Instant::now();
    let mut rx = Playback::new(PrimaryDecoder::new().unwrap(), start);
    let route = 7;
    let room = |writable_frames| OutputCapacity {
        playing_route: Some(route),
        ..capacity(writable_frames)
    };
    rx.ingest_record(&record(0), start, None, false, Some(room(FRAMES)));
    rx.drain_to_route_budget(start + JITTER_HOLD, None, 1, || (route, room(FRAMES)),
        |_, _, _| 0, |epoch, _, _, _, _, _| Some(epoch));
    let due = rx.deadline.unwrap();
    let applied = rx.applied_extra;
    rx.drain_to_route_budget(due, None, 1, || (route, room(FRAMES - 1)), |_, _, _| 0,
        |_, _, _, _, _, _| unreachable!());
    assert_eq!(rx.deadline, Some(due));
    let retry = due + Duration::from_millis(4);
    rx.drain_to_route_budget(retry, None, 1, || (route, room(FRAMES)), |_, _, _| 0,
        |epoch, _, concealed, _, _, _| {
            assert!(concealed);
            Some(epoch)
        });
    let miss = rx.provisional.iter().find(|slot| slot.packet == 1).unwrap().missed_original.unwrap();
    assert_eq!((miss.route, miss.deadline, miss.applied), (route, due, applied));
}

#[test]
fn measured_preference_blend_preserves_zero_and_full_strength() {
    let mut rx = Playback::new(PrimaryDecoder::new().unwrap(), Instant::now());
    rx.measured_hold.target = 27 * FRAMES_PER_MS;
    for ordinary in [0, LATE_HOLD_STEP, LATE_HOLD_STEP + 1, MAX_EXTRA_FRAMES] {
        rx.target_extra = ordinary;
        let mut previous = 0;
        for preference in 0..=100 {
            rx.set_protection_preference(preference);
            let target = rx.effective_target_extra();
            assert!(target >= previous);
            if preference == 0 {
                assert_eq!(target, ordinary.div_ceil(2).max(ordinary.min(LATE_HOLD_STEP)));
            }
            if preference == 100 {
                assert_eq!(target, rx.measured_hold.target);
            }
            previous = target;
        }
    }
}

#[test]
fn measured_growth_requires_a_complete_publication() {
    let route = 7;
    let room = OutputCapacity {
        playing_route: Some(route),
        ..capacity(FRAMES + SLEW_FRAMES)
    };
    for committed in [false, true] {
        let start = Instant::now();
        let mut rx = Playback::new(PrimaryDecoder::new().unwrap(), start);
        rx.ingest_record(&record(0), start, None, false, Some(room));
        rx.set_measured_hold_route(route);
        rx.measured_hold.target = 27 * FRAMES_PER_MS;
        let due = rx.deadline.unwrap();
        let mut writes = 0;
        rx.drain_to_route_budget(due, None, 1, || (route, room), |_, _, frames| {
            assert_eq!(frames, 0, "learned expansion must write its own added time");
            0
        }, |epoch, pcm, concealed, recovery, _, _| {
            writes += 1;
            assert_eq!(pcm.len() / CHANNELS, FRAMES + SLEW_FRAMES);
            assert!(!concealed);
            assert_eq!(recovery, 0);
            committed.then_some(epoch)
        });
        assert_eq!(writes, 1);
        let applied = usize::from(committed) * SLEW_FRAMES;
        assert_eq!(rx.applied_extra, applied);
        assert_eq!(rx.deadline, Some(due + FRAME_TIME + frame_duration(applied)));
    }
}

#[test]
fn learned_release_requires_same_route_complete_publication() {
    let route = 7;
    let room = OutputCapacity {
        playing_route: Some(route),
        ..capacity(FRAMES + SLEW_FRAMES)
    };
    for committed in [false, true] {
        let start = Instant::now();
        let mut rx = Playback::new(PrimaryDecoder::new().unwrap(), start);
        rx.ingest_record(&record(0), start, None, false, Some(room));
        rx.set_measured_hold_route(route);
        rx.measured_pcm.grow(SLEW_FRAMES);
        rx.applied_extra = SLEW_FRAMES;
        let due = rx.deadline.unwrap();
        rx.drain_to_route_budget(
            due, None, 1, || (route, room), |_, _, _| 0,
            |epoch, _, concealed, recovery, _, state| {
                assert!(!concealed);
                assert_eq!(state.recovery_for_route(epoch, recovery), (SLEW_FRAMES, SLEW_FRAMES));
                assert_eq!(state.recovery_for_route(epoch + 1, recovery), (0, 0));
                committed.then_some(epoch)
            },
        );
        let expected = if committed { 0 } else { SLEW_FRAMES };
        assert_eq!(rx.applied_extra, expected);
        assert_eq!(rx.measured_pcm.release(SLEW_FRAMES).measured(), expected);
    }
}

#[test]
fn combined_floor_keeps_earned_receipt_lifetime_when_holds_cross() {
    let start = Instant::now();
    let mut rx = Playback::new(PrimaryDecoder::new().unwrap(), start).with_protection_floor(0);
    receive(&mut rx, 0, start, false);
    rx.measured_hold.target = 30 * FRAMES_PER_MS;
    rx.set_protection_preference(100);
    assert_eq!(rx.effective_target_extra(), 30 * FRAMES_PER_MS);
    rx.applied_extra = 28 * FRAMES_PER_MS;
    rx.measured_hold.target = 27 * FRAMES_PER_MS;
    assert_eq!(rx.effective_target_extra(), 28 * FRAMES_PER_MS);
    assert_eq!(rx.receipt_hold_frames(), 27 * FRAMES_PER_MS);
}

#[test]
fn combined_floor_dates_repayment_to_actual_cadence_publication_route() {
    let mut pcm = MeasuredPcm::default();
    pcm.set_route(7);
    pcm.grow(2);
    pcm.seed_timing(4);
    let release = pcm.release(SLEW_FRAMES);
    let state = OutputState {
        buffered: false,
        interrupts_clean_playback: false,
        measured_recovery: release.tagged,
        timing_recovery: release.timing,
    };
    assert_eq!(state.recovery_for_route(7, release.physical(SLEW_FRAMES)), (6, 6));
    assert_eq!(state.recovery_for_route(8, release.physical(SLEW_FRAMES)), (4, 4));
    pcm.settle(release);
    assert_eq!(pcm.release(SLEW_FRAMES).measured(), 0);
}
