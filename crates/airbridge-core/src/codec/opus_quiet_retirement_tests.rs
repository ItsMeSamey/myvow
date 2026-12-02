use super::*;
use super::tests::{packet, render};

#[test]
fn overdue_opus_silence_preserves_a_quiet_tail_and_returns_to_the_native_onset() {
    use std::cell::Cell;
    const FIRST: u64 = 6;
    const END: u64 = FIRST + 40;
    const FRAMES: usize = FRAME_SAMPLES / CHANNELS;
    let start = Instant::now();
    let plan = PrimaryEncoding::selected(
        Rate { bitrate: 80_000, loss_percent: 0 }, 0, crate::SendCodec::Opus, 80,
        crate::SendChannels::Stereo, crate::OpusSignal::Music,
    );
    for active_channel in 0..CHANNELS {
        for (stalled, first_width) in [(false, 192), (true, 192), (true, 480)] {
            // Obtain callback evidence through a backed physical-read model.
            // Both arms then use the same 192-frame resumed FIFO schedule.
            let playout = crate::playout::Playout::new();
            let queue = crate::ring::SampleRing::playback(crate::playout::BUFFER_SAMPLES);
            assert_eq!(queue.push(&[71; 4 * FRAME_SAMPLES]), 4 * FRAME_SAMPLES);
            let device = playout.device_generation();
            for width in [first_width, 192, 192] {
                let mut samples = vec![0; width * CHANNELS];
                let rendered = playout.render(&queue, &mut samples, crate::PLAYOUT_TARGET_FRAMES);
                assert_eq!(rendered.samples, samples.len());
                playout.finish_device_buffer(&mut samples, &rendered, device);
            }
            let route = playout.playing_route().unwrap();
            assert_eq!(playout.device_callback_frames(), first_width);
            assert_eq!(playout.stable_callback(), Some((device, 192)));
            let mut rx = Playback::new(PrimaryDecoder::new().unwrap(), start);
            let mut reference = PrimaryDecoder::new().unwrap();
            let mut encoder = PrimaryEncoder::new().unwrap();
            let mut decoded = [0; FRAME_SAMPLES];
            // A quiet, one-sided note leaves a small real overlap in the
            // first dictionary frame. Render this tail even after a stall.
            for seq in 0..FIRST {
                let mut pcm = [0; FRAME_SAMPLES];
                for (i, frame) in pcm.chunks_exact_mut(CHANNELS).enumerate() {
                    frame[active_channel] = (16.0 * (i as f32 * 0.07).sin()) as i16;
                }
                let mut bytes = [0; MAX_PACKET];
                let n = encoder.encode(&pcm, plan, &mut bytes).unwrap();
                let body = [typed_header(seq, true, 1, plan.format, false).as_slice(), &bytes[..n]].concat();
                let at = start + FRAME_TIME * seq as u32;
                assert_eq!(reference.decode_original(plan.format, &bytes[..n], &mut decoded), 1);
                assert_eq!(rx.ingest(&body, at), Arrival::Accepted { signal: true });
                assert_eq!(render(&mut rx, at + JITTER_HOLD).len(), FRAME_SAMPLES);
            }
            // The three-byte CELT digital-silence packet still uses the
            // live prediction history when reconstructed from this span.
            let span = SilenceSpan { first: FIRST, end: END, format: plan.format, unit_bytes: 0xf4 };
            assert_eq!(SilenceSpan::read(&span.bytes()), Some(span));
            let mut tails = Vec::new();
            for _ in FIRST..END {
                assert!(Playback::decode_quiet(&mut reference, span, &mut decoded));
                if decoded.iter().any(|&s| s != 0) {
                    tails.push(decoded.to_vec());
                }
            }
            assert!(!tails.is_empty());
            assert!(tails[0].chunks_exact(CHANNELS).any(|f| f[active_channel] != 0));
            assert!(tails[0].iter().all(|&s| s.unsigned_abs() <= 64));
            let onset = packet(END, true, plan, &mut encoder);
            assert_eq!(reference.decode_original(plan.format, &onset[HEADER..], &mut decoded), 1);
            assert!(decoded.iter().any(|&s| s.unsigned_abs() > 128));
            let first_due = rx.deadline.unwrap();
            let receipt = if stalled { start + FRAME_TIME * END as u32 } else { first_due };
            rx.note_silence(span, receipt);
            // For the punctual arm, deliver the onset near its scheduled
            // slot so it owns the same ordinary lifetime as in production.
            let onset_at = if stalled { receipt } else { start + FRAME_TIME * END as u32 };
            let depth = Cell::new(3 * FRAMES);
            let capacity = || OutputCapacity {
                route_frames: depth.get(), writable_frames: 4096 - depth.get(),
                playing_route: playout.playing_route(),
                callback_frames: playout.device_callback_frames(),
                stable_callback: playout.stable_callback(),
                staging_advance: 0,
            };
            if first_width == 480 {
                let before = capacity();
                // Both paired bounds (382 and 953 frames) are below the
                // ordinary 960-frame floor. Every subfloor depth still fails.
                for depth in [
                    crate::playout::paired_callback_reserve(192),
                    crate::playout::paired_callback_reserve(first_width) - 1,
                    crate::PLAYOUT_TARGET_FRAMES - 1,
                ] {
                    assert!(quiet_reserve(Some(OutputCapacity { route_frames: depth, ..before })).is_none());
                }
                assert!(quiet_reserve(Some(OutputCapacity {
                    route_frames: crate::PLAYOUT_TARGET_FRAMES, ..before
                })).is_some());
            }
            let mut emitted = Vec::new();
            let mut onset_pcm = None;
            let mut expiry = None;
            let begin = if stalled { receipt + JITTER_HOLD } else { first_due };
            for ms in 0..=600 {
                let now = begin + Duration::from_millis(ms);
                if now >= onset_at && expiry.is_none() {
                    assert_eq!(rx.ingest_record(&onset, onset_at, None, false, Some(capacity())),
                        Arrival::Accepted { signal: true });
                    expiry = rx.blocks.iter().find(|b| b.sequence == END).map(|b| b.expires);
                }
                let next = rx.next.unwrap();
                if ms % 4 == 0 {
                    assert!(depth.get() >= 192, "short callback at {ms} ms");
                    depth.set(depth.get() - 192);
                }
                rx.drain_to_route_budget(now, None, 1, || (route, capacity()),
                    |_, _, _| 0, |owner, pcm, concealed, _, _, _| {
                    assert!(!concealed);
                    depth.set(depth.get() + pcm.len() / CHANNELS);
                    if next == END {
                        onset_pcm = Some(pcm.to_vec());
                    } else {
                        emitted.push(pcm.to_vec());
                    }
                    Some(owner)
                });
                if rx.last_original_end == Some(END + 1) {
                    assert!(now <= expiry.unwrap());
                    break;
                }
            }
            assert_eq!(onset_pcm.as_deref(), Some(decoded.as_slice()));
            let retired = rx.take_decode_evidence();
            assert_eq!(retired.reorder_discarded_slots, 0);
            assert_eq!(retired.plc_frames, 0);
            assert_eq!(emitted.len() as u64 + retired.retired_silent_frames / FRAMES as u64, END - FIRST);
            assert_eq!(retired.retired_silent_frames > 0, stalled);
            emitted.retain(|pcm| pcm.iter().any(|&s| s != 0));
            assert_eq!(emitted, tails);
        }
    }
}

#[test]
fn omission_rechecks_the_playing_route_and_current_reserve_after_decode() {
    const FRAMES: usize = FRAME_SAMPLES / CHANNELS;
    let start = Instant::now();
    let plan = PrimaryEncoding::selected(
        Rate::default(), 0, crate::SendCodec::Opus, 64, crate::SendChannels::Stereo, crate::OpusSignal::Music,
    );
    let mut encoder = PrimaryEncoder::new().unwrap();
    let onset = packet(8, true, plan, &mut encoder);
    let seed = [typed_header(0, false, 1, plan.format, false).as_slice(), &[0xf4, 0xff, 0xfe]].concat();
    let span = SilenceSpan { first: 1, end: 8, format: plan.format, unit_bytes: 0xf4 };
    let received = start + FRAME_TIME * 8;
    let resume = received + JITTER_HOLD;
    let backed = OutputCapacity {
        route_frames: 3 * FRAMES, writable_frames: 4096 - 3 * FRAMES,
        playing_route: Some(4), stable_callback: Some((10, 192)), callback_frames: 192,
        staging_advance: 0,
    };
    for (second, should_retire) in [
        (backed, true),
        (OutputCapacity { playing_route: None, ..backed }, false),
        (OutputCapacity { playing_route: Some(8), ..backed }, false),
        (OutputCapacity { stable_callback: None, ..backed }, false),
        (OutputCapacity { stable_callback: Some((12, 192)), ..backed }, false),
        (OutputCapacity { stable_callback: Some((10, 96)), callback_frames: 96, ..backed }, false),
        // Same physical width, different peak between the two snapshots.
        (OutputCapacity { callback_frames: 480, ..backed }, false),
        (OutputCapacity { callback_frames: 96, ..backed }, false),
        (OutputCapacity { callback_frames: 481, ..backed }, false),
        (OutputCapacity { callback_frames: 0, ..backed }, false),
        (OutputCapacity { stable_callback: Some((10, 0)), callback_frames: 0, ..backed }, false),
        (OutputCapacity { staging_advance: 1, ..backed }, false),
        (OutputCapacity { route_frames: 1, ..backed }, false),
    ] {
        let mut rx = Playback::new(PrimaryDecoder::new().unwrap(), start);
        assert_eq!(rx.ingest(&seed, start), Arrival::Accepted { signal: false });
        assert!(render(&mut rx, start + JITTER_HOLD).iter().all(|&s| s == 0));
        rx.note_silence(span, received);
        assert_eq!(rx.ingest(&onset, received), Arrival::Accepted { signal: true });
        let expiry = rx.blocks[0].expires;
        let deadline = rx.deadline;
        let proof = rx.quiet.spans[0];
        // Even a subsequent worker stall cannot shorten a rest that arrived
        // ahead of its published source cadence.
        assert!(!rx.overdue_opus_quiet(proof, received, resume + FRAME_TIME));
        assert!(!rx.overdue_opus_quiet(proof, deadline.unwrap(), received));
        let no_room = OutputCapacity { writable_frames: 0, ..backed };
        rx.drain_to_route_budget(resume, None, 1, || (4, no_room), |_, _, _| 0,
            |_, _, _, _, _, _| panic!("full FIFO accepted a write"));
        assert_eq!((rx.next, rx.deadline), (Some(1), deadline));
        assert_eq!(rx.take_decode_evidence().retired_silent_frames, 0);

        let mut snapshots = 0;
        let mut writes = 0;
        rx.drain_to_route_budget(resume, None, 1, || {
            snapshots += 1;
            let capacity = if snapshots == 1 { backed } else { second };
            (capacity.playing_route.unwrap_or(99), capacity)
        }, |_, _, _| 0, |owner, pcm, concealed, _, _, _| {
            assert_eq!(owner, 4);
            assert_eq!(pcm, &[0; FRAME_SAMPLES]);
            assert!(!concealed);
            writes += 1;
            Some(owner)
        });
        assert_eq!(snapshots, 2);
        assert_eq!(writes, usize::from(!should_retire));
        assert_eq!(rx.take_decode_evidence().retired_silent_frames, u64::from(should_retire) * FRAMES as u64);
        assert_eq!(rx.next, Some(2));
        assert_eq!(rx.deadline, deadline.map(|at| at + FRAME_TIME));
        assert_eq!(rx.blocks[0].expires, expiry);
    }
}
