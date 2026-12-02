use super::*;
use std::cell::Cell;

fn first_packet(preference: Option<SendCodecPreference>, accept_opus: bool) -> (Vec<u8>, Stats) {
    let session = paused_capture_sender();
    let shared = &session.inner;
    shared.set_peer(Some(Peer {
        addr: bind(),
        epoch: [1; 16],
    }));
    shared.stopped.store(false, Ordering::Release);
    if let Some(preference) = preference {
        session.set_send_codec_preference(preference).unwrap();
    }
    if accept_opus {
        shared.peer_opus_generation.store(
            shared
                .audio_evidence
                .link_generation
                .load(Ordering::Acquire),
            Ordering::Release,
        );
    }
    // Decorrelated input exercises both stereo channels and the variable-rate encoder.
    let mut seed = 1u32;
    let input: [i16; codec::FRAME_SAMPLES] = std::array::from_fn(|_| {
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        (seed >> 16) as i16
    });
    assert_eq!(session.push_capture(&input), input.len());
    let mut packet = None;
    let mut stats = None;
    transmit(
        shared,
        codec::PrimaryEncoder::new().unwrap(),
        |_, kind, body, _| {
            if kind == Kind::Lc3Audio {
                assert!(packet.replace(body.to_vec()).is_none());
            }
            if kind == Kind::Ping {
                stats = Some(session.stats());
                shared.stopped.store(true, Ordering::Release);
                thread::current().unpark();
            }
            true
        },
        |_, _, _| false,
    );
    (
        packet.expect("sender submitted the captured frame"),
        stats.expect("observed the active link after submission"),
    )
}

#[test]
fn unset_codec_prefers_opus_only_with_peer_support_and_explicit_zero_stays_lc3() {
    let (packet, stats) = first_packet(None, true);
    assert_eq!(
        &packet[..codec::HEADER],
        &codec::typed_header(0, true, 1, codec::PrimaryFormat::Opus, false)
    );
    assert_eq!(stats.tx_audio_encoding, Some((SendCodec::Opus, 56_000)));

    for (preference, accept_opus) in [
        (None, false),
        (Some(SendCodecPreference::default()), true),
    ] {
        let (packet, stats) = first_packet(preference, accept_opus);
        assert_eq!(
            &packet[..codec::HEADER],
            &codec::typed_header(0, true, 1, codec::PrimaryFormat::Lc3Stereo10, false)
        );
        assert_eq!(stats.tx_audio_encoding, Some((SendCodec::Lc3, 56_000)));
    }
}

#[test]
fn funded_opus_transmits_plain_packets_without_lc3_repairs() {
    const SOURCES: u32 = 64;
    const SLOT: Duration = Duration::from_millis(10);

    let session = paused_capture_sender();
    let shared = &session.inner;
    shared.set_peer(Some(Peer {
        addr: bind(),
        epoch: [1; 16],
    }));
    shared.stopped.store(false, Ordering::Release);
    shared.peer_opus_generation.store(
        shared
            .audio_evidence
            .link_generation
            .load(Ordering::Acquire),
        Ordering::Release,
    );

    let start = Instant::now();
    let now = Cell::new(start);
    let input: [i16; codec::FRAME_SAMPLES] = std::array::from_fn(|index| {
        let sample = index / CHANNELS;
        let phase = sample as f64 * std::f64::consts::TAU / 96.0;
        let level = if index % CHANNELS == 0 { 3000.0 } else { 1500.0 };
        (phase.sin() * level) as i16
    });
    let push = || assert_eq!(session.push_capture(&input), input.len());
    push();

    let mut playback = codec::Playback::new(codec::PrimaryDecoder::new().unwrap(), start);
    let mut primaries = 0u32;
    let mut next_source = 1;
    let mut budget = codec::repair_budget::RepairBudget::default();
    let nominal_bytes = codec::RateControl::default().rate.bitrate as usize / 800;
    let mut could_afford_repeat = false;
    transmit_with_clock(
        shared,
        codec::PrimaryEncoder::new().unwrap(),
        |_, kind, body, _| {
            if kind == Kind::Lc3Audio {
                assert_eq!(
                    &body[..codec::HEADER],
                    &codec::typed_header(
                        u64::from(primaries),
                        true,
                        1,
                        codec::PrimaryFormat::Opus,
                        false,
                    ),
                );
                let at = now.get();
                assert_eq!(at, start + SLOT * primaries);
                let overhead = 28 + wire::OVERHEAD + codec::HEADER;
                let wire_bytes = body.len() - codec::HEADER + overhead;
                let time = EvidenceTime::model(at);
                budget.sent(time, 1, wire_bytes, 0, nominal_bytes + overhead);
                could_afford_repeat |= budget.can_repeat(time, wire_bytes);
                assert_eq!(
                    playback.ingest(body, at),
                    codec::Arrival::Accepted { signal: true },
                );
                playback.drain(at + Duration::from_millis(9), |_, _| {});
                primaries += 1;
            }
            true
        },
        |_, kind, _| {
            assert_eq!(kind, Kind::ArtworkCapability, "unexpected optional audio handoff");
            true
        },
        || now.get(),
        |delay| {
            let next_capture = start + SLOT * next_source;
            let elapsed = delay
                .max(Duration::from_micros(500))
                .min(next_capture - now.get());
            now.set(now.get() + elapsed);
            if now.get() == next_capture {
                if next_source == SOURCES {
                    shared.stopped.store(true, Ordering::Release);
                } else {
                    push();
                    next_source += 1;
                }
            }
        },
        true,
    );
    assert_eq!(primaries, SOURCES);
    assert!(could_afford_repeat, "exercise the codec guard with earned credit");
    playback.drain(now.get() + Duration::from_millis(9), |_, _| {});
    let evidence = playback.take_decode_evidence();
    assert_eq!(
        evidence.original_frames,
        u64::from(SOURCES) * (codec::FRAME_SAMPLES / CHANNELS) as u64,
    );
}

#[test]
fn lc3_presets_change_native_packet_width_and_channel_format() {
    for (bitrate, channels, format) in [
        (64, SendChannels::Mono, codec::PrimaryFormat::Lc3Mono10),
        (128, SendChannels::Stereo, codec::PrimaryFormat::Lc3Stereo10),
    ] {
        let (packet, stats) = first_packet(
            Some(SendCodecPreference {
                lc3_bitrate_kbps: bitrate,
                lc3_channels: channels,
                ..Default::default()
            }),
            true,
        );
        assert_eq!(
            &packet[..codec::HEADER],
            &codec::typed_header(0, true, 1, format, false)
        );
        assert_eq!(
            stats.tx_audio_encoding,
            Some((SendCodec::Lc3, u32::from(bitrate) * 1000))
        );
        assert_eq!(stats.lc3_target_bps, Some(u32::from(bitrate) * 1000));
        assert_eq!(
            packet.len() - codec::HEADER,
            usize::from(bitrate) * 1000 / 800
        );
    }
}

#[test]
fn opus_selection_requires_peer_support_and_encodes_the_requested_channels_and_rate() {
    let settings = SendCodecPreference {
        codec: SendCodec::Opus,
        lc3_bitrate_kbps: 64,
        lc3_channels: SendChannels::Mono,
        opus_bitrate_kbps: 32,
        opus_channels: SendChannels::Mono,
        ..Default::default()
    };
    let (legacy, fallback_stats) = first_packet(Some(settings), false);
    assert_eq!(
        &legacy[..codec::HEADER],
        &codec::typed_header(0, true, 1, codec::PrimaryFormat::Lc3Mono10, false)
    );
    assert_eq!(legacy.len() - codec::HEADER, 80);
    assert_eq!(
        fallback_stats.tx_audio_encoding,
        Some((SendCodec::Lc3, 64_000))
    );
    assert_eq!(fallback_stats.lc3_target_bps, Some(64_000));
    let opus_packet = |bitrate, channels, expected_channels| {
        let (packet, stats) = first_packet(
            Some(SendCodecPreference {
                opus_bitrate_kbps: bitrate,
                opus_channels: channels,
                ..settings
            }),
            true,
        );
        assert_eq!(
            &packet[..codec::HEADER],
            &codec::typed_header(0, true, 1, codec::PrimaryFormat::Opus, false)
        );
        assert_eq!(
            stats.tx_audio_encoding,
            Some((SendCodec::Opus, u32::from(bitrate) * 1000))
        );
        assert_eq!(stats.lc3_target_bps, None);
        let payload = &packet[codec::HEADER..];
        assert!(!payload.is_empty());
        // SAFETY: the sender produced a complete nonempty packet within MAX_PACKET.
        unsafe {
            assert_eq!(
                libopus_sys::opus_packet_get_nb_channels(payload.as_ptr()),
                expected_channels
            );
            assert_eq!(
                libopus_sys::opus_packet_get_nb_samples(
                    payload.as_ptr(),
                    payload.len() as i32,
                    SAMPLE_RATE as i32
                ),
                480
            );
        }
        payload.len()
    };
    let medium = opus_packet(64, SendChannels::Mono, 1);
    let high = opus_packet(128, SendChannels::Mono, 1);
    assert!(
        high > medium,
        "expected a larger packet for the same source, got {medium} and {high}"
    );
    opus_packet(128, SendChannels::Stereo, 2);
}

#[test]
fn received_encoding_tracks_decoded_primary_and_expires_with_its_link() {
    let (lc3, _) = first_packet(
        Some(SendCodecPreference {
            lc3_bitrate_kbps: 128,
            lc3_channels: SendChannels::Stereo,
            ..Default::default()
        }),
        true,
    );
    let (mut opus, _) = first_packet(
        Some(SendCodecPreference {
            codec: SendCodec::Opus,
            opus_bitrate_kbps: 64,
            opus_channels: SendChannels::Mono,
            ..Default::default()
        }),
        true,
    );
    opus[..codec::HEADER].copy_from_slice(&codec::header(2, true, 1));
    // A legal-looking 10 ms Opus TOC with a missing padding length passes
    // the duration check but cannot be decoded.
    let corrupt = [codec::header(1, true, 1).as_slice(), &[0xf3, 0x41]].concat();

    let session = paused_capture_sender();
    let s = &session.inner;
    s.stopped.store(false, Ordering::Release);
    let start = Instant::now();
    let mut receiver = Receiver {
        activity: ReceiveActivity::default(),
        peer: None,
        pending: None,
        last_seen: start,
        replay: ReplayWindow::default(),
        first_counter: 0,
        latest_bound_counter: 0,
        returns: Default::default(),
        expired_peer: None,
        feedback_counter: 0,
        opus: codec::Playback::new(codec::PrimaryDecoder::new().unwrap(), start),
        quality: quality::QualitySample::default(),
    };
    let peer = Peer { addr: bind(), epoch: [1; 16] };
    receiver.connect(s, peer, 1, || {});
    let receive = |receiver: &mut Receiver, payload, counter, elapsed_ms| {
        receiver.handle(s, peer.addr, Frame {
            epoch: peer.epoch,
            kind: Kind::Lc3Audio,
            nonce_sequence: counter,
            payload,
        });
        receiver.schedule_opus_with_budget(s, start + Duration::from_millis(elapsed_ms), 1);
    };
    receive(&mut receiver, &lc3, 2, 10);
    let expected_lc3 = Some(ReceivedAudioEncoding {
        codec: SendCodec::Lc3,
        channels: 2,
        bitrate_bps: Some(128_000),
    });
    assert_eq!(session.stats().rx_audio_encoding, expected_lc3);

    // Without a new decoded primary, a malformed payload cannot replace or
    // refresh the last observation.
    let previous = *s.received_encoding.lock().unwrap();
    receive(&mut receiver, &corrupt, 3, 20);
    assert_eq!(*s.received_encoding.lock().unwrap(), previous);
    assert_eq!(session.stats().rx_audio_encoding, expected_lc3);

    receive(&mut receiver, &opus, 4, 30);
    let expected_opus = ReceivedAudioEncoding {
        codec: SendCodec::Opus,
        channels: 1,
        bitrate_bps: None,
    };
    assert_eq!(session.stats().rx_audio_encoding, Some(expected_opus));
    *s.received_encoding.lock().unwrap() = Some((expected_opus, start - RX_ENCODING_MAX_AGE));
    assert_eq!(session.stats().rx_audio_encoding, None);
    *s.received_encoding.lock().unwrap() = Some((expected_opus, Instant::now()));
    receiver.connect(s, peer, 5, || {});
    assert!(s.received_encoding.lock().unwrap().is_none());
    assert_eq!(session.stats().rx_audio_encoding, None);
}
