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
fn unset_codec_and_explicit_zero_use_lc3_even_with_opus_support() {
    for (preference, accept_opus) in [
        (None, true),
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
    session.set_send_codec_preference(SendCodecPreference {
        codec: SendCodec::Opus,
        ..Default::default()
    }).unwrap();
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
        established_retry: None,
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

fn repeat_capability_receiver(shared: &Shared, peer: Peer) -> Receiver {
    let now = Instant::now();
    let mut receiver = Receiver {
        activity: ReceiveActivity::default(), peer: None, pending: None,
        established_retry: None,
        last_seen: now, replay: ReplayWindow::default(), first_counter: 0,
        latest_bound_counter: 0, expired_peer: None, returns: Default::default(), feedback_counter: 0,
        opus: codec::Playback::new(codec::PrimaryDecoder::new().unwrap(), now),
        quality: quality::QualitySample::default(),
    };
    receiver.connect(shared, peer, 10, || {});
    receiver
}

#[test]
fn opus_repeat_requires_own_authenticated_combined_ping_in_current_binding() {
    let session = paused_capture_sender();
    let s = &session.inner;
    let peer = Peer { addr: "127.0.0.1:49760".parse().unwrap(), epoch: [7; 16] };
    let mut rx = repeat_capability_receiver(s, peer);
    let generation = s.audio_evidence.link_generation.load(Ordering::Acquire);
    let both = (s.elapsed_micros() | PING_OPUS_DECODER | PING_OPUS_REPEAT).to_le_bytes();
    let decoder = (s.elapsed_micros() | PING_OPUS_DECODER).to_le_bytes();
    let repeat = (s.elapsed_micros() | PING_OPUS_REPEAT).to_le_bytes();
    let frame = |kind, nonce_sequence, payload| Frame { epoch: peer.epoch, kind, nonce_sequence, payload };
    rx.handle(s, peer.addr, frame(Kind::Pong, 11, &both));
    assert!(!s.peer_accepts_opus_repeat(generation));
    assert!(s.rtt_micros.load(Ordering::Acquire) > 0);
    rx.handle(s, bind(), frame(Kind::Ping, 12, &both));
    assert!(!s.peer_accepts_opus_repeat(generation));
    rx.handle(s, peer.addr, frame(Kind::Ping, 12, &decoder));
    assert!(s.peer_accepts_opus(generation));
    assert!(!s.peer_accepts_opus_repeat(generation));
    rx.handle(s, peer.addr, frame(Kind::Ping, 13, &repeat));
    assert!(!s.peer_accepts_opus_repeat(generation));
    rx.handle(s, peer.addr, frame(Kind::Ping, 14, &both));
    assert!(s.peer_accepts_opus_repeat(generation));
    rx.connect(s, peer, 20, || {});
    let next = s.audio_evidence.link_generation.load(Ordering::Acquire);
    assert_ne!(generation, next);
    assert!(!s.peer_accepts_opus_repeat(generation));
    assert!(!s.peer_accepts_opus_repeat(next));
    rx.handle(s, peer.addr, frame(Kind::Ping, 19, &both));
    rx.handle(s, peer.addr, frame(Kind::Pong, 21, &both));
    rx.handle(s, peer.addr, frame(Kind::Ping, 22, &decoder));
    assert!(s.peer_accepts_opus(next));
    assert!(!s.peer_accepts_opus_repeat(next));
    rx.handle(s, peer.addr, frame(Kind::Ping, 23, &both));
    assert!(s.peer_accepts_opus_repeat(next));
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum RepeatInterruption { None, BeforeSealProfileAba, DuringSealProfileAba, FreshPrimary, AtExpiry, DelayedOriginal, DuringSealReturnNudge }

fn funded_sender_repeats(codec_choice: SendCodec, advertised: bool, tagged: bool, interruption: RepeatInterruption) {
    use std::cell::RefCell;
    use std::collections::{BTreeMap, BTreeSet};
    const SOURCES: u32 = 64;
    const TAGGED_SOURCE: u32 = 48;
    const SLOT: Duration = Duration::from_millis(10);
    let session = paused_capture_sender();
    let s = &session.inner;
    let peer = Peer { addr: "127.0.0.1:49760".parse().unwrap(), epoch: [9; 16] };
    let mut rx = repeat_capability_receiver(s, peer);
    // The tagged case earns ordinary credit before advertising repeats and
    // publishing one real capture mark.
    let bits = PING_OPUS_DECODER | if advertised && !tagged { PING_OPUS_REPEAT } else { 0 };
    let stamp = (s.elapsed_micros() | bits).to_le_bytes();
    rx.handle(s, peer.addr, Frame { epoch: peer.epoch, kind: Kind::Ping, nonce_sequence: 11, payload: &stamp });
    s.stopped.store(false, Ordering::Release);
    let preference = SendCodecPreference { codec: codec_choice, ..Default::default() };
    session.set_send_codec_preference(preference).unwrap();
    #[cfg(feature = "audio-latency")]
    s.latency.peer_support.store(tagged, Ordering::Release);
    #[cfg(not(feature = "audio-latency"))]
    assert!(!tagged);
    let start = Instant::now();
    let now = Cell::new(start);
    let next_source = Cell::new(1u32);
    let input: [i16; codec::FRAME_SAMPLES] = std::array::from_fn(|i| {
        let phase = (i / CHANNELS) as f64 * std::f64::consts::TAU / 96.0;
        (phase.sin() * if i % CHANNELS == 0 { 3000.0 } else { 1500.0 }) as i16
    });
    #[cfg(feature = "audio-latency")]
    let capture_mark = Cell::new(None);
    let push = |sequence: u32| {
        #[cfg(feature = "audio-latency")]
        if tagged && sequence == TAGGED_SOURCE {
            let timing = CaptureTiming { time_ns: monotonic_ns(), uncertainty_ns: 0 };
            capture_mark.set(Some(timing));
            assert_eq!(session.push_capture_timed(&input, timing), input.len());
            return;
        }
        #[cfg(not(feature = "audio-latency"))]
        let _ = sequence;
        assert_eq!(session.push_capture(&input), input.len());
    };
    push(0);
    let primaries = RefCell::new(BTreeMap::<u64, (Instant, Kind, Vec<u8>)>::new());
    let copied = RefCell::new(BTreeSet::<u64>::new());
    let copy_bytes = Cell::new(0u64);
    let tagged_copies = Cell::new(0usize);
    let interrupted = Cell::new(false);
    let delayed_primary = Cell::new(None);
    let awaiting_nudge_ping = Cell::new(false);
    let saw_nudge_ping = Cell::new(false);
    let budget = RefCell::new(codec::repair_budget::RepairBudget::default());
    let ordinary_primary = |kind| {
        if kind == Kind::Lc3Audio { return Some(0); }
        #[cfg(feature = "audio-latency")]
        if kind == Kind::TaggedLc3 { return Some(latency::TAG_BYTES); }
        None
    };
    let repeat_header = |kind| {
        if kind == Kind::Lc3Repeat { return Some(0); }
        #[cfg(feature = "audio-latency")]
        if kind == Kind::TaggedLc3Repeat { return Some(latency::TAG_BYTES); }
        None
    };
    let profile_aba = || {
        session.set_send_codec_preference(SendCodecPreference { opus_signal: OpusSignal::Voice, ..preference }).unwrap();
        session.set_send_codec_preference(preference).unwrap();
    };
    transmit_with_clock_guarded(
        s, codec::PrimaryEncoder::new().unwrap(),
        |_, kind, body, _| {
            if kind == Kind::Ping && awaiting_nudge_ping.replace(false) {
                assert_eq!(body.len(), 8);
                let stamp = u64::from_le_bytes(body.try_into().unwrap());
                assert_eq!(stamp & PING_CAPABILITIES, PING_CAPABILITIES);
                saw_nudge_ping.set(true);
            }
            if let Some(header) = ordinary_primary(kind) {
                let word = u32::from_le_bytes(body[header..header + codec::HEADER].try_into().unwrap());
                let sequence = u64::from(word & codec::SEQUENCE_MASK);
                if codec_choice == SendCodec::Opus {
                    assert_eq!(&body[header..header + codec::HEADER], &codec::typed_header(sequence, true, 1, codec::PrimaryFormat::Opus, false));
                    let overhead = 28 + wire::OVERHEAD + header + codec::HEADER;
                    let cost = 28 + wire::OVERHEAD + body.len();
                    let nominal = codec::RateControl::default().rate.bitrate as usize / 800 + overhead;
                    budget.borrow_mut().sent(EvidenceTime::model(now.get()), 1, cost, 0, nominal);
                    #[cfg(feature = "audio-latency")]
                    if tagged && sequence == u64::from(TAGGED_SOURCE) {
                        assert_eq!(kind, Kind::TaggedLc3, "nominated primary must carry the capture mark");
                        let mark = latency::AudioTag::decode(&body[..header]).unwrap();
                        let captured = capture_mark.get().unwrap();
                        assert_eq!(mark.timing.time_ns, captured.time_ns - s.timing_origin);
                        assert_eq!(mark.timing.uncertainty_ns, captured.uncertainty_ns);
                        assert!(mark.frame < codec::FRAME_SAMPLES / CHANNELS);
                        assert!(budget.borrow().can_repeat(EvidenceTime::model(now.get()), cost),
                            "earned credit must cover the complete tagged datagram");
                    }
                    if interruption == RepeatInterruption::DelayedOriginal && sequence > 1
                        && !interrupted.get() && budget.borrow().can_repeat(EvidenceTime::model(now.get()), cost) {
                        interrupted.set(true);
                        delayed_primary.set(Some(sequence));
                        // The original is accepted only after this stall. The
                        // immutable pre-handoff upper bound cannot move with it.
                        now.set(now.get() + Duration::from_millis(9));
                    }
                }
                assert!(primaries.borrow_mut().insert(sequence, (now.get(), kind, body.to_vec())).is_none());
            }
            true
        },
        |_, kind, body, allowed| {
            let Some(header) = repeat_header(kind) else {
                assert_eq!(kind, Kind::ArtworkCapability);
                return true;
            };
            let word = u32::from_le_bytes(body[header..header + codec::HEADER].try_into().unwrap());
            let sequence = u64::from(word & codec::SEQUENCE_MASK);
            let originals = primaries.borrow();
            let (sent, original_kind, original) = originals.get(&sequence).unwrap();
            assert!((Duration::from_millis(3)..Duration::from_millis(8)).contains(&now.get().duration_since(*sent)));
            if codec_choice == SendCodec::Opus {
                assert!(advertised);
                assert!(allowed.is_some(), "Opus must carry a terminal receipt");
                assert_eq!(original_kind.as_lc3_repeat(), Some(kind));
                assert_eq!(body, original, "exact original marker/header/Opus bytes");
            }
            let first_interruption = codec_choice == SendCodec::Opus && interruption != RepeatInterruption::None && interruption != RepeatInterruption::DelayedOriginal && !interrupted.replace(true);
            if first_interruption && interruption == RepeatInterruption::BeforeSealProfileAba { profile_aba(); }
            if first_interruption && interruption == RepeatInterruption::FreshPrimary { push(next_source.get()); }
            if first_interruption && interruption == RepeatInterruption::AtExpiry { now.set(*sent + Duration::from_millis(8)); }
            let gates = Cell::new(0usize);
            let guarded = || {
                gates.set(gates.get() + 1);
                if first_interruption && interruption == RepeatInterruption::DuringSealProfileAba && gates.get() == 2 { profile_aba(); }
                if first_interruption && interruption == RepeatInterruption::DuringSealReturnNudge && gates.get() == 2 {
                    let scope = s.return_scope(
                        s.audio_evidence.link_generation.load(Ordering::Acquire),
                        s.capture_source.load(Ordering::Acquire),
                    );
                    let at = EvidenceTime::model(now.get());
                    let last = EvidenceTime::model(at.active - LINK_TIMEOUT);
                    s.return_path.enter(return_probe::Episode::new(scope, 0, last, at).unwrap());
                    awaiting_nudge_ping.set(true);
                }
                allowed.is_none_or(|check| check())
            };
            let accepted = s.seal_repeat_if_current(kind, body, Some(&guarded), |_| {
                assert!(!awaiting_nudge_ping.get(), "the pending return Ping has priority over a copy");
                if codec_choice == SendCodec::Opus {
                    let cost = 28 + wire::OVERHEAD + body.len();
                    assert!(budget.borrow_mut().spend_repeat(EvidenceTime::model(now.get()), cost, || true));
                    assert!(copied.borrow_mut().insert(sequence), "Opus permits only first copy");
                } else { copied.borrow_mut().insert(sequence); }
                if header != 0 { tagged_copies.set(tagged_copies.get() + 1); }
                copy_bytes.set(copy_bytes.get() + (28 + wire::OVERHEAD + body.len()) as u64);
                true
            });
            if first_interruption { assert!(!accepted, "changed receipt/demand/expiry must refuse"); }
            accepted
        },
        || now.get(),
        |delay| {
            let next_capture = start + SLOT * next_source.get();
            let step = delay.max(Duration::from_micros(500)).min(next_capture.saturating_duration_since(now.get()));
            now.set(now.get() + step);
            if now.get() >= next_capture {
                if next_source.get() == SOURCES { s.stopped.store(true, Ordering::Release); }
                else {
                    let sequence = next_source.get();
                    if tagged && advertised && sequence == TAGGED_SOURCE {
                        let generation = s.audio_evidence.link_generation.load(Ordering::Acquire);
                        assert!(!s.peer_accepts_opus_repeat(generation));
                        let stamp = (s.elapsed_micros() | PING_OPUS_DECODER | PING_OPUS_REPEAT).to_le_bytes();
                        rx.handle(s, peer.addr, Frame {
                            epoch: peer.epoch, kind: Kind::Ping, nonce_sequence: 12, payload: &stamp,
                        });
                        assert_eq!(s.audio_evidence.link_generation.load(Ordering::Acquire), generation);
                        assert!(s.peer_accepts_opus_repeat(generation));
                    }
                    push(sequence);
                    next_source.set(sequence + 1);
                }
            }
        }, true,
    );
    assert!(primaries.borrow().len() >= SOURCES as usize);
    if codec_choice == SendCodec::Opus && !advertised { assert!(copied.borrow().is_empty()); }
    else { assert!(!copied.borrow().is_empty(), "earned credit must exercise repeats"); }
    if tagged && advertised {
        assert!(tagged_copies.get() > 0);
        assert!(copied.borrow().contains(&u64::from(TAGGED_SOURCE)),
            "the nominated tagged source must have its own exact repeat");
    }
    if interruption != RepeatInterruption::None { assert!(interrupted.get()); }
    if interruption == RepeatInterruption::DuringSealReturnNudge {
        assert!(saw_nudge_ping.get());
    }
    if interruption == RepeatInterruption::DelayedOriginal {
        assert!(!copied.borrow().contains(&delayed_primary.get().unwrap()), "9ms original handoff cannot reopen a repeat window");
    }
    assert_eq!(s.audio_evidence.repeat_wire_bytes.load(Ordering::Acquire), copy_bytes.get());
    eprintln!("opus-repeat sender codec={codec_choice:?} advertised={advertised} tagged={tagged} interruption={interruption:?} primaries={} copies={} repeat_wire_bytes={}",primaries.borrow().len(),copied.borrow().len(),copy_bytes.get());
}

#[test]
fn funded_current_opus_repeat_matches_original_and_decoder_only_peer_gets_none() {
    funded_sender_repeats(SendCodec::Opus, true, false, RepeatInterruption::None);
    funded_sender_repeats(SendCodec::Opus, false, false, RepeatInterruption::None);
    funded_sender_repeats(SendCodec::Lc3, false, false, RepeatInterruption::None);
}
#[cfg(feature = "audio-latency")]
#[test]
fn funded_tagged_opus_repeat_keeps_the_original_marker_bytes() {
    funded_sender_repeats(SendCodec::Opus, true, true, RepeatInterruption::None);
}
#[test]
fn opus_optional_handoff_rechecks_profile_aba_fresh_source_and_expiry() {
    for interruption in [RepeatInterruption::BeforeSealProfileAba, RepeatInterruption::DuringSealProfileAba, RepeatInterruption::FreshPrimary, RepeatInterruption::AtExpiry, RepeatInterruption::DelayedOriginal, RepeatInterruption::DuringSealReturnNudge] {
        funded_sender_repeats(SendCodec::Opus, true, false, interruption);
    }
}

#[test]
fn opus_first_only_and_suspend_age_bound_preserve_funded_lc3_second_copy() {
    use codec::repair_repeat::{OpusPermit, PendingRepeat, Scope};
    use evidence_time::Stamp;
    let session = paused_capture_sender();
    let s = &session.inner;
    let start = Instant::now();
    let now = start + Duration::from_millis(770);
    let ms = Duration::from_millis;
    let scope = Scope { peer: Peer { addr: bind(), epoch: [3; 16] }, generation: 4, source: 9 };
    let permit = OpusPermit {
        scope, input_source: 1, settings: s.repeat_settings().unwrap(),
        encoding: SentEncoding { generation: 4, source: 1, codec: SendCodec::Opus, bitrate: 96_000 },
        #[cfg(feature = "audio-latency")] native_route: 1,
        #[cfg(feature = "audio-latency")] capture_epoch: 1,
    };
    let funded = || {
        let mut b = codec::repair_budget::RepairBudget::default();
        b.feedback(start, 0, Some(ms(8)));
        for tick in 1..=75 {
            let at = start + ms(tick * 10);
            b.sent(at, 1, 254, 0, 254);
            if tick % 25 == 0 { b.feedback(at, if tick == 75 { 300 } else { 0 }, Some(ms(8))); }
        }
        b.sent(now, 2, 132, 0, 140);
        b
    };
    for opus in [false, true] {
        let mut b = funded();
        let mut pending = PendingRepeat::default();
        if opus { pending.arm_opus(permit, now, now, Kind::Lc3Audio, &[7; 56], 132, &b); }
        else { pending.arm(scope, now, Kind::Lc3Audio, &[7; 56], 132, &b); }
        assert!(!pending.send_due_with_permit(now + ms(2), scope, false, &mut b, || now + ms(2), |_, _, _| unreachable!()));
        assert!(pending.send_due_with_permit(now + ms(3), scope, false, &mut b, || now + ms(3), |_, body, proof| {
            assert_eq!(body, &[7; 56]);
            assert_eq!(proof.is_some(), opus);
            if let Some(proof) = proof {
                assert!(proof.timely(EvidenceTime::model(now + ms(3))));
                assert!(!proof.timely(EvidenceTime::model(now + ms(8))));
                let suspended = EvidenceTime::model(now + ms(3)).with_age(Stamp::from_ns(proof.sent_age.ns() + 8_000_000).unwrap());
                assert!(!proof.timely(suspended));
                assert!(!proof.timely(EvidenceTime { age: None, ..suspended }));
                assert!(!proof.timely(suspended.with_age(Stamp::from_ns(proof.sent_age.ns() - 1).unwrap())));
            }
            true
        }));
        assert!(b.can_repeat_again(now + ms(3), 132), "real budget could pay a second copy");
        assert_eq!(pending.send_due_with_permit(now + ms(5), scope, false, &mut b, || now + ms(5), |_, _, proof| { assert!(proof.is_none()); true }), !opus);
    }
    let mut b = funded();
    let mut pending = PendingRepeat::default();
    let sent = EvidenceTime::model(now);
    pending.arm_opus(permit, EvidenceTime { age: None, ..sent }, sent, Kind::Lc3Audio, &[7; 56], 132, &b);
    assert_eq!(pending.wait_time(now), Duration::MAX);
    pending.arm_opus(permit, sent, sent, Kind::Lc3Audio, &[7; 56], 132, &b);
    let suspended = EvidenceTime::model(now + ms(3)).with_age(Stamp::from_ns(sent.age.unwrap().ns() + 8_000_000).unwrap());
    assert!(!pending.send_due_with_permit(suspended, scope, false, &mut b, || now + ms(3), |_, _, _| unreachable!()));
    assert_eq!(pending.take_deadline_expired(), 1);
    assert!(b.can_repeat(now + ms(3), 132), "refused age never spends credit");
}

#[test]
fn linear_codecs_negotiate_before_transmission_and_reach_playback() {
    for (codec, bps) in [(SendCodec::Pcm16, 1_536_000), (SendCodec::Flac, 0), (SendCodec::Ldac,990_000)] {
        let preference = SendCodecPreference { codec, ..Default::default() };
        let (_, legacy) = first_packet(Some(preference), true);
        assert_eq!(legacy.tx_audio_encoding.unwrap().0, SendCodec::Lc3);
        let key = PairingKey::generate().unwrap();
        let tx = Session::start(Config { bind: bind(), mode: Mode::Host, key: key.clone() }).unwrap();
        let rx = Session::start(Config { bind: bind(), mode: Mode::Join(tx.local_addr()), key }).unwrap();
        tx.set_send_codec_preference(preference).unwrap();
        assert!(wait_until(Duration::from_secs(2), || {
            tx.inner.peer_accepts_linear(tx.inner.audio_evidence.link_generation.load(Ordering::Acquire))
        }));
        assert!(transfer_audio(&tx, &rx));
        let (sent,rate) = tx.stats().tx_audio_encoding.unwrap();
        let received = rx.stats().rx_audio_encoding.unwrap();
        assert_eq!((sent, received.codec, received.channels), (codec,codec,2));
        if codec == SendCodec::Flac {
            assert!((1..=1_536_000).contains(&rate));
            assert!((1..=1_536_000).contains(&received.bitrate_bps.unwrap()));
        } else {
            assert_eq!((rate,received.bitrate_bps),(bps,Some(bps)));
        }
    }
}

#[test]
fn high_opus_rates_reach_the_encoder_and_peer() {
    for kbps in [192,256,320,512] {
        let profile = SendCodecPreference {codec:SendCodec::Opus,opus_bitrate_kbps:kbps,opus_channels:SendChannels::Stereo, ..Default::default()};
        assert_eq!(SendCodecPreference::from_packed(profile.pack()).unwrap(),profile);
        let (packet,status) = first_packet(Some(profile),true);
        assert_eq!(status.tx_audio_encoding,Some((SendCodec::Opus,u32::from(kbps)*1000)));
        assert!(packet.len() > codec::HEADER+200);
        let key = PairingKey::generate().unwrap();
        let tx = Session::start(Config { bind: bind(), mode: Mode::Host, key: key.clone() }).unwrap();
        let rx = Session::start(Config { bind: bind(), mode: Mode::Join(tx.local_addr()), key }).unwrap();
        tx.set_send_codec_preference(profile).unwrap();
        assert!(wait_until(Duration::from_secs(2), || {
            tx.inner.peer_accepts_opus(tx.inner.audio_evidence.link_generation.load(Ordering::Acquire))
        }));
        assert!(transfer_audio(&tx,&rx));
        assert_eq!(rx.stats().rx_audio_encoding.unwrap().codec,SendCodec::Opus);
    }
}
