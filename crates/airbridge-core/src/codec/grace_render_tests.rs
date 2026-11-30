use super::*;
use crate::playout::{Playout, BUFFER_SAMPLES};
use crate::ring::SampleRing;
use crate::PLAYOUT_TARGET_FRAMES;

fn startup_units(count: usize) -> Vec<Vec<u8>> {
    let plan =
        PrimaryEncoding::with_budget(START_RATE, repair::primary_bitrate(START_RATE, 100), 1);
    assert_eq!(plan.format, FORMAT);
    let mut encoder = PrimaryEncoder::new().unwrap();
    (0..count)
        .map(|slot| {
            let pcm: [i16; FRAME_SAMPLES] = std::array::from_fn(|sample| {
                let frame = slot * FRAME_SAMPLES / CHANNELS + sample / CHANNELS;
                let hz = if sample % CHANNELS == 0 { 379.0 } else { 941.0 };
                let phase = std::f32::consts::TAU * hz * frame as f32 / SAMPLE_RATE as f32;
                (phase.sin() * 8000.0) as i16
            });
            let mut encoded = [0; MAX_PACKET];
            let length = encoder.encode(&pcm, plan, &mut encoded).unwrap();
            assert_eq!(length, 70);
            encoded[..length].to_vec()
        })
        .collect()
}

struct Speaker {
    playback: Playback,
    playout: Playout,
    queue: SampleRing,
    floor: usize,
}

impl Speaker {
    fn buffered(start: Instant, encoded: &[Vec<u8>]) -> Self {
        let mut speaker = Self {
            playback: Playback::new(PrimaryDecoder::new().unwrap(), start),
            playout: Playout::new(),
            queue: SampleRing::new(BUFFER_SAMPLES),
            floor: 0,
        };
        for (sequence, unit) in encoded.iter().enumerate() {
            let at = start + FRAME_TIME * sequence as u32;
            speaker.receive(&packet(sequence, unit, None), at);
            assert!(speaker.poll(at + JITTER_HOLD).is_some());
        }
        speaker.playback.take_decode_evidence();
        speaker
    }

    fn receive(&mut self, record: &[u8], at: Instant) {
        assert_eq!(
            self.playback.ingest(record, at),
            Arrival::Accepted { signal: true }
        );
    }

    fn poll(&mut self, at: Instant) -> Option<Vec<i16>> {
        self.poll_with_observed_callbacks(at, false)
    }

    fn poll_with_observed_callbacks(&mut self, at: Instant, observe: bool) -> Option<Vec<i16>> {
        let playout = &self.playout;
        let queue = &self.queue;
        let floor = self.floor;
        let mut result = None;
        self.playback.drain_to_route(
            at,
            || {
                let capacity = OutputCapacity {
                    playing_route: playout.playing_route(),
                    callback_frames: if observe { playout.device_callback_frames() } else { 0 },
                    stable_callback: if observe { playout.stable_callback() } else { None },
                    ..crate::output_capacity(queue, floor)
                };
                (playout.recovery_epoch(), capacity)
            },
            |&epoch, frames, step| {
                playout.reuse_recovery_for_hold(
                    queue.len() / CHANNELS,
                    epoch,
                    frames,
                    step,
                    PLAYOUT_TARGET_FRAMES,
                )
            },
            |epoch, pcm, _, _, _, state| {
                playout.set_buffered_source(epoch, state.buffered);
                assert_eq!(epoch, playout.recovery_epoch());
                assert_eq!(queue.push(pcm), pcm.len());
                assert!(result.replace(pcm.to_vec()).is_none());
                Some(if observe { epoch } else { 0 })
            },
        );
        result
    }

    fn render(&self, frames: usize) -> Vec<i16> {
        self.render_observed(frames, |_| {})
    }

    fn render_observed(
        &self,
        frames: usize,
        observe: impl FnOnce(&crate::playout::Rendered),
    ) -> Vec<i16> {
        let generation = self.playout.device_generation();
        let mut output = vec![0; frames * CHANNELS];
        let delivered = self
            .playout
            .render(&self.queue, &mut output, PLAYOUT_TARGET_FRAMES);
        self.playout
            .finish_device_buffer(&mut output, &delivered, generation);
        assert_eq!(delivered.samples, output.len());
        assert_eq!(delivered.dropped_frames, 0);
        assert!(!delivered.underrun);
        assert!(output.iter().any(|&sample| sample != 0));
        observe(&delivered);
        output
    }
}

#[test]
fn funded_history_reaches_playing_speaker_with_continuous_reference_pcm() {
    let start = Instant::now();
    let at = |ms| start + Duration::from_millis(ms);
    let encoded = startup_units(6);
    let mut recovered = Speaker::buffered(start, &encoded[..4]);
    let mut reference = Speaker::buffered(start, &encoded[..4]);
    assert_eq!(recovered.render(192), reference.render(192));
    reference.receive(&packet(4, &encoded[4], None), at(40));
    // The primed route consumes 4 ms callbacks at 38, 42 and 46 ms.
    for _ in [42, 46] {
        assert_eq!(recovered.render(192), reference.render(192));
    }
    assert!(recovered.poll(at(48)).is_none());
    // The 50 ms callback uses queued PCM before the carrier arrives at 51 ms.
    assert_eq!(recovered.render(192), reference.render(192));
    let carrier = packet(5, &encoded[5], Some(&encoded[4]));
    recovered.receive(&carrier, at(51));
    reference.receive(&carrier, at(51));
    let repaired_pcm = recovered.poll(at(51)).unwrap();
    // Publish the reference original in the same callback interval as the repair.
    // The real resampler uses queue depth to select its playback rate.
    let source_pcm = reference.poll(at(51)).unwrap();
    assert_eq!(repaired_pcm, source_pcm);
    let evidence = recovered.playback.take_decode_evidence();
    assert_eq!((evidence.fec_frames, evidence.plc_frames), (FRAMES, 0));

    for _ in [54, 58] {
        assert_eq!(recovered.render(192), reference.render(192));
    }
    assert_eq!(
        recovered.poll(at(59)).unwrap(),
        reference.poll(at(59)).unwrap()
    );
    for _ in (62..=90).step_by(4) {
        assert_eq!(recovered.render(192), reference.render(192));
    }
    // The real renderer's read head passed the repaired frame and entered its successor.
    assert!(recovered.queue.read_cursor() > 5 * FRAME_SAMPLES);
}

#[test]
fn depleted_or_replaced_speaker_cancels_the_missing_frame_wait() {
    let start = Instant::now();
    let at = |ms| start + Duration::from_millis(ms);
    let encoded = startup_units(6);
    let carrier = packet(5, &encoded[5], Some(&encoded[4]));
    let mut reference = PrimaryDecoder::new().unwrap();
    let mut source_pcm = [0; FRAME_SAMPLES];
    for source in &encoded[..5] {
        assert_eq!(
            reference.decode_original(FORMAT, source, &mut source_pcm),
            1
        );
    }
    for (replace, carrier_queued) in [(false, false), (true, false), (false, true), (true, true)] {
        let mut speaker = Speaker::buffered(start, &encoded[..4]);
        speaker.render(192);
        speaker.render(192);
        speaker.render(192);
        assert!(speaker.poll(at(48)).is_none());
        if replace {
            // A new, already-playing route also has enough PCM. Its reserve cannot
            // pay for a wait that began on the retired route.
            let previous = speaker.playout.recovery_epoch();
            speaker.playout.request_reset();
            speaker.floor = speaker.queue.write_cursor();
            speaker.playout.apply_reset();
            speaker.queue.discard_before(speaker.floor);
            let fresh = vec![2300; 1536 * CHANNELS];
            assert_eq!(speaker.queue.push(&fresh), fresh.len());
            speaker.render(192);
            assert_ne!(speaker.playout.recovery_epoch(), previous);
            assert!(speaker.queue.len() / CHANNELS > PLAYOUT_TARGET_FRAMES + 192);
        } else {
            speaker.render(576);
            assert!(speaker.queue.len() / CHANNELS < PLAYOUT_TARGET_FRAMES);
        }
        // Either the poll observes cancellation first, or intake queues the
        // carrier before the poll sees both the new capacity and its history.
        let decision_at = if carrier_queued {
            speaker.receive(&carrier, at(51));
            at(51)
        } else {
            at(49)
        };
        let committed = speaker.poll(decision_at).unwrap();
        let evidence = speaker.playback.take_decode_evidence();
        if carrier_queued {
            assert_eq!(committed.as_slice(), source_pcm);
            assert_eq!((evidence.fec_frames, evidence.plc_frames), (FRAMES, 0));
        } else {
            assert_ne!(committed.as_slice(), source_pcm);
            assert_eq!((evidence.fec_frames, evidence.plc_frames), (0, FRAMES));
        }

        if !carrier_queued {
            speaker.receive(&carrier, at(51));
        }
        assert!(speaker.poll(at(51)).is_none());
        speaker.render(192);
        assert!(speaker.poll(at(59)).is_some());
        let evidence = speaker.playback.take_decode_evidence();
        assert_eq!((evidence.original_frames, evidence.fec_frames), (FRAMES, 0));
    }
}

#[test]
fn priming_or_recovery_debt_keeps_queued_pcm_out_of_the_grace_budget() {
    let start = Instant::now();
    let encoded = startup_units(3);
    for recovery_debt in [false, true] {
        let mut speaker = Speaker::buffered(start, &encoded);
        if recovery_debt {
            speaker.render(48);
            assert!(speaker
                .playout
                .add_recovery_frames_for(speaker.playout.recovery_epoch(), 48,));
        }
        assert!(speaker.queue.len() / CHANNELS > PLAYOUT_TARGET_FRAMES + 192);
        assert_eq!(speaker.playout.playing_route(), None);
        assert!(speaker.poll(start + Duration::from_millis(38)).is_some());
        let evidence = speaker.playback.take_decode_evidence();
        assert_eq!((evidence.fec_frames, evidence.plc_frames), (0, FRAMES));
    }
}

#[test]
fn plain_successor_and_late_repair_play_the_same_concealment_once() {
    let start = Instant::now();
    let at = |ms| start + Duration::from_millis(ms);
    let encoded = startup_units(6);
    let mut plain = Speaker::buffered(start, &encoded[..4]);
    let mut late = Speaker::buffered(start, &encoded[..4]);

    for _ in [38, 42, 46] {
        assert_eq!(plain.render(192), late.render(192));
    }
    assert!(plain.poll(at(48)).is_none());
    assert!(late.poll(at(48)).is_none());
    assert_eq!(plain.render(192), late.render(192));

    plain.receive(&packet(5, &encoded[5], None), at(51));
    let plain_plc = plain.poll(at(51)).unwrap();
    assert!(late.poll(at(51)).is_none());
    assert_eq!(plain_plc, late.poll(at(52)).unwrap());
    late.receive(&packet(5, &encoded[5], Some(&encoded[4])), at(53));
    assert!(plain.poll(at(53)).is_none());
    assert!(late.poll(at(53)).is_none());

    for _ in [54, 58] {
        assert_eq!(plain.render(192), late.render(192));
    }
    assert_eq!(plain.poll(at(59)).unwrap(), late.poll(at(59)).unwrap());
    for _ in (62..=90).step_by(4) {
        assert_eq!(plain.render(192), late.render(192));
    }
    for speaker in [&mut plain, &mut late] {
        let evidence = speaker.playback.take_decode_evidence();
        assert_eq!(
            (
                evidence.original_frames,
                evidence.fec_frames,
                evidence.plc_frames
            ),
            (FRAMES, 0, FRAMES),
        );
        assert!(speaker.queue.read_cursor() > 5 * FRAME_SAMPLES);
    }
}

const STEADY_MISSING: usize = 18;

fn receive_paced(
    speaker: &mut Speaker,
    capture_epoch: Instant,
    at: Instant,
    sequence: usize,
    encoded: &[Vec<u8>],
    history: bool,
) {
    // capture_epoch is the completion of the first encoded 10 ms source.
    assert!(at >= capture_epoch + FRAME_TIME * sequence as u32);
    let previous = history.then(|| encoded[sequence - 1].as_slice());
    let body = packet(sequence, &encoded[sequence], previous);
    let capacity = OutputCapacity {
        playing_route: speaker.playout.playing_route(),
        callback_frames: 0,
        ..crate::output_capacity(&speaker.queue, speaker.floor)
    };
    assert_eq!(
        speaker
            .playback
            .ingest_record(&body, at, None, false, Some(capacity)),
        Arrival::Accepted { signal: true }
    );
}

fn steady_speaker(start: Instant, encoded: &[Vec<u8>], native_missing_source: bool) -> Speaker {
    let mut speaker = Speaker::buffered(start, &encoded[..4]);
    let capture_epoch = start - Duration::from_millis(30);
    let mut callbacks = 0;
    for ms in 38u64..188 {
        let at = start + Duration::from_millis(ms);
        if (ms - 38).is_multiple_of(4) {
            speaker.render(192);
            callbacks += 1;
        }
        if ms.is_multiple_of(10) {
            let sequence = (ms / 10) as usize;
            if sequence < STEADY_MISSING || native_missing_source {
                receive_paced(&mut speaker, capture_epoch, at, sequence, encoded, false);
            }
        }
        if ms >= 48 && ms % 10 == 8 {
            assert!(speaker.poll(at).is_some());
        }
    }
    assert_eq!(callbacks, 38);
    assert_eq!(speaker.playback.next, Some(STEADY_MISSING as u64));
    assert_eq!(
        speaker.playback.deadline,
        Some(start + Duration::from_millis(188))
    );
    assert_eq!(speaker.playback.hold(), JITTER_HOLD);
    assert_eq!(
        speaker.playout.playing_route(),
        Some(speaker.playout.recovery_epoch())
    );
    let routed = speaker.queue.len() / CHANNELS;
    assert!(routed >= PLAYOUT_TARGET_FRAMES + crate::playout::maximum_source_frames(192));
    assert!(routed + FRAMES as usize <= OUTPUT_CEILING);
    let warm = speaker.playback.take_decode_evidence();
    assert_eq!((warm.original_frames, warm.plc_frames), (14 * FRAMES, 0));
    speaker
}

fn steady_ordered_history(future_ms: u64) {
    let capture_epoch = Instant::now();
    let start = capture_epoch + Duration::from_millis(30);
    let at = |ms| start + Duration::from_millis(ms);
    let n = STEADY_MISSING;
    let encoded = startup_units(n + 4);
    let mut recovered = steady_speaker(start, &encoded, false);
    let mut reference = steady_speaker(start, &encoded, true);
    let mut missing_pcm = None;
    let mut early_callback = None;
    let mut cutoff = None;
    for ms in 187..=190 {
        if ms == 190 {
            // Both commits follow this callback. The native reference was
            // accepted at 180 ms and is published in the same device interval.
            early_callback = Some((recovered.render(192), reference.render(192)));
        }
        if ms == future_ms || ms == 190 {
            let carrier = ms == 190;
            let sequence = if carrier { n + 1 } else { n + 2 };
            for speaker in [&mut recovered, &mut reference] {
                receive_paced(speaker, capture_epoch, at(ms), sequence, &encoded, carrier);
            }
        }
        if let Some(pcm) = recovered.poll(at(ms)) {
            assert!(missing_pcm.replace(pcm).is_none());
        }
        if ms == future_ms.max(188) {
            cutoff = recovered.playback.protection_wake();
        }
    }
    let native = reference.poll(at(190)).unwrap();
    let decision = recovered.playback.take_decode_evidence();
    eprintln!(
        "future_ms={future_ms} original={} history={} plc={}",
        decision.original_frames, decision.history_frames, decision.plc_frames
    );
    assert!(
        missing_pcm.as_deref() == Some(native.as_slice()),
        "missing source must match its native LC3 waveform"
    );
    assert_eq!(cutoff, Some(at(192)));
    assert_eq!(
        (
            decision.history_frames,
            decision.fec_frames,
            decision.plc_frames
        ),
        (FRAMES, FRAMES, 0)
    );
    assert_eq!(recovered.playback.deadline, Some(at(198)));
    assert_eq!(reference.playback.deadline, Some(at(198)));
    let (heard, wanted) = early_callback.unwrap();
    assert!(
        heard == wanted,
        "callback before source publication differs"
    );

    let centers = [n, n + 1, n + 2].map(|id| id * FRAME_SAMPLES + FRAME_SAMPLES / 2);
    let mut center_callbacks = [0; 3];
    for ms in 191u64..=258 {
        if (ms - 38).is_multiple_of(4) {
            #[cfg(not(feature = "audio-latency"))]
            let before = recovered.queue.read_cursor();
            let heard = recovered.render_observed(192, |delivery| {
                #[cfg(feature = "audio-latency")]
                for (index, &cursor) in centers.iter().enumerate() {
                    if let Some((frame, _)) = delivery.source.and_then(|m| m.output_for(cursor)) {
                        assert!(frame < delivery.samples / CHANNELS);
                        center_callbacks[index] += 1;
                    }
                }
                #[cfg(not(feature = "audio-latency"))]
                let _ = delivery;
            });
            #[cfg(not(feature = "audio-latency"))]
            for (index, &cursor) in centers.iter().enumerate() {
                if (before..recovered.queue.read_cursor()).contains(&cursor) {
                    center_callbacks[index] += 1;
                }
            }
            assert!(
                heard == reference.render(192),
                "callback PCM differs at {ms} ms"
            );
            if center_callbacks == [1; 3]
                && recovered.queue.read_cursor() >= centers[2] + 2 * CHANNELS
            {
                break;
            }
        }
        if ms == 198 || ms == 208 {
            let actual = recovered.poll(at(ms)).unwrap();
            let expected = reference.poll(at(ms)).unwrap();
            assert!(actual == expected, "successor PCM differs at {ms} ms");
        }
    }
    assert_eq!(center_callbacks, [1; 3]);
    assert_eq!(recovered.playback.next, Some((n + 3) as u64));
    let successors = recovered.playback.take_decode_evidence();
    assert_eq!(
        (
            successors.original_frames,
            successors.fec_frames,
            successors.plc_frames
        ),
        (2 * FRAMES, 0, 0)
    );
}

#[test]
fn unrelated_future_record_does_not_preempt_the_first_history_wait() {
    steady_ordered_history(187);
}

#[test]
fn unrelated_future_record_does_not_interrupt_a_funded_history_wait() {
    steady_ordered_history(189);
}

#[test]
fn unrelated_records_cannot_extend_the_funded_history_cutoff() {
    let capture_epoch = Instant::now();
    let start = capture_epoch + Duration::from_millis(30);
    let at = |us| start + Duration::from_micros(us);
    let n = STEADY_MISSING;
    let encoded = startup_units(n + 4);
    let mut speaker = steady_speaker(start, &encoded, false);
    let cutoff = at(192_000);
    assert!(speaker.poll(at(188_000)).is_none());
    assert_eq!(speaker.playback.protection_wake(), Some(cutoff));
    for (id, us) in [(n + 2, 188_500), (n + 3, 189_500)] {
        receive_paced(&mut speaker, capture_epoch, at(us), id, &encoded, false);
        assert!(speaker.poll(at(us)).is_none());
        assert_eq!(speaker.playback.protection_wake(), Some(cutoff));
    }
    speaker.render(192); // 190 ms
    let left = Duration::from_micros(250);
    assert_eq!(
        crate::decode_read_wait(speaker.playback.next_wake(), at(189_500), cutoff - left),
        crate::ReceiveWait::Until(cutoff),
    );
    assert!(speaker.poll(cutoff).is_some());
    assert_eq!(speaker.playback.next, Some((n + 1) as u64));
    assert_eq!(speaker.playback.deadline, Some(at(198_000)));
    receive_paced(
        &mut speaker,
        capture_epoch,
        at(193_000),
        n + 1,
        &encoded,
        true,
    );
    assert!(speaker.poll(at(193_000)).is_none());
    let evidence = speaker.playback.take_decode_evidence();
    assert_eq!(
        (
            evidence.history_frames,
            evidence.fec_frames,
            evidence.plc_frames
        ),
        (0, 0, FRAMES)
    );
}

#[test]
fn ordinary_decode_wake_feeds_the_next_speaker_callback() {
    const LAST: usize = 210;
    let start = Instant::now();
    let units = startup_units(LAST + 1);
    let at = |us| start + Duration::from_micros(us);
    let capture_us = LAST as u64 * 10_000;
    let render = |speaker: &Speaker| {
        let mut output = [0; FRAME_SAMPLES];
        let generation = speaker.playout.device_generation();
        let result = speaker
            .playout
            .render(&speaker.queue, &mut output, PLAYOUT_TARGET_FRAMES);
        speaker
            .playout
            .finish_device_buffer(&mut output, &result, generation);
        result
    };
    // Reproduced timing followed by held-out arrival and callback phases from seed 19473.
    for (arrival_phase, callback_phase) in [(7000, 9000), (5772, 8698), (6432, 8062), (7208, 8561)]
    {
        let mut speaker = Speaker::buffered(start, &[]);
        speaker.playback.set_protection_preference(100);
        let arrival_us = capture_us + 10_000 + arrival_phase;
        let callback = at(capture_us + 10_000 + callback_phase);
        let mut input = 0usize;
        let mut poll_us = 0;
        // Periodic capture and playback, with a path delay rising by 250 us
        // per packet to 10 ms. Deliveries and 4 ms receiver ticks warm the ring.
        for us in (0..arrival_us).step_by(50) {
            let delay_us = input.saturating_sub(160).min(40) as u64 * 250;
            let ready = input < LAST && us == input as u64 * 10_000 + delay_us;
            if ready {
                receive_paced(&mut speaker, start, at(us), input, &units, false);
                input += 1;
            }
            if ready || us >= poll_us {
                speaker.poll(at(us));
                poll_us = us + 4000;
            }
            if us % 10_000 == 9000 {
                assert!(!render(&speaker).underrun);
            }
        }
        let warm = speaker.playback.take_decode_evidence();
        assert_eq!(
            (warm.original_frames, warm.plc_frames),
            (LAST as u64 * FRAMES, 0)
        );
        let arrived = at(arrival_us);
        receive_paced(&mut speaker, start, arrived, LAST, &units, false);
        assert!(speaker.poll(arrived).is_none());
        assert!(speaker.playback.protection_wake().is_none());
        let due = speaker.playback.next_wake();
        assert_eq!(due, Some(at(capture_us + 18_000)));
        let wake = match crate::decode_read_wait(due, arrived, arrived) {
            crate::ReceiveWait::Until(cutoff) => cutoff,
            crate::ReceiveWait::Read(wait) => arrived + wait,
            crate::ReceiveWait::Repoll => arrived,
        };
        if wake <= callback {
            assert!(speaker.poll(wake).is_some());
        }
        let played = render(&speaker);
        assert_eq!(
            played.samples, FRAME_SAMPLES,
            "arrival {arrival_phase}, callback {callback_phase}"
        );
        assert!(!played.underrun);
        assert_eq!(Some(wake), due);
        let evidence = speaker.playback.take_decode_evidence();
        assert_eq!((evidence.original_frames, evidence.plc_frames), (FRAMES, 0));
    }
}

#[path = "ready_source_supply_tests.rs"]
mod ready_source_supply_tests;
