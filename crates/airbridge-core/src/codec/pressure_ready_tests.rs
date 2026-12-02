use super::*;

fn full_pressure_margin(rescued: bool, reuse: bool) -> (Playback, Race) {
    let (mut rx, speaker, due) = running(rescued);
    if rescued {
        deliver_late_original(&mut rx, &speaker, 1);
    } else {
        // The exact same numeric hold can instead come from a missed original.
        let late = due + Duration::from_millis(1);
        speaker.claimed.set(true);
        assert_eq!(
            rx.ingest_record(&record(1), late, None, false, Some(room())),
            Arrival::Standby
        );
        poll(&mut rx, &speaker, late);
        assert_eq!(rx.take_decode_evidence().plc_frames, FRAMES as u64);
    }
    for step in 0..LATE_HOLD_STEP.div_ceil(SLEW_FRAMES) {
        offer_regular(&mut rx, ROUTE);
        if reuse {
            let due = rx.deadline.unwrap();
            let mut width = None;
            rx.drain_to_route_budget(
                due,
                Some(&speaker),
                1,
                || (ROUTE, room()),
                |_, _, available| available,
                |route, pcm, concealed, _, _, _| {
                    assert!(!concealed);
                    assert!(width.replace(pcm.len() / CHANNELS).is_none());
                    Some(route)
                },
            );
            assert_eq!(width, Some(FRAMES + if step == 0 { SLEW_FRAMES } else { 0 }));
        } else {
            publish_regular(&mut rx, &speaker, ROUTE, true);
        }
    }
    assert_eq!(
        (rx.target_extra, rx.applied_extra),
        (LATE_HOLD_STEP, LATE_HOLD_STEP)
    );
    assert!(rx.schedule.deferred_pressure.is_none());
    // The captured starvation occurred well after the final growth step.
    for _ in 0..3 {
        offer_regular(&mut rx, ROUTE);
        let settled_due = rx.deadline.unwrap();
        let settled = native_before_deadline(&mut rx, &speaker, settled_due, FRAMES);
        assert_eq!(settled.len(), 1);
        assert_eq!(settled[0].0.len(), FRAME_SAMPLES);
        assert!(!settled[0].1);
    }
    let expected_paid = match (rescued, reuse) {
        (true, false) => LATE_HOLD_STEP,
        (true, true) => SLEW_FRAMES,
        (false, _) => 0,
    };
    assert_eq!(
        rx.paid_pressure_frames(Some(&speaker), room(), rx.deadline.unwrap()),
        expected_paid
    );
    rx.take_decode_evidence();
    (rx, speaker)
}

fn native_before_deadline(
    rx: &mut Playback,
    speaker: &Race,
    at: Instant,
    queued: usize,
) -> Vec<(Vec<i16>, bool, Option<AudioTag>)> {
    native_with_callback_observation(rx, speaker, at, queued, Some((0, FRAMES)))
}

fn native_with_callback_observation(
    rx: &mut Playback,
    speaker: &Race,
    at: Instant,
    queued: usize,
    stable_callback: Option<(u64, usize)>,
) -> Vec<(Vec<i16>, bool, Option<AudioTag>)> {
    let mut publications = Vec::new();
    rx.drain_to_route_budget(
        at,
        Some(speaker),
        1,
        || {
            (
                ROUTE,
                OutputCapacity {
                    route_frames: queued,
                    stable_callback,
                    ..room()
                },
            )
        },
        |_, _, _| 0,
        |route, pcm, concealed, _, tag, _| {
            publications.push((pcm.to_vec(), concealed, tag));
            Some(route)
        },
    );
    publications
}

#[cfg(feature = "audio-latency")]
fn early_source_tag() -> Option<AudioTag> {
    Some(AudioTag {
        commitment: Some(crate::latency::PresentationCommitment::for_test()),
        frame: 260,
        timing: crate::latency::CaptureTiming {
            time_ns: 15_000_000,
            uncertainty_ns: 3,
        },
    })
}
#[cfg(not(feature = "audio-latency"))]
fn early_source_tag() -> Option<AudioTag> {
    None
}

#[test]
fn pressure_ready_low_queue_meets_observed_dispatch_without_advancing_next_deadline() {
    // Both receivers have the same input bytes, active route, paid margin and receipt clock.
    // Only the worker dispatch time differs for the first protected source.
    let run = |before: bool, lead_us: u64, queued: usize| {
        let (mut rx, speaker) = full_pressure_margin(true, false);
        let sequence = rx.next.unwrap();
        let due = rx.deadline.unwrap();
        let at = due - Duration::from_micros(lead_us);
        let tag = early_source_tag();
        assert_eq!(
            rx.ingest_record(&record(sequence), at, tag, false, Some(room())),
            Arrival::Accepted { signal: true }
        );
        let ring = crate::ring::SampleRing::playback((8 * FRAME_SAMPLES).next_power_of_two());
        let prefix = vec![913; queued * CHANNELS];
        assert_eq!(ring.push(&prefix), prefix.len());
        let mut published = native_before_deadline(
            &mut rx,
            &speaker,
            if before { at } else { due },
            ring.len() / CHANNELS,
        );
        assert_eq!(
            published.len(),
            1,
            "the original must be available on this dispatch"
        );
        let (pcm, missing, reported_tag) = published.pop().unwrap();
        assert!(!missing);
        assert_eq!(reported_tag, tag);
        assert_eq!(pcm.len(), FRAME_SAMPLES);
        assert!(pcm.iter().any(|&sample| sample != 0));
        assert_eq!(ring.push(&pcm), pcm.len());
        let next = rx.deadline.unwrap() - due;

        // Paired device pulls must deliver exactly the initial prefix and this source.
        // A poll on the far side of D must not republish the already rendered native block.
        let mut pulled = [0; FRAME_SAMPLES];
        assert_eq!(ring.pop(&mut pulled), FRAME_SAMPLES);
        assert_eq!(&pulled[..prefix.len()], prefix.as_slice());
        assert_eq!(
            &pulled[prefix.len()..],
            &pcm[..FRAME_SAMPLES - prefix.len()]
        );
        assert!(
            native_before_deadline(
                &mut rx,
                &speaker,
                due + Duration::from_micros(200),
                ring.len() / CHANNELS
            )
            .is_empty()
        );
        let supported = ring.pop(&mut pulled);
        assert_eq!(supported, prefix.len());
        assert_eq!(&pulled[..supported], &pcm[FRAME_SAMPLES - supported..]);
        assert_eq!(ring.len(), 0);
        assert_eq!(rx.next, Some(sequence + 1));

        let mut following_pcm = vec![pcm];
        for expected in sequence + 1..=sequence + 2 {
            assert_eq!(rx.next, Some(expected));
            offer_regular(&mut rx, ROUTE);
            let next_due = rx.deadline.unwrap();
            let mut whole = native_before_deadline(&mut rx, &speaker, next_due, 131);
            assert_eq!(whole.len(), 1);
            let (samples, concealed, mark) = whole.pop().unwrap();
            assert!(!concealed);
            assert_eq!(mark, None);
            following_pcm.push(samples);
        }
        let e = rx.take_decode_evidence();
        assert_eq!(
            (e.original_frames, e.plc_frames, e.fec_frames),
            (3 * FRAMES as u64, 0, 0)
        );
        assert_eq!(rx.take_lost_packets(), 0);
        (next, following_pcm)
    };
    // #513 and #516 had 131 and 136 frames left on separate worker dispatches.
    for (lead_us, queued) in [(27, 131), (200, 131), (305, 136)] {
        assert_eq!(run(true, lead_us, queued), run(false, lead_us, queued));
    }
}

#[test]
fn pressure_ready_requires_actual_paid_time_low_occupancy_live_route_and_protection() {
    for blocked in [
        "full callback",
        "past paid margin",
        "small callback deficit",
        "reused margin",
        "preference zero",
        "retired device",
        "new device generation",
        "new callback width",
        "unconfirmed callback size",
        "unconfirmed prior callback",
        "ordinary late hold",
    ] {
        let (mut rx, speaker) = full_pressure_margin(blocked != "ordinary late hold", blocked == "reused margin");
        if blocked == "preference zero" {
            rx.set_protection_preference(0);
        }
        if blocked == "retired device" {
            speaker.retired.set(true);
        }
        if blocked == "unconfirmed prior callback" {
            offer_regular(&mut rx, ROUTE);
            let previous_due = rx.deadline.unwrap();
            let ordinary =
                native_with_callback_observation(&mut rx, &speaker, previous_due, FRAMES, None);
            assert_eq!(ordinary.len(), 1);
            assert!(!ordinary[0].1);
            // Account for the deliberately published predecessor before measuring
            // the candidate's early dispatch in isolation.
            let prior = rx.take_decode_evidence();
            assert_eq!((prior.original_frames, prior.plc_frames, prior.fec_frames),
                (FRAMES as u64, 0, 0));
        }
        let observation = match blocked {
            "new device generation" => Some((1, FRAMES)),
            "new callback width" => Some((0, FRAMES / 2)),
            "unconfirmed callback size" => None,
            _ => Some((0, FRAMES)),
        };
        let sequence = rx.next.unwrap();
        let due = rx.deadline.unwrap();
        let lead = Duration::from_micros(match blocked {
            "past paid margin" => 2_001,
            "small callback deficit" => 1_000,
            "reused margin" => 305,
            _ => 27,
        });
        let queued = match blocked {
            "full callback" => FRAMES,
            "small callback deficit" => 455,
            "reused margin" => 136,
            _ => 131,
        };
        let at = due - lead;
        assert_eq!(
            rx.ingest_record(&record(sequence), at, None, false, Some(room())),
            Arrival::Accepted { signal: true }
        );
        assert!(
            native_with_callback_observation(&mut rx, &speaker, at, queued, observation).is_empty(),
            "{blocked}"
        );
        assert_eq!(rx.next, Some(sequence), "{blocked}");
        assert_eq!(rx.deadline, Some(due), "{blocked}");
        let e = rx.take_decode_evidence();
        assert_eq!(
            (e.original_frames, e.plc_frames, e.fec_frames),
            (0, 0, 0),
            "{blocked}"
        );
        let mut at_deadline =
            native_with_callback_observation(&mut rx, &speaker, due, queued, observation);
        assert_eq!(
            at_deadline.len(),
            1,
            "regular output was blocked: {blocked}"
        );
        assert!(!at_deadline.pop().unwrap().1);
    }
}

#[test]
fn pressure_ready_never_turns_absence_or_a_damaged_stereo_lane_into_early_plc() {
    for missing in [false, true] {
        let (mut rx, speaker) = full_pressure_margin(true, false);
        let seq = rx.next.unwrap();
        let due = rx.deadline.unwrap();
        let at = due - Duration::from_micros(27);
        if !missing {
            let mut broken = record(seq);
            let second_lane = HEADER + (broken.len() - HEADER) / 2;
            broken[second_lane..].fill(0xff);
            assert_eq!(
                rx.ingest_record(&broken, at, None, false, Some(room())),
                Arrival::Accepted { signal: true }
            );
        }
        for early in [at, due - Duration::from_micros(1)] {
            assert!(native_before_deadline(&mut rx, &speaker, early, 131).is_empty());
            assert_eq!(rx.next, Some(seq));
            assert_eq!(rx.deadline, Some(due));
            assert!(
                rx.open_source.is_none(),
                "an absent or damaged original must not arm physical PLC early"
            );
            let e = rx.take_decode_evidence();
            assert_eq!((e.original_frames, e.plc_frames, e.fec_frames), (0, 0, 0));
        }
        if !missing {
            let at_deadline = native_before_deadline(&mut rx, &speaker, due, 131);
            assert_eq!(at_deadline.len(), 1);
            let e = rx.take_decode_evidence();
            assert_eq!((e.original_frames, e.plc_frames), (0, FRAMES as u64));
            assert_eq!(rx.next, Some(seq + 1));
        }
    }
}

// This fixture retains real native winners until its physical reader consumes them.
struct PaidSpeaker {
    queue: crate::ring::SampleRing,
    ticket: Cell<Option<Ticket>>,
}

impl PaidSpeaker {
    fn poll(&self, rx: &mut Playback, at: Instant, reuse: bool) {
        rx.drain_to_route_budget(
            at,
            Some(self),
            1,
            || (ROUTE, room()),
            |_, _, requested| if reuse { requested } else { 0 },
            |epoch, pcm, _, _, _, _| {
                assert_eq!(self.queue.push(pcm), pcm.len());
                Some(epoch)
            },
        );
    }
    fn consume(&self, expected_frames: usize) {
        let mut samples = [0i16; 2 * FRAME_SAMPLES];
        assert_eq!(self.queue.pop(&mut samples), expected_frames * CHANNELS);
        assert_eq!(self.queue.len(), 0);
    }
}

impl StandbyOutput for PaidSpeaker {
    fn standby_route_replaced(&self, slot: StagedSlot) -> bool {
        slot.route != ROUTE
    }

    fn standby_route_current(&self, slot: StagedSlot) -> bool {
        slot.route == ROUTE
    }
    fn standby_arm(&self, route: u64, fallback: &[i16]) -> Option<StagedSlot> {
        let cursor = self.queue.write_cursor();
        let bank = self.queue.prepare_standby()?;
        let ticket = bank.arm(cursor, self.queue.read_cursor())?;
        assert_eq!(self.queue.push(fallback), fallback.len());
        self.ticket.set(Some(ticket));
        Some(StagedSlot::for_test(ticket, route, cursor))
    }
    fn standby_fallback(&self, slot: StagedSlot) -> bool {
        self.queue.standby().unwrap().winner(slot.ticket) == Some(crate::standby::Winner::Fallback)
    }
    fn standby_offer(&self, slot: StagedSlot, pcm: &[i16], _: Option<AudioTag>) -> bool {
        self.queue
            .standby()
            .unwrap()
            .offer_original(slot.ticket, pcm)
    }
    fn standby_seal(&self, slot: StagedSlot) {
        self.queue.standby().unwrap().seal_fallback(slot.ticket);
    }
    fn standby_finish(&self, slot: StagedSlot, _: Option<AudioTag>, _: OutputState) -> Option<u64> {
        assert!(self.queue.standby().unwrap().winner(slot.ticket).is_some());
        Some(slot.route)
    }
}

#[test]
fn paid_pressure_frames_counts_only_physical_growth_and_survives_bank_reclamation() {
    for reuse in [false, true] {
        let start = Instant::now();
        let mut rx = Playback::new(PrimaryDecoder::new().unwrap(), start);
        rx.set_protection_preference(100);
        let speaker = PaidSpeaker {
            queue: crate::ring::SampleRing::playback((8 * FRAME_SAMPLES).next_power_of_two()),
            ticket: Cell::new(None),
        };
        assert_eq!(
            rx.ingest_record(&record(0), start, None, false, Some(room())),
            Arrival::Accepted { signal: true }
        );
        let first = rx.deadline.unwrap();
        speaker.poll(&mut rx, first, false);
        speaker.consume(FRAMES);
        let due = rx.deadline.unwrap();
        speaker.poll(&mut rx, due, false);
        let original_ticket = speaker.ticket.get().unwrap();
        let rescued_at = due + Duration::from_millis(1);
        assert_eq!(
            rx.ingest_record(&record(1), rescued_at, None, false, Some(room())),
            Arrival::Standby
        );
        speaker.poll(&mut rx, rescued_at, false);
        assert_eq!(
            speaker.queue.standby().unwrap().winner(original_ticket),
            Some(crate::standby::Winner::Original)
        );
        speaker.consume(FRAMES);
        assert_eq!(
            rx.paid_pressure_frames(Some(&speaker), room(), rescued_at),
            0
        );
        let mut physical = 0;
        for i in 0..LATE_HOLD_STEP.div_ceil(SLEW_FRAMES) {
            offer_regular(&mut rx, ROUTE);
            let next = rx.deadline.unwrap();
            speaker.poll(&mut rx, next, reuse);
            // Pressure's first ordinary output physically pays its step. Existing
            // route reserve can cover subsequent slew without adding PCM.
            let added = if i == 0 || !reuse { SLEW_FRAMES } else { 0 };
            speaker.consume(FRAMES + added);
            physical += added;
            assert_eq!(
                rx.paid_pressure_frames(Some(&speaker), room(), next),
                physical
            );
        }
        assert_eq!(rx.applied_extra, LATE_HOLD_STEP);
        assert_eq!(physical, if reuse { SLEW_FRAMES } else { LATE_HOLD_STEP });
        let next = rx.deadline.unwrap();
        speaker.poll(&mut rx, next, false);
        let newer = speaker.ticket.get().unwrap();
        assert_eq!(newer.bank, original_ticket.bank);
        assert_ne!(newer.generation, original_ticket.generation);
        assert!(
            speaker
                .queue
                .standby()
                .unwrap()
                .winner(original_ticket)
                .is_none()
        );
        assert_eq!(
            rx.paid_pressure_frames(Some(&speaker), room(), next),
            physical
        );
        assert_eq!(
            rx.paid_pressure_frames(
                Some(&speaker),
                OutputCapacity {
                    playing_route: Some(ROUTE + 1),
                    ..room()
                },
                next
            ),
            0
        );
        assert_eq!(
            rx.paid_pressure_frames(
                Some(&speaker),
                room(),
                rescued_at + LATE_HOLD_WINDOW + Duration::from_nanos(1)
            ),
            0
        );
        rx.reset(next);
        assert_eq!(rx.paid_pressure_frames(Some(&speaker), room(), next), 0);
    }
}

#[test]
fn learned_measurement_at_zero_preference_leaves_ordinary_pressure_receipts() {
    let start = Instant::now();
    let mut rx = Playback::new(PrimaryDecoder::new().unwrap(), start);
    rx.set_protection_preference(0);
    rx.set_measured_hold_route(ROUTE);
    let speaker = PaidSpeaker {
        queue: crate::ring::SampleRing::playback((8 * FRAME_SAMPLES).next_power_of_two()),
        ticket: Cell::new(None),
    };
    let held = DeferredPressure {
        sequence: 1,
        received: start,
        slot: speaker.standby_arm(ROUTE, &[0; FRAME_SAMPLES]).unwrap(),
    };
    rx.schedule.deferred_pressure = Some(held);
    rx.schedule.paid_pressure = Some(PaidPressure {
        origin: held, prior_target: 0, raw_target: 0, frames: 3,
    });
    let second = start + FEEDBACK_INTERVAL;
    let expiry = second + LATE_GRACE;
    rx.highest_received = Some(4);
    for (sequence, received) in [(1, start), (3, second)] {
        rx.provisional.push_back(MissingSlot {
            repeat_rate: None,
            sequence, packet: sequence, expires: expiry,
            confirmed_by_repeat: false, near_deadline_repair: None,
            missed_original: Some(MissedOriginal {
                route: ROUTE, deadline: received - Duration::from_millis(27), applied: 0,
            }),
        });
        let packet = record(sequence);
        let format = PrimaryFormat::from_header(u32::from_le_bytes(packet[..HEADER].try_into().unwrap())).unwrap();
        rx.observe_missed_original(sequence, 1, format, &packet[HEADER..], received, ROUTE);
        rx.measured_hold.timely(2, start + Duration::from_millis(10));
    }
    assert_eq!(rx.measured_hold.target, 27 * FRAMES_PER_MS);
    assert_eq!(rx.effective_target_extra(), 0);
    assert_eq!(rx.schedule.paid_pressure.unwrap().frames, 3);
    let learned = rx.payable_pressure(Some(&speaker), Some(room()), 4, second, FRAMES).unwrap().1;
    rx.measured_hold.target = 0;
    let ordinary = rx.payable_pressure(Some(&speaker), Some(room()), 4, second, FRAMES).unwrap().1;
    assert_eq!(learned, ordinary);
}
