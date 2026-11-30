use super::*;

fn first_packet(preference: SendCodecPreference, accept_opus: bool) -> (Vec<u8>, Stats) {
    let session = paused_capture_sender();
    let shared = &session.inner;
    shared.set_peer(Some(Peer {
        addr: bind(),
        epoch: [1; 16],
    }));
    shared.stopped.store(false, Ordering::Release);
    session.set_send_codec_preference(preference).unwrap();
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
fn lc3_presets_change_native_packet_width_and_channel_format() {
    for (bitrate, channels, format) in [
        (64, SendChannels::Mono, codec::PrimaryFormat::Lc3Mono10),
        (128, SendChannels::Stereo, codec::PrimaryFormat::Lc3Stereo10),
    ] {
        let (packet, stats) = first_packet(
            SendCodecPreference {
                lc3_bitrate_kbps: bitrate,
                lc3_channels: channels,
                ..Default::default()
            },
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
    let (legacy, fallback_stats) = first_packet(settings, false);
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
            SendCodecPreference {
                opus_bitrate_kbps: bitrate,
                opus_channels: channels,
                ..settings
            },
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
        SendCodecPreference {
            lc3_bitrate_kbps: 128,
            lc3_channels: SendChannels::Stereo,
            ..Default::default()
        },
        true,
    );
    let (mut opus, _) = first_packet(
        SendCodecPreference {
            codec: SendCodec::Opus,
            opus_bitrate_kbps: 64,
            opus_channels: SendChannels::Mono,
            ..Default::default()
        },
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
