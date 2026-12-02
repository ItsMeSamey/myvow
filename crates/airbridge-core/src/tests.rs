mod return_probe_edges;
pub(crate) mod primary_return_blackout;
mod send_codec;
mod audio_accounting;
mod opus_repeat_wire;
mod audio_repair_flow;
mod capture_interval;

use super::*;

fn bind() -> SocketAddr {
    "127.0.0.1:0".parse().unwrap()
}

fn wait_until(timeout: Duration, ready: impl Fn() -> bool) -> bool {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if ready() {
            return true;
        }
        thread::sleep(Duration::from_micros(100));
    }
    false
}

#[test]
fn audio_worker_observes_committed_peer_and_pcm_during_peer_publication() {
    use std::sync::mpsc;

    let session = paused_capture_sender();
    let s = &session.inner;
    s.stopped.store(false, Ordering::Release);
    s.connected.store(false, Ordering::Release);
    let timeout = Duration::from_secs(5);
    let first = Peer { addr: bind(), epoch: [1; 16] };
    let migrated = Peer { addr: "127.0.0.1:2".parse().unwrap(), ..first };

    for (peer, previously_bound) in [(Some(first), false), (Some(migrated), true), (None, true)] {
        s.playback.discard(usize::MAX);
        assert_eq!(s.playback.push(&[1; 10 * CHANNELS]), 10 * CHANNELS);
        // Pause real publication before address.bind, after capture admission has closed.
        let encoding = s.received_encoding.lock().unwrap();
        let (announced, announce_rx) = mpsc::channel();
        let (finish, finish_rx) = mpsc::channel();
        thread::scope(|scope| {
            scope.spawn(move || {
                s.publish_peer(peer, TransitionAges::default(), || {
                    announced.send(()).unwrap();
                    finish_rx.recv_timeout(timeout).unwrap();
                });
            });
            assert!(wait_until(timeout, || !session.has_authenticated_peer()
                && s.peer.try_lock().is_err()));
            let (snapshot, snapshot_rx) = mpsc::channel();
            let observed_session = &session;
            scope.spawn(move || snapshot.send(observed_session.stats().peer).unwrap());
            let (observation, observation_rx) = mpsc::channel();
            let audio_state = || (session.has_bound_peer(), session.queued_playback_frames());
            scope.spawn(move || observation.send(audio_state()).unwrap());
            let before_bind = observation_rx.recv_timeout(timeout);
            drop(encoding);
            announce_rx.recv_timeout(timeout).unwrap();
            let (observation, observation_rx) = mpsc::channel();
            scope.spawn(move || observation.send(audio_state()).unwrap());
            let during_announcement = observation_rx.recv_timeout(timeout);
            assert_eq!(snapshot_rx.try_recv(), Err(mpsc::TryRecvError::Empty));
            finish.send(()).unwrap();
            assert_eq!(snapshot_rx.recv_timeout(timeout).unwrap(), peer.map(|p| p.addr));
            assert_eq!(before_bind, Ok((previously_bound, 10)));
            assert_eq!(during_announcement, Ok((previously_bound, 10)));
        });
        assert_eq!(session.has_bound_peer(), peer.is_some());
        assert_eq!(session.queued_playback_frames(), session.stats().queued_frames);
    }
    s.set_peer(Some(first));
    s.stopped.store(true, Ordering::Release);
    assert!(!session.has_bound_peer());
}

#[test]
fn unbound_retirement_loses_to_a_binding_published_after_the_stats_sample() {
    let session = paused_capture_sender();
    let shared = &session.inner;
    shared.stopped.store(false, Ordering::Release);
    let peer = Peer { addr: bind(), epoch: [6; 16] };
    shared.set_peer(Some(peer));
    shared.set_peer(None);
    assert!(session.stats().peer.is_none());
    // Authenticated publication holds the same lock at its final handoff.
    shared.publish_peer(Some(peer), TransitionAges::default(), || {
        assert_eq!(session.try_retire_if_unbound(), None);
    });
    assert_eq!(
        session.try_retire_if_unbound(),
        Some(UnboundRetirement::Bound(peer.addr))
    );
    assert!(session.has_bound_peer());
    assert!(!shared.stopped.load(Ordering::Acquire));
}

#[test]
fn soft_timeout_retirement_keeps_the_same_handle_after_rebinding() {
    let session = paused_capture_sender();
    let shared = &session.inner;
    shared.stopped.store(false, Ordering::Release);
    let peer = Peer {
        addr: bind(),
        epoch: [6; 16],
    };
    shared.set_peer(Some(peer));
    shared.set_peer(None);

    assert_eq!(
        session.try_soft_timeout_state(),
        Some(SoftTimeoutState::Expired)
    );
    shared.publish_peer(Some(peer), TransitionAges::default(), || {
        assert_eq!(session.try_retire_expired_transport(), None);
    });
    let generation = shared
        .audio_evidence
        .link_generation
        .load(Ordering::Acquire);
    assert_eq!(
        session.try_retire_expired_transport(),
        Some(SoftTimeoutState::Keep)
    );
    assert_eq!(session.stats().peer, Some(peer.addr));
    assert!(session.has_bound_peer());
    assert_eq!(
        shared
            .audio_evidence
            .link_generation
            .load(Ordering::Acquire),
        generation
    );
}

#[test]
fn soft_timeout_retirement_respects_retry_evidence_and_fences_late_binding() {
    let session = paused_capture_sender();
    let shared = &session.inner;
    shared.stopped.store(false, Ordering::Release);
    let peer = Peer {
        addr: bind(),
        epoch: [6; 16],
    };
    shared.set_peer(Some(peer));
    shared.set_peer(None);

    assert_eq!(
        session.try_soft_timeout_state(),
        Some(SoftTimeoutState::Expired)
    );
    shared.peer.lock().unwrap().pending_retry_until_us = u64::MAX;
    assert_eq!(
        session.try_retire_expired_transport(),
        Some(SoftTimeoutState::Keep)
    );
    {
        let mut address = shared.peer.lock().unwrap();
        address.pending_retry_until_us = 0;
        address.same_socket_retry_until_us = u64::MAX;
    }
    assert_eq!(
        session.try_retire_expired_transport(),
        Some(SoftTimeoutState::Keep)
    );
    shared.peer.lock().unwrap().same_socket_retry_until_us = 0;

    let generation = shared
        .audio_evidence
        .link_generation
        .load(Ordering::Acquire);
    assert_eq!(
        session.try_retire_expired_transport(),
        Some(SoftTimeoutState::Expired)
    );
    shared.publish_peer(Some(peer), TransitionAges::default(), || {
        panic!("retired transport announced a binding")
    });
    assert!(!session.has_bound_peer());
    assert!(shared.stopped.load(Ordering::Acquire));
    assert_eq!(session.stats().peer, None);
    assert_eq!(
        shared
            .audio_evidence
            .link_generation
            .load(Ordering::Acquire),
        generation
    );
}

#[test]
fn accepted_goodbye_wins_while_the_old_peer_address_is_still_present() {
    let session = paused_capture_sender();
    let shared = &session.inner;
    shared.stopped.store(false, Ordering::Release);
    let peer = Peer { addr: bind(), epoch: [8; 16] };
    shared.set_peer(Some(peer));
    // Pause between the receive handler's Goodbye marker and set_peer(None).
    shared.remote_disconnected.store(true, Ordering::Release);
    shared.stopped.store(true, Ordering::Release);
    assert_eq!(shared.current_peer(), Some(peer));
    assert_eq!(
        session.try_retire_expired_transport(),
        Some(SoftTimeoutState::RemoteDisconnected)
    );
    assert_eq!(
        session.try_retire_if_unbound(),
        Some(UnboundRetirement::RemoteDisconnected)
    );
    shared.set_peer(None);
    shared.publish_peer(Some(peer), TransitionAges::default(), || {
        panic!("closed session announced a binding")
    });
    assert_eq!(shared.current_peer(), None);
}

#[test]
fn terminal_unbound_retirement_excludes_a_late_binding_and_its_announcement() {
    for goodbye in [false, true] {
        let session = paused_capture_sender();
        let shared = &session.inner;
        shared.stopped.store(false, Ordering::Release);
        let peer = Peer { addr: bind(), epoch: [7; 16] };
        shared.set_peer(Some(peer));
        shared.set_peer(None);
        shared.peer.lock().unwrap().same_socket_retry_until_us = u64::MAX;
        assert!(session.keep_socket_after_soft_timeout());
        assert!(session.stats().peer.is_none());
        shared.remote_disconnected.store(goodbye, Ordering::Release);
        let expected = if goodbye {
            UnboundRetirement::RemoteDisconnected
        } else {
            UnboundRetirement::Retired
        };
        assert_eq!(session.try_retire_if_unbound(), Some(expected));
        // Put publication on the other side of the retirement boundary.
        let generation = shared.audio_evidence.link_generation.load(Ordering::Acquire);
        shared.publish_peer(Some(peer), TransitionAges::default(), || {
            panic!("retired session announced a binding")
        });
        assert_eq!(shared.current_peer(), None);
        assert!(!session.has_bound_peer());
        assert!(shared.stopped.load(Ordering::Acquire));
        assert_eq!(
            shared.audio_evidence.link_generation.load(Ordering::Acquire),
            generation
        );
    }
}

#[test]
fn only_a_bound_peers_own_ping_advertises_its_decoder() {
    let session = Session::start(Config {
        bind: bind(),
        mode: Mode::Host,
        key: PairingKey::generate().unwrap(),
    }).unwrap();
    session.shutdown();
    let shared = &session.inner;
    let now = Instant::now();
    let mut receiver = Receiver {
        activity: ReceiveActivity::default(),
        peer: None,
        pending: None,
        established_retry: None,
        last_seen: now,
        replay: ReplayWindow::default(),
        first_counter: 0,
        latest_bound_counter: 0,
        returns: Default::default(),
        expired_peer: None,
        feedback_counter: 0,
        opus: codec::Playback::new(codec::PrimaryDecoder::new().unwrap(), now),
        quality: quality::QualitySample::default(),
    };
    let peer = Peer { addr: "127.0.0.1:49760".parse().unwrap(), epoch: [1; 16] };
    receiver.connect(shared, peer, 10, || {});
    let generation = shared.audio_evidence.link_generation.load(Ordering::Acquire);
    let stamp = (PING_OPUS_DECODER | shared.elapsed_micros()).to_le_bytes();
    let legacy = shared.elapsed_micros().to_le_bytes();
    let frame = |kind, nonce_sequence, payload| Frame {
        epoch: peer.epoch, kind, nonce_sequence, payload,
    };
    receiver.handle(shared, peer.addr, frame(Kind::Pong, 11, &stamp));
    assert!(!shared.peer_accepts_opus(generation));
    assert!(shared.rtt_micros.load(Ordering::Relaxed) > 0);
    receiver.handle(shared, peer.addr, frame(Kind::Ping, 12, &legacy));
    receiver.handle(shared, bind(), frame(Kind::Ping, 13, &stamp));
    assert!(!shared.peer_accepts_opus(generation));
    receiver.handle(shared, peer.addr, frame(Kind::Ping, 13, &stamp));
    assert!(shared.peer_accepts_opus(generation));
    receiver.connect(shared, peer, 15, || {});
    let next = shared.audio_evidence.link_generation.load(Ordering::Acquire);
    receiver.handle(shared, peer.addr, frame(Kind::Ping, 14, &stamp));
    assert!(!shared.peer_accepts_opus(generation));
    assert!(!shared.peer_accepts_opus(next));
    receiver.handle(shared, peer.addr, frame(Kind::Ping, 16, &stamp));
    assert!(shared.peer_accepts_opus(next));
}

#[test]
fn ready_audio_precedes_busy_probes_and_control_still_gets_a_turn() {
    let session = Session::start(Config {
        bind: bind(),
        mode: Mode::Host,
        key: PairingKey::generate().unwrap(),
    })
    .unwrap();
    session.shutdown();
    let s = &session.inner;
    let peer = Peer {
        addr: "127.0.0.1:49760".parse().unwrap(),
        epoch: [1; 16],
    };
    s.set_peer(Some(peer));
    s.stopped.store(false, Ordering::Release);
    session
        .request_audio_route(AudioRoute::Receive, AudioRouteIntent::StartLive)
        .unwrap();
    let input = [900; 2 * codec::FRAME_SAMPLES];
    assert_eq!(session.push_capture(&input), input.len());

    let mut attempts = Vec::new();
    let write_budget = s.socket.write_timeout().unwrap().unwrap();
    let mut blocked = Duration::ZERO;
    transmit(
        s,
        codec::PrimaryEncoder::new().unwrap(),
        |addr, kind, _, _| {
            assert_eq!(addr, peer.addr);
            assert!(attempts.len() < 6, "the transmit turn did not reach media");
            attempts.push((kind, blocked));
            if kind == Kind::MediaSnapshot {
                s.stopped.store(true, Ordering::Release);
                thread::current().unpark();
            }
            let busy = kind == Kind::Ping;
            #[cfg(feature = "audio-latency")]
            let busy = busy || kind == Kind::ClockPing;
            if busy {
                blocked += write_budget;
            }
            !busy
        },
        |_, _, _| false,
    );

    // Busy probes consume the socket's write budget but must not charge that
    // time to primary audio already ready at the start of this worker turn.
    assert_eq!(
        attempts,
        [
            (Kind::Lc3Audio, Duration::ZERO),
            (Kind::Lc3Audio, Duration::ZERO),
            (Kind::Ping, Duration::ZERO),
            #[cfg(feature = "audio-latency")]
            (Kind::ClockPing, write_budget),
            (Kind::AudioRouteRequest, blocked),
            (Kind::MediaSnapshot, blocked),
        ]
    );
    assert_eq!(session.stats().sent_signal_packets, 2);
}

#[cfg(feature = "audio-latency")]
#[test]
fn only_an_established_quiet_checkpoint_combines_the_two_probes() {
    let session = Session::start(Config {
        bind: bind(),
        mode: Mode::Host,
        key: PairingKey::generate().unwrap(),
    })
    .unwrap();
    session.shutdown();
    let s = &session.inner;
    let span = silence_run::SilenceSpan {
        first: 10,
        end: 20,
        format: codec::PrimaryFormat::Lc3Stereo10,
        unit_bytes: 40,
    };
    let probe = |checkpoint, fail_combined| {
        let mut sent = Vec::new();
        s.send_heartbeat(bind(), checkpoint, false, None, || true, |_, kind, bytes| {
            sent.push((kind, bytes.to_vec()));
            !(fail_combined && bytes.len() == silence_run::TIMED_PING_SPAN_BYTES)
        }, s.audio_evidence.link_generation.load(Ordering::Acquire));
        sent
    };
    let check_split = |packets: &[(Kind, Vec<u8>)], checkpoint: bool| {
        let [(Kind::Ping, ping), (Kind::ClockPing, clock)] = packets else {
            panic!("expected separate heartbeat and clock packets");
        };
        assert_eq!(ping.len(), if checkpoint { silence_run::PING_SPAN_BYTES } else { 8 });
        assert_eq!(clock.len(), 8);
        if checkpoint {
            assert_eq!(&ping[8..], &span.bytes());
        }
        s.record_clock_reply(&s.clock_reply(clock));
    };

    check_split(&probe(Some(span), false), true); // cold
    check_split(&probe(None, false), false); // active
    let combined = probe(Some(span), false);
    let [(Kind::Ping, ping)] = &combined[..] else {
        panic!("a quiet checkpoint should need one packet");
    };
    assert_eq!(&ping[8..silence_run::PING_SPAN_BYTES], &span.bytes());
    assert_eq!(ping.len(), silence_run::TIMED_PING_SPAN_BYTES);
    // Replacing four datagrams with two removes precisely two IP/UDP/wire envelopes.
    for ip_udp in [28, 48] {
        let envelope = ip_udp + wire::OVERHEAD;
        let separate = envelope * 4 + silence_run::PING_SPAN_BYTES + 8 + 8 + 24;
        let joined = envelope * 2 + ping.len() + 32;
        assert_eq!(separate - joined, envelope * 2);
    }
    check_split(&probe(Some(span), false), true); // lost response
    let failed = probe(Some(span), true);
    assert_eq!(failed[0].1.len(), silence_run::TIMED_PING_SPAN_BYTES);
    check_split(&failed[1..], true); // local send failure falls back immediately
    let current = std::cell::Cell::new(true);
    let mut retired = Vec::new();
    s.send_heartbeat(bind(), Some(span), false, None, || current.get(), |_, kind, bytes| {
        retired.push((kind, bytes.to_vec()));
        !current.replace(false)
    }, s.audio_evidence.link_generation.load(Ordering::Acquire));
    assert_eq!(retired[0].1.len(), silence_run::TIMED_PING_SPAN_BYTES);
    check_split(&retired[1..], false);
    for size in [9, 25, 27, 33, 35] {
        assert_eq!(Kind::decode(Kind::Ping as u8, size), None);
    }
    for size in [9, 24, 26, 31, 33, 34] {
        assert_eq!(Kind::decode(Kind::Pong as u8, size), None);
    }
}

#[cfg(feature = "audio-latency")]
#[test]
fn capture_marks_follow_the_lc3_overlap_through_profile_changes_and_capture_pauses() {
    // The 120-frame lookahead puts a mark at capture frame 400 into the next
    // packet, at decoded frame 40. A new capture route must retire it.
    for (reset, paused_capture) in [(false, false), (true, false), (false, true)] {
        let session = Session::start(Config {
            bind: bind(),
            mode: Mode::Host,
            key: PairingKey::generate().unwrap(),
        })
        .unwrap();
        session.shutdown();
        let s = &session.inner;
        s.set_peer(Some(Peer {
            addr: bind(),
            epoch: [1; 16],
        }));
        s.stopped.store(false, Ordering::Release);
        s.latency.peer_support.store(true, Ordering::Release);
        let input = [900; codec::FRAME_SAMPLES];
        let marked_at = 400 * CHANNELS;
        let time_ns = monotonic_ns();
        let capture = CaptureTiming {
            time_ns,
            uncertainty_ns: 0,
        };
        assert_eq!(session.push_capture(&input[..marked_at]), marked_at);
        assert_eq!(
            session.push_capture_timed(&input[marked_at..], capture),
            input.len() - marked_at
        );

        let stereo = codec::PrimaryFormat::Lc3Stereo10;
        let mono = codec::PrimaryFormat::Lc3Mono10;
        let formats: &[_] = if paused_capture {
            &[stereo, stereo, stereo]
        } else {
            &[stereo, mono]
        };
        let mut headers = Vec::new();
        let mut received = Vec::new();
        let mut next_mark = None;
        transmit(
            s,
            codec::PrimaryEncoder::new().unwrap(),
            |_, kind, body, _| {
                match kind {
                    Kind::Lc3Audio | Kind::TaggedLc3 => {
                        let header = if kind == Kind::TaggedLc3 {
                            let tag =
                                latency::AudioTag::decode(&body[..latency::TAG_BYTES]).unwrap();
                            received.push((
                                headers.len(),
                                tag.frame,
                                tag.timing.time_ns + s.timing_origin,
                            ));
                            &body[latency::TAG_BYTES..]
                        } else {
                            body
                        };
                        headers.push(
                            <[u8; codec::HEADER]>::try_from(&header[..codec::HEADER]).unwrap(),
                        );
                        if headers.len() == formats.len() {
                            s.stopped.store(true, Ordering::Release);
                        }
                    }
                    Kind::Ping if headers.len() == 1 => {
                        if reset {
                            session.reset_capture_timing();
                        }
                        if paused_capture {
                            // Up to one mark every 200 ms can enter on a stable route.
                            // A delayed capture callback can supply the next valid
                            // mark before the sender finishes publishing the first.
                            thread::sleep(Duration::from_millis(201));
                            assert_eq!(session.push_capture(&input[..marked_at]), marked_at);
                            let timing = CaptureTiming {
                                time_ns: monotonic_ns(),
                                uncertainty_ns: 0,
                            };
                            assert_eq!(
                                session.push_capture_timed(&input[marked_at..], timing),
                                input.len() - marked_at
                            );
                            next_mark = Some(timing.time_ns);
                        } else {
                            Receiver::record_feedback(s, &[180, 0, 180, 0]);
                        }
                        assert_eq!(session.push_capture(&input), input.len());
                    }
                    _ => {}
                }
                true
            },
            |_, _, _| false,
        );
        assert_eq!(
            headers,
            formats
                .iter()
                .enumerate()
                .map(|(i, &f)| codec::typed_header(i as u64, true, 1, f, false))
                .collect::<Vec<_>>()
        );
        let mut expected = Vec::new();
        if !reset {
            expected.push((1, 40, time_ns));
        }
        if let Some(next) = next_mark {
            expected.push((2, 40, next));
        }
        assert_eq!(received, expected);
    }
}

#[test]
fn a_stale_rtt_does_not_lower_the_live_lc3_primary_rate() {
    for fresh_pressure in [false, true] {
        let session = Session::start(Config {
            bind: bind(),
            mode: Mode::Host,
            key: PairingKey::generate().unwrap(),
        })
        .unwrap();
        session.shutdown();
        let shared = &session.inner;
        shared.set_peer(Some(Peer {
            addr: bind(),
            epoch: [1; 16],
        }));
        shared.stopped.store(false, Ordering::Release);
        let clean_report = |rtt_us: u64, observed_ms: u64| {
            shared.rtt_micros.store(rtt_us + 1, Ordering::Relaxed);
            shared
                .rtt_observed_ms
                .store(observed_ms + 1, Ordering::Release);
            let sampled = EvidenceTime::capture();
            let lag = Duration::from_millis((shared.elapsed_micros() / 1000).saturating_sub(observed_ms));
            let stamp = sampled.age.and_then(|at| at.ns().checked_sub(lag.as_nanos() as u64)).and_then(AgeStamp::from_ns);
            shared.rtt_evidence.seed(shared.audio_evidence.link_generation.load(Ordering::Acquire), rtt_us,
                EvidenceTime { age: stamp, ..sampled });
            Receiver::record_feedback(shared, &[0, 0, 0, 0]);
        };
        let source = [900; codec::FRAME_SAMPLES];
        clean_report(5_000, shared.elapsed_micros() / 1000);
        assert_eq!(session.push_capture(&source), source.len());

        let mut rates = Vec::new();
        transmit(
            shared,
            codec::PrimaryEncoder::new().unwrap(),
            |_, kind, payload, _| {
                match kind {
                    Kind::Lc3Audio => {
                        rates.push((payload.len() - codec::HEADER) * 800);
                        if rates.len() == 2 {
                            shared.stopped.store(true, Ordering::Release);
                        }
                    }
                    Kind::Ping if rates.len() == 1 => {
                        let stats = session.stats();
                        assert_eq!(stats.tx_audio_encoding, Some((SendCodec::Lc3, 56_000)));
                        assert_eq!(stats.lc3_target_bps, Some(56_000));
                        // The ordinary transmitter has drained the baseline frame and
                        // will consume this feedback before encoding the next one.
                        let observed_ms = shared.elapsed_micros() / 1000;
                        if !fresh_pressure {
                            thread::sleep(Duration::from_millis(760));
                        }
                        clean_report(45_000, observed_ms);
                        assert_eq!(session.push_capture(&source), source.len());
                    }
                    _ => {}
                }
                true
            },
            |_, _, _| false,
        );
        assert_eq!(
            rates,
            [56_000, if fresh_pressure { 48_000 } else { 56_000 }]
        );
    }
}

#[test]
fn loss_feedback_keeps_the_sender_on_ten_millisecond_lc3_frames() {
    let session = Session::start(Config {
        bind: bind(),
        mode: Mode::Host,
        key: PairingKey::generate().unwrap(),
    })
    .unwrap();
    session.shutdown();
    let shared = &session.inner;
    let peer = Peer {
        addr: "127.0.0.1:49760".parse().unwrap(),
        epoch: [1; 16],
    };
    shared.set_peer(Some(peer));
    shared.stopped.store(false, Ordering::Release);
    shared.rtt_micros.store(12_001, Ordering::Relaxed);
    Receiver::record_feedback(shared, &[180, 0, 180, 0]);
    let input = [900; 3 * codec::FRAME_SAMPLES];
    assert_eq!(session.push_capture(&input), input.len());

    let mut headers = Vec::new();
    transmit(
        shared,
        codec::PrimaryEncoder::new().unwrap(),
        |_, kind, body, _| {
            if kind == Kind::Lc3Audio {
                headers.push(<[u8; codec::HEADER]>::try_from(&body[..codec::HEADER]).unwrap());
            } else {
                shared.stopped.store(true, Ordering::Release);
            }
            true
        },
        |_, _, _| false,
    );

    // Even after an 18% loss report every 10 ms of captured PCM was independently
    // sendable. Protection may be present and does not alter the slot timeline.
    assert_eq!(headers.len(), 3);
    for (sequence, header) in headers.into_iter().enumerate() {
        let expected = |repair| {
            codec::typed_header(
                sequence as u64,
                true,
                1,
                codec::PrimaryFormat::Lc3Mono10,
                repair,
            )
        };
        assert!(header == expected(false) || header == expected(true));
    }
}

#[cfg(feature = "audio-latency")]
#[test]
fn decoded_marker_requires_the_matching_presented_frame_and_live_route() {
    let key = PairingKey::generate().unwrap();
    let receiver = Session::start(Config {
        bind: bind(),
        mode: Mode::Host,
        key: key.clone(),
    })
    .unwrap();
    let sender = Session::start(Config {
        bind: bind(),
        mode: Mode::Join(receiver.local_addr()),
        key,
    })
    .unwrap();
    assert!(wait_until(Duration::from_secs(2), || {
        sender.inner.latency.peer_support.load(Ordering::Acquire)
            && receiver.inner.latency.peer_support.load(Ordering::Acquire)
    }));
    let mut output = [0; codec::FRAME_SAMPLES];
    let signal = std::array::from_fn::<_, { codec::FRAME_SAMPLES }, _>(|index| {
        let phase = (index / CHANNELS) as f32 * std::f32::consts::TAU / 48.0;
        (phase.sin() * 10000.0) as i16
    });
    let mut stamp = None;
    let mut cadence = Instant::now();
    for _ in 0..150 {
        let time_ns = monotonic_ns();
        sender.push_capture_timed(
            &signal,
            CaptureTiming {
                time_ns,
                uncertainty_ns: 100_000,
            },
        );
        let timing = receiver.pull_playback_timed(&mut output);
        if let Some(frame) = timing.marker_frame() {
            let device = DeviceFrameTime {
                frame_offset: frame,
                time_ns: monotonic_ns(),
                uncertainty_ns: 100_000,
            };
            assert!(receiver
                .presentation_latency(
                    timing,
                    DeviceFrameTime {
                        frame_offset: frame + 1,
                        ..device
                    }
                )
                .is_none());
            if let Some(bounds) = receiver.presentation_latency(timing, device) {
                assert!(bounds.lower_ns <= bounds.upper_ns && bounds.upper_ns > 0);
                assert_eq!(receiver.latest_presentation_latency(), Some(bounds));
                stamp = Some((timing, device, bounds));
                break;
            }
        }
        cadence += Duration::from_millis(10);
        thread::sleep(cadence.saturating_duration_since(Instant::now()));
    }
    let (timing, device, bounds) =
        stamp.expect("real encoded sample did not reach the mock device");
    assert!(sender.presentation_latency(timing, device).is_none());
    assert!(wait_until(Duration::from_secs(1), || {
        sender.latest_peer_presentation_latency() == Some(bounds)
    }));
    assert!(sender.latest_presentation_latency().is_none());
    assert!(receiver.latest_peer_presentation_latency().is_none());
    sender.reset_capture_timing();
    assert!(sender.latest_peer_presentation_latency().is_none());
    receiver.reset_playback();
    assert!(receiver.latest_presentation_latency().is_none());
    assert!(receiver.presentation_latency(timing, device).is_none());
}

#[cfg(feature = "audio-latency")]
#[test]
fn presentation_return_rejects_a_binding_changed_after_measurement_qualification() {
    for rebind in [false, true] {
        let session = workerless_session();
        let s = &session.inner;
        s.connected.store(true, Ordering::Release);
        let binding = s.audio_evidence.link_generation.load(Ordering::Acquire);
        let route = s.playout.recovery_epoch();
        let epoch = s.latency.epoch.load(Ordering::Acquire);
        // Seed a consistent zero-offset exchange immediately before the source;
        // these are synthetic clock operands, not a scheduling deadline.
        let at = s.timing_now().saturating_sub(3);
        assert!(s.latency.begin_exchange(epoch, at));
        s.latency.record_exchange([at, at + 1, at + 2, at + 3]);
        assert!(s.latency.peer_support.load(Ordering::Acquire));
        let tag = latency::ReceivedAudioTag::new(
            latency::AudioTag {
                // Keep this test independent of initial FIR boundary support.
                frame: PLAYOUT_TARGET_FRAMES / 2,
                timing: CaptureTiming { time_ns: at + 3, uncertainty_ns: 1 },
            },
            s.latency.presentation_admission(binding),
        );
        assert!(tag.commitment.is_some());
        let pcm = [7_100; PLAYOUT_TARGET_FRAMES * CHANNELS];
        assert_eq!(s.enqueue_playback_with(route, &pcm, 0, |cursor, written| {
            assert!(s.latency.playback.store_decoded(
                cursor, written, pcm.len(), Some(tag), epoch, route,
            ).is_some());
        }), pcm.len());
        let timing = session.pull_playback_timed(&mut [0; PLAYOUT_TARGET_FRAMES * CHANNELS]);
        assert_eq!(timing.samples, pcm.len());
        let device = DeviceFrameTime {
            frame_offset: timing.marker_frame().expect("actual rendered source marker"),
            time_ns: monotonic_ns(),
            uncertainty_ns: 1,
        };
        let called = std::cell::Cell::new(false);
        let result = session.presentation_latency_before_return(timing, device, || {
            called.set(true);
            assert!(session.latest_presentation_latency().is_some(),
                "the callback must follow successful measurement qualification");
            if rebind {
                s.latency.bind_feedback_link(binding + 1, s.timing_now(), false);
            }
        });
        assert!(called.get());
        assert_eq!(s.playout.recovery_epoch(), route);
        assert_eq!(s.latency.epoch.load(Ordering::Acquire), epoch);
        if rebind {
            assert!(result.is_none());
            assert!(session.latest_presentation_latency().is_none());
            assert!(session.presentation_latency(timing, device).is_none());
        } else {
            let bounds = result.expect("unchanged binding returns its qualified reading");
            assert_eq!(session.latest_presentation_latency(), Some(bounds));
        }
    }
}

#[test]
fn audio_callback_contention_is_distinct_from_queue_starvation() {
    let session = workerless_session();
    let s = &session.inner;
    let _capture = s.capture_writing.lock().unwrap();
    let _playback = CallbackGuard::acquire(&s.playback_reading).unwrap();
    let input = [900; 120 * CHANNELS];
    let mut output = [900; 240 * CHANNELS];

    assert_eq!(session.push_capture(&input), 0);
    assert_eq!(session.pull_playback(&mut output), 0);
    let disconnected = session.audio_evidence();
    assert_eq!(disconnected.capture_callback_conflict_frames, 0);
    assert_eq!(disconnected.render_callback_conflict_frames, 0);

    s.connected.store(true, Ordering::Release);
    output.fill(900);
    assert_eq!(session.push_capture(&input), 0);
    session.discard_inactive_playback();
    assert_eq!(session.pull_playback(&mut output), 0);
    assert!(output.iter().all(|&sample| sample == 0));
    let connected = session.audio_evidence();
    assert_eq!(connected.capture_callback_conflict_frames, 120);
    assert_eq!(connected.render_callback_conflict_frames, 240);
    assert_eq!(connected.render_starved_frames, 0);
    assert_eq!(connected.render_priming_frames, 0);
    assert_eq!(session.stats().dropped_capture_frames, 0);
    assert_eq!(session.stats().playback_underruns, 0);
}

#[test]
fn first_dry_callback_releases_the_last_audible_frame_once() {
    let session = Session::start(Config {
        bind: bind(),
        mode: Mode::Host,
        key: PairingKey::generate().unwrap(),
    })
    .unwrap();
    session.shutdown();
    let s = &session.inner;
    s.stopped.store(false, Ordering::Release);
    s.connected.store(true, Ordering::Release);
    for gain in [100, 200] {
        session.set_playback_gain_percent(gain);
        for requested in [1, 7, 24, 31, 192] {
            session.reset_playback();
            let input = [3_000, -6_000].repeat(PLAYOUT_TARGET_FRAMES);
            assert_eq!(s.enqueue_playback(&input), input.len());
            let mut real = vec![0; input.len()];
            assert_eq!(session.pull_playback(&mut real), input.len());
            assert_eq!(session.pull_playback(&mut []), 0);
            let before = session.audio_evidence();
            let mut dry = vec![555; requested * CHANNELS];
            assert_eq!(session.pull_playback(&mut dry), 0);
            let after = session.audio_evidence();
            assert_eq!(after.render_pcm_frames, before.render_pcm_frames);
            assert_eq!(
                after.render_starved_frames - before.render_starved_frames,
                requested as u64
            );
            let last = &real[real.len() - CHANNELS..];
            let n = requested.min(24) as i32;
            for (index, frame) in dry.chunks_exact(CHANNELS).enumerate() {
                let remaining = (n - index as i32 - 1).max(0);
                let weight = remaining * remaining * (3 * n - 2 * remaining);
                for channel in 0..CHANNELS {
                    assert_eq!(
                        i32::from(frame[channel]),
                        i32::from(last[channel]) * weight / n.pow(3)
                    );
                }
            }
            dry.fill(555);
            assert_eq!(session.pull_playback(&mut dry), 0);
            assert!(dry.iter().all(|sample| *sample == 0));
        }
    }
    s.stopped.store(true, Ordering::Release);
}

#[test]
fn dry_callback_never_restarts_a_silenced_endpoint() {
    assert_dry_callback_does_not_restart_endpoint(false);
}

#[test]
fn dry_callback_never_restarts_a_silenced_endpoint_with_native_owner() {
    assert_dry_callback_does_not_restart_endpoint(true);
}

fn assert_dry_callback_does_not_restart_endpoint(native_owner: bool) {
    #[derive(Debug)]
    enum Silence {
        Disabled,
        Stopped,
        Disconnected,
        NewRoute,
        CallbackConflict,
    }
    use Silence::*;
    let session = Session::start(Config {
        bind: bind(),
        mode: Mode::Host,
        key: PairingKey::generate().unwrap(),
    })
    .unwrap();
    session.shutdown();
    let s = &session.inner;
    let _owner = native_owner.then(|| {
        session.enable_same_socket_continuation();
        let owner = session.prepare_playback_owner().unwrap();
        owner.activate();
        owner
    });
    let input = [12_000, -6_000].repeat(PLAYOUT_TARGET_FRAMES);
    let mut output = vec![0; input.len()];
    for reason in [Disabled, Stopped, Disconnected, NewRoute, CallbackConflict] {
        session.reset_playback();
        s.connected.store(true, Ordering::Release);
        s.stopped.store(false, Ordering::Release);
        assert_eq!(s.enqueue_playback(&input), input.len());
        assert_eq!(session.pull_playback(&mut output), input.len());
        assert_eq!(output, input);
        match reason {
            Disabled => session.discard_inactive_playback(),
            Stopped => s.stopped.store(true, Ordering::Release),
            Disconnected => s.set_peer(None),
            NewRoute => session.reset_playback(),
            CallbackConflict => {
                let generation = s.playout.device_generation();
                let _guard = CallbackGuard::acquire_playback(s).unwrap();
                assert_eq!(session.pull_playback(&mut output), 0);
                assert!(output.iter().all(|sample| *sample == 0));
                // Complete the already-running full callback after the conflict.
                let mut in_flight = input.clone();
                s.playout.finish_device_buffer(
                    &mut in_flight,
                    &playout::Rendered {
                        samples: input.len(),
                        ..Default::default()
                    },
                    generation,
                );
            }
        }
        output.fill(555);
        assert_eq!(session.pull_playback(&mut output), 0);
        assert!(output.iter().all(|sample| *sample == 0), "{reason:?}");
    }
    s.stopped.store(true, Ordering::Release);
}

#[test]
fn render_evidence_separates_initial_priming_and_starvation() {
    let session = Session::start(Config {
        bind: bind(),
        mode: Mode::Host,
        key: PairingKey::generate().unwrap(),
    })
    .unwrap();
    session.shutdown();
    let mut output = [1; 120 * CHANNELS];
    assert_eq!(session.pull_playback(&mut output), 0);
    assert_eq!(session.audio_evidence().render_priming_frames, 0);

    session.inner.connected.store(true, Ordering::Release);
    assert_eq!(session.pull_playback(&mut output), 0);
    assert!(output.iter().all(|&sample| sample == 0));
    assert_eq!(session.audio_evidence().render_priming_frames, 120);

    let fill = [900; codec::MAX_SAMPLES];
    assert_eq!(session.inner.enqueue_playback(&fill), fill.len());
    session.discard_inactive_playback();
    assert_eq!(session.audio_evidence().render_pcm_frames, 0);
    assert!(session.stats().queued_frames < fill.len() / CHANNELS);
    assert_eq!(session.pull_playback(&mut output), output.len());
    assert!(output.iter().any(|&sample| sample != 0));

    session.inner.playback.discard(usize::MAX);
    assert_eq!(session.pull_playback(&mut output), 0);
    assert_eq!(session.pull_playback(&mut output), 0);
    let evidence = session.audio_evidence();
    assert_eq!(session.stats().playback_underruns, 1);
    assert_eq!(evidence.render_pcm_frames, 120);
    assert_eq!(evidence.render_starved_frames, 240);
    assert_eq!(evidence.render_priming_frames, 120);

    session.reset_playback();
    assert_eq!(session.pull_playback(&mut output), 0);
    let evidence = session.audio_evidence();
    assert_eq!(evidence.render_starved_frames, 240);
    assert_eq!(evidence.render_priming_frames, 240);
}

#[cfg(all(feature = "audio-latency", feature = "receive-burst-diagnostics"))]
#[test]
fn output_shortfall_distinguishes_priming_silence_and_variable_callbacks() {
    let session = Session::start(Config {
        bind: bind(),
        mode: Mode::Host,
        key: PairingKey::generate().unwrap(),
    })
    .unwrap();
    session.shutdown();
    let s = &session.inner;
    let mut small = [1; 192 * CHANNELS];
    let mut large = [1; 960 * CHANNELS];
    assert_eq!(
        session.pull_playback_timed_for_output(&mut small, 4).1,
        None
    );

    s.audio_evidence.link_generation.store(5, Ordering::Release);
    s.stopped.store(false, Ordering::Release);
    s.connected.store(true, Ordering::Release);
    assert_eq!(
        session.pull_playback_timed_for_output(&mut small, 4).1,
        None
    );
    assert!(small.iter().all(|&sample| sample == 0));
    assert_eq!(
        s.enqueue_playback(&[0; codec::MAX_SAMPLES]),
        codec::MAX_SAMPLES
    );

    let (timing, shortfall) = session.pull_playback_timed_for_output(&mut small, 4);
    assert_eq!(timing.samples, small.len());
    assert_eq!(shortfall, None);
    assert!(small.iter().all(|&sample| sample == 0));

    let (timing, shortfall) = session.pull_playback_timed_for_output(&mut large, 4);
    let partial = shortfall.unwrap();
    assert_eq!(partial.requested_frames, 960);
    assert_eq!(partial.furnished_frames as usize, timing.samples / CHANNELS);
    assert!(0 < partial.furnished_frames && partial.furnished_frames < 960);
    assert_eq!(Some(partial.scope), session.output_shortfall_scope());

    let peer_change = s.output_shortfall_fence.change();
    let route_reset = s.output_shortfall_fence.change();
    // A real reset raises the floor before publishing its remaining state.
    // An overlapping callback can undersupply without a trustworthy scope.
    let before = session.audio_evidence().render_starved_frames;
    s.playback_floor
        .store(s.playback.write_cursor(), Ordering::Release);
    assert_eq!(
        session.pull_playback_timed_for_output(&mut small, 4).1,
        None
    );
    assert_eq!(session.audio_evidence().render_starved_frames - before, 192);
    drop(route_reset);
    assert_eq!(session.output_shortfall_scope(), None);
    drop(peer_change);
    assert_ne!(Some(partial.scope), session.output_shortfall_scope());

    s.playback.discard(usize::MAX);
    for _ in 0..2 {
        let (_, shortfall) = session.pull_playback_timed_for_output(&mut small, 4);
        let shortfall = shortfall.unwrap();
        assert_eq!(shortfall.requested_frames, 192);
        assert_eq!(shortfall.furnished_frames, 0);
    }
    let guard = CallbackGuard::acquire(&s.playback_reading).unwrap();
    assert_eq!(
        session.pull_playback_timed_for_output(&mut small, 4).1,
        None
    );
    drop(guard);
    session.reset_playback();
    assert_ne!(Some(partial.scope), session.output_shortfall_scope());
    assert_eq!(
        session.pull_playback_timed_for_output(&mut small, 4).1,
        None
    );
    s.stopped.store(true, Ordering::Release);
    assert_eq!(session.output_shortfall_scope(), None);
}

#[test]
fn output_reset_covers_pcm_waiting_to_publish_its_cursor() {
    let session = Session::start(Config {
        bind: bind(),
        mode: Mode::Host,
        key: PairingKey::generate().unwrap(),
    })
    .unwrap();
    session.shutdown();
    let s = &session.inner;
    s.connected.store(true, Ordering::Release);
    let old_epoch = s.playout.recovery_epoch();
    let old_pcm = [11_900; PLAYOUT_TARGET_FRAMES * CHANNELS];
    let (copied, copied_rx) = std::sync::mpsc::channel();
    let (publish, publish_rx) = std::sync::mpsc::channel();
    let (reset_ready, reset_ready_rx) = std::sync::mpsc::channel();
    let (render_done, render_done_rx) = std::sync::mpsc::channel();
    let timeout = Duration::from_secs(5);

    thread::scope(|scope| {
        let producer = scope.spawn(move || {
            s.enqueue_playback_with(old_epoch, &old_pcm, 84, |cursor, written| {
                copied.send((cursor, written)).unwrap();
                publish_rx.recv_timeout(timeout).unwrap();
            })
        });
        assert_eq!(copied_rx.recv_timeout(timeout), Ok((0, old_pcm.len())));
        assert_eq!(s.playback.write_cursor(), 0);

        let reset = scope.spawn(|| {
            let blocked = matches!(
                s.playback_publication.try_lock(),
                Err(std::sync::TryLockError::WouldBlock)
            );
            reset_ready.send(blocked).unwrap();
            session.reset_playback();
        });
        assert_eq!(reset_ready_rx.recv_timeout(timeout), Ok(true));

        scope.spawn(|| {
            let mut output = [1; 192 * CHANNELS];
            let count = session.pull_playback(&mut output);
            render_done.send((count, output)).unwrap();
        });
        let rendered_during_write = render_done_rx.recv_timeout(timeout);
        publish.send(()).unwrap();
        assert_eq!(rendered_during_write, Ok((0, [0; 192 * CHANNELS])));
        assert_eq!(producer.join().unwrap(), old_pcm.len());
        reset.join().unwrap();
    });

    assert_eq!(s.playback_floor.load(Ordering::Acquire), old_pcm.len());
    assert_ne!(s.playout.recovery_epoch(), old_epoch);
    assert_eq!(s.playout.recovery_frames(), 0);
    let mut output = [1; 192 * CHANNELS];
    assert_eq!(session.pull_playback(&mut output), 0);
    assert_eq!(output, [0; 192 * CHANNELS]);

    let new_pcm = [8_100; PLAYOUT_TARGET_FRAMES * CHANNELS];
    assert_eq!(s.enqueue_playback(&new_pcm), new_pcm.len());
    assert_eq!(session.pull_playback(&mut output), output.len());
    assert_eq!(output, [8_100; 192 * CHANNELS]);
    assert_eq!(session.stats().dropped_playback_frames, 0);
}

#[test]
fn output_reset_rejects_an_old_decode_without_its_cursor_marker_or_recovery() {
    let session = Session::start(Config {
        bind: bind(),
        mode: Mode::Host,
        key: PairingKey::generate().unwrap(),
    })
    .unwrap();
    session.shutdown();
    let s = &session.inner;
    s.connected.store(true, Ordering::Release);
    let old_epoch = s.playout.recovery_epoch();

    session.reset_playback();
    let pcm = [8_100; PLAYOUT_TARGET_FRAMES * CHANNELS];
    assert_eq!(
        s.enqueue_playback_with(old_epoch, &pcm, 84, |_, _| {
            panic!("old output must not publish a timing marker");
        }),
        0
    );
    assert_eq!(s.playback.write_cursor(), 0);
    assert_eq!(s.playout.recovery_frames(), 0);
    assert_eq!(session.stats().dropped_playback_frames, 0);

    let epoch = s.playout.recovery_epoch();
    assert_eq!(
        s.enqueue_playback_with(epoch, &pcm, 84, |cursor, written| {
            assert_eq!((cursor, written), (0, pcm.len()));
        }),
        pcm.len()
    );
    assert_eq!(s.playout.recovery_frames(), 84);
    let mut output = [0; 192 * CHANNELS];
    assert_eq!(session.pull_playback(&mut output), output.len());
    assert_eq!(output, [8_100; 192 * CHANNELS]);
}

#[cfg(feature = "audio-latency")]
#[test]
fn timing_keeps_the_rendered_tag_while_the_next_pcm_write_is_uncommitted() {
    let session = Session::start(Config {
        bind: bind(),
        mode: Mode::Host,
        key: PairingKey::generate().unwrap(),
    })
    .unwrap();
    session.shutdown();
    let s = &session.inner;
    s.connected.store(true, Ordering::Release);
    let route_epoch = s.playout.recovery_epoch();
    let epoch = s.latency.epoch.load(Ordering::Acquire);
    let commitment = s.latency.presentation_admission(
        s.audio_evidence.link_generation.load(Ordering::Acquire),
    );
    let publish = |cursor, time_ns| {
        s.latency.playback.store(latency::LocatedTag {
            cursor,
            timing: CaptureTiming {
                time_ns,
                uncertainty_ns: 1_000,
            },
            epoch,
            route_epoch,
            commitment,
        });
    };
    let old_pcm = [11_900; PLAYOUT_TARGET_FRAMES * CHANNELS];
    assert_eq!(
        s.enqueue_playback_with(route_epoch, &old_pcm, 0, |cursor, _| publish(cursor, 100)),
        old_pcm.len()
    );

    let _guard = CallbackGuard::acquire(&s.playback_reading).unwrap();
    let mut output = [0; PLAYOUT_TARGET_FRAMES * CHANNELS];
    let rendered = s
        .playout
        .render(&s.playback, &mut output, PLAYOUT_TARGET_FRAMES);
    assert_eq!(output, old_pcm);
    let new_pcm = [8_100; PLAYOUT_TARGET_FRAMES * CHANNELS];
    assert_eq!(
        s.enqueue_playback_with(route_epoch, &new_pcm, 0, |cursor, _| {
            publish(cursor, 300);
            assert_eq!(s.playback.write_cursor(), old_pcm.len());
            let (frame, tag) = session
                .playback_timing(&rendered, route_epoch)
                .marker
                .unwrap();
            assert_eq!((frame, tag.timing.time_ns), (0, 100));
        }),
        new_pcm.len()
    );
    drop(_guard);

    let (frame, tag) = session.pull_playback_timed(&mut output).marker.unwrap();
    assert_eq!((frame, tag.timing.time_ns), (0, 300));
    assert_eq!(output, new_pcm);
}

#[cfg(feature = "audio-latency")]
#[test]
fn timing_only_selects_pcm_from_the_current_output_route() {
    let session = Session::start(Config {
        bind: bind(),
        mode: Mode::Host,
        key: PairingKey::generate().unwrap(),
    })
    .unwrap();
    session.shutdown();
    let s = &session.inner;
    s.connected.store(true, Ordering::Release);
    let epoch = s.latency.epoch.load(Ordering::Acquire);
    let commitment = s.latency.presentation_admission(
        s.audio_evidence.link_generation.load(Ordering::Acquire),
    );
    let pcm = [11_900; PLAYOUT_TARGET_FRAMES * CHANNELS];
    let enqueue = |route_epoch, time_ns| {
        assert_eq!(
            s.enqueue_playback_with(route_epoch, &pcm, 0, |cursor, _| {
                s.latency.playback.store(latency::LocatedTag {
                    cursor,
                    timing: CaptureTiming {
                        time_ns,
                        uncertainty_ns: 1_000,
                    },
                    epoch,
                    route_epoch,
                    commitment,
                });
            }),
            pcm.len()
        );
    };
    let old_route = s.playout.recovery_epoch();
    enqueue(old_route, 100);
    session.reset_playback();
    let new_route = s.playout.recovery_epoch();
    assert_ne!(new_route, old_route);
    enqueue(new_route, 300);

    let mut output = [0; PLAYOUT_TARGET_FRAMES * CHANNELS];
    let timing = session.pull_playback_timed(&mut output);
    let (frame, tag) = timing.marker.unwrap();
    assert_eq!(
        (frame, tag.timing.time_ns, tag.route_epoch),
        (0, 300, new_route)
    );
    assert_eq!(output, pcm);
}

#[test]
fn playback_gain_follows_the_authenticated_session_and_leaves_capture_untouched() {
    let session = workerless_session();
    let s = &session.inner;
    let first = Peer {
        addr: ([127, 0, 0, 1], 41000).into(),
        epoch: [1; 16],
    };
    let migrated = Peer {
        addr: ([127, 0, 0, 1], 41001).into(),
        ..first
    };
    let replacement = Peer {
        epoch: [2; 16],
        ..migrated
    };
    let pcm = [8_000, -8_000].repeat(PLAYOUT_TARGET_FRAMES);
    let render = |expected: i16| {
        assert_eq!(s.enqueue_playback(&pcm), pcm.len());
        let mut output = [0; PACKET_SAMPLES];
        assert_eq!(session.pull_playback(&mut output), output.len());
        assert!(output
            .as_chunks::<2>()
            .0
            .iter()
            .all(|frame| *frame == [expected, -expected]));
    };

    session.set_playback_gain_percent(150);
    s.set_peer(Some(first));
    render(15_688);
    assert_eq!(session.push_capture(&pcm), pcm.len());
    let mut capture = vec![0; pcm.len()];
    assert_eq!(s.capture.pop(&mut capture), pcm.len());
    assert_eq!(capture, pcm);

    s.set_peer(None);
    let mut output = [1; PACKET_SAMPLES];
    assert_eq!(session.pull_playback(&mut output), 0);
    assert_eq!(output, [0; PACKET_SAMPLES]);
    s.set_peer(Some(migrated));
    render(15_688);

    s.set_peer(Some(replacement));
    session.set_playback_gain_percent(200);
    render(8_000);
    s.set_peer(Some(first));
    session.set_playback_gain_percent(200);
    render(8_000);
}

#[test]
fn wire_authenticates_header_and_rejects_mismatched_key() {
    let key = PairingKey::generate().unwrap();
    let host = Wire::new(&key, true).unwrap();
    let join = Wire::new(&key, false).unwrap();
    let stranger = Wire::new(&PairingKey::generate().unwrap(), false).unwrap();
    let mut packet = [0; MAX_FRAME];
    let original = host
        .seal(Kind::Ping, &42u64.to_le_bytes(), &mut packet)
        .unwrap()
        .to_vec();

    let mut tampered = original.clone();
    tampered[5] = Kind::Pong as u8;
    assert!(join.open(&mut tampered).is_none());
    assert!(stranger.open(&mut original.clone()).is_none());
    assert!(host.open(&mut original.clone()).is_none());
    let mut delivered = original;
    let open = join.open(&mut delivered).unwrap();
    assert_eq!(open.kind, Kind::Ping);
    assert_eq!(open.payload, &42u64.to_le_bytes());

    let mut replay = ReplayWindow::default();
    assert!(replay.accept(160));
    assert!(replay.accept(159));
    assert!(!replay.accept(159));
    assert!(!replay.accept(32));
    assert!(replay.accept(300));
    assert!(!replay.accept(160));
}

#[test]
fn audio_feedback_keeps_the_newest_report_in_each_epoch() {
    let session = Session::start(Config {
        bind: bind(),
        mode: Mode::Host,
        key: PairingKey::generate().unwrap(),
    })
    .unwrap();
    session.shutdown();
    let shared = &session.inner;
    let now = Instant::now();
    let mut receiver = Receiver {
        activity: ReceiveActivity::default(),
        peer: None,
        pending: None,
        established_retry: None,
        last_seen: now,
        replay: ReplayWindow::default(),
        first_counter: 0,
        latest_bound_counter: 0,
        returns: Default::default(),
        expired_peer: None,
        feedback_counter: 0,
        opus: codec::Playback::new(codec::PrimaryDecoder::new().unwrap(), now),
        quality: quality::QualitySample::default(),
    };
    let peer = Peer {
        addr: "127.0.0.1:49760".parse().unwrap(),
        epoch: [1; 16],
    };
    let feed = |receiver: &mut Receiver, peer: Peer, counter, loss: u16, error: u16| {
        let [loss_lo, loss_hi] = loss.to_le_bytes();
        let [error_lo, error_hi] = error.to_le_bytes();
        let mut bytes = [0; feedback_wire::SAMPLE_BYTES];
        let payload = feedback_wire::Timing::Unavailable
            .encode([loss_lo, loss_hi, error_lo, error_hi], &mut bytes);
        receiver.handle_with_ingress(
            shared,
            peer.addr,
            Frame {
                epoch: peer.epoch,
                nonce_sequence: counter,
                kind: Kind::AudioFeedback,
                payload,
            },
            now + Duration::from_millis(counter),
        );
    };

    receiver.connect(shared, peer, 10, || {});
    feed(&mut receiver, peer, 14, 70, 100);
    let rate = shared.audio_feedback.load(Ordering::Relaxed);
    let report = shared.peer_quality_report.load(Ordering::Relaxed);
    let generation = shared.audio_evidence.link_generation.load(Ordering::Acquire);
    let receipt = shared.feedback_receipt.snapshot(generation).unwrap();
    assert_eq!(receipt.report, rate);
    assert_eq!(receipt.received_ns, EvidenceTime::model(now + Duration::from_millis(14)).age.unwrap().ns());
    assert_eq!(rate as u16, 70);
    assert_eq!(evidence_time::peer_report(EvidenceTime::model(now + Duration::from_millis(20)).age, shared.peer_quality_report.load(Ordering::Relaxed)), Some(100));
    feed(&mut receiver, peer, 13, 88, 110);
    assert!(
        !receiver.replay.accept(13),
        "the transport saw the delayed frame"
    );
    assert_eq!(shared.audio_feedback.load(Ordering::Relaxed), rate);
    assert_eq!(shared.peer_quality_report.load(Ordering::Relaxed), report);
    assert_eq!(shared.feedback_receipt.snapshot(generation), Some(receipt));

    let unavailable = quality::UNAVAILABLE;
    feed(&mut receiver, peer, 12, unavailable, unavailable);
    assert_eq!(shared.peer_quality_report.load(Ordering::Relaxed), report);
    feed(&mut receiver, peer, 17, unavailable, unavailable);
    feed(&mut receiver, peer, 16, 40, 50);
    assert_eq!(evidence_time::peer_report(EvidenceTime::model(now + Duration::from_millis(20)).age, shared.peer_quality_report.load(Ordering::Relaxed)), None);
    assert_eq!(shared.audio_feedback.load(Ordering::Relaxed), rate);

    // A same-epoch reauthentication can reset the displayed quality, but not its order.
    receiver.connect(shared, peer, 11, || {});
    assert!(shared.feedback_receipt.snapshot(shared.audio_evidence.link_generation.load(Ordering::Acquire)).is_none());
    feed(&mut receiver, peer, 15, 30, 60);
    assert_eq!(evidence_time::peer_report(EvidenceTime::model(now + Duration::from_millis(20)).age, shared.peer_quality_report.load(Ordering::Relaxed)), None);
    assert_eq!(shared.audio_feedback.load(Ordering::Relaxed), rate);

    let restarted = Peer {
        epoch: [2; 16],
        ..peer
    };
    receiver.connect(shared, restarted, 1, || {});
    assert!(shared.feedback_receipt.snapshot(shared.audio_evidence.link_generation.load(Ordering::Acquire)).is_none());
    feed(&mut receiver, restarted, 2, 20, 80);
    assert_eq!(evidence_time::peer_report(EvidenceTime::model(now + Duration::from_millis(20)).age, shared.peer_quality_report.load(Ordering::Relaxed)), Some(80));
    assert_eq!(shared.audio_feedback.load(Ordering::Relaxed) as u16, 20);
    let generation=shared.audio_evidence.link_generation.load(Ordering::Acquire);
    let before=shared.feedback_receipt.snapshot(generation).unwrap();
    feed(&mut receiver,restarted,3,20,80);
    let after=shared.feedback_receipt.snapshot(generation).unwrap();
    assert_ne!(before.report,after.report);
    assert!(after.received_ns>before.received_ns);
    // The liveness handoff must carry the socket-return timestamp too.
    let mut bytes = [0; feedback_wire::SAMPLE_BYTES];
    let payload = feedback_wire::Timing::Unavailable.encode([20, 0, 80, 0], &mut bytes);
    let ingress=now+Duration::from_millis(4);
    shared.stopped.store(false,Ordering::Release);
    receiver.handle_liveness_received(shared,Some((restarted.addr,Frame {
        epoch:restarted.epoch,nonce_sequence:4,kind:Kind::AudioFeedback,payload,
    })),ingress);
    shared.stopped.store(true,Ordering::Release);
    assert_eq!(shared.feedback_receipt.snapshot(generation).unwrap().received_ns,
        EvidenceTime::model(ingress).age.unwrap().ns());
}

#[test]
fn snapshot_receipt_only_completes_the_current_binding_and_reauthentication_republishes() {
    let session = Session::start(Config {
        bind: bind(),
        mode: Mode::Host,
        key: PairingKey::generate().unwrap(),
    })
    .unwrap();
    session.shutdown();
    let shared = &session.inner;
    let now = Instant::now();
    let mut receiver = Receiver {
        activity: ReceiveActivity::default(),
        peer: None,
        pending: None,
        established_retry: None,
        last_seen: now,
        replay: ReplayWindow::default(),
        first_counter: 0,
        latest_bound_counter: 0,
        returns: Default::default(),
        expired_peer: None,
        feedback_counter: 0,
        opus: codec::Playback::new(codec::PrimaryDecoder::new().unwrap(), now),
        quality: quality::QualitySample::default(),
    };
    let peer = Peer {
        addr: bind(),
        epoch: [2; 16],
    };
    receiver.connect(shared, peer, 10, || {});
    let sent = |at| {
        let mut count = 0;
        shared.media.transmit(peer.epoch, at, |kind, _| {
            assert_eq!(kind, Kind::MediaSnapshot);
            count += 1;
            true
        });
        count
    };
    let receive = |receiver: &mut Receiver, epoch, sequence| {
        receiver.handle(
            shared,
            peer.addr,
            Frame {
                epoch,
                nonce_sequence: sequence,
                kind: Kind::MediaSnapshotReceipt,
                payload: &[0; media::SNAPSHOT_RECEIPT_BYTES],
            },
        );
    };
    assert_eq!(sent(now), 1);
    receive(&mut receiver, [1; 16], 11);
    receive(&mut receiver, peer.epoch, 9);
    assert_eq!(sent(now + Duration::from_secs(1)), 1);
    receive(&mut receiver, peer.epoch, 12);
    assert_eq!(sent(now + Duration::from_secs(30)), 0);

    // The other endpoint may have lost its rows during a one-sided interruption.
    receiver.connect(shared, peer, 20, || {});
    assert_eq!(sent(now + Duration::from_secs(31)), 1);
}

#[test]
fn liveness_queue_rechecks_duplicates_without_extending_a_stale_link() {
    // Stop both workers before injecting decoded state. No datagrams are sent:
    // Audio, Pong, Goodbye and ignored Established input are handled in memory.
    fn parked_fixture() -> (Session, Receiver, Instant) {
        let session = Session::start(Config {
            bind: bind(),
            mode: Mode::Host,
            key: PairingKey::generate().unwrap(),
        })
        .unwrap();
        session.shutdown();
        let shared = &session.inner;
        shared.stopped.store(false, Ordering::Release);
        let now = Instant::now();
        let receiver = Receiver {
            activity: ReceiveActivity::default(),
            peer: None,
            pending: None,
            established_retry: None,
            last_seen: now,
            replay: ReplayWindow::default(),
            first_counter: 0,
            latest_bound_counter: 0,
            returns: Default::default(),
            expired_peer: None,
            feedback_counter: 0,
            opus: codec::Playback::new(codec::PrimaryDecoder::new().unwrap(), now),
            quality: quality::QualitySample::default(),
        };
        (session, receiver, now)
    }

    let (session, mut receiver, now) = parked_fixture();
    let shared = &session.inner;
    let peer = Peer {
        addr: "127.0.0.1:49760".parse().unwrap(),
        epoch: [1; 16],
    };
    assert!(!session.has_authenticated_peer());
    assert!(!receiver.expiry_due(now + LINK_TIMEOUT));
    receiver.connect(shared, peer, 10, || {});
    assert!(session.has_authenticated_peer());
    assert!(!receiver.expiry_due(receiver.last_seen + LINK_TIMEOUT - Duration::from_micros(1)));
    assert!(receiver.expiry_due(receiver.last_seen + LINK_TIMEOUT));
    let generation = || {
        shared
            .audio_evidence
            .link_generation
            .load(Ordering::Acquire)
    };
    let initial_generation = generation();
    let aged_seen = now - LINK_TIMEOUT;
    let echoed = 0_u64.to_le_bytes();
    let established = [0_u8; 32];
    let frame = |kind, nonce_sequence| {
        Some((
            peer.addr,
            Frame {
                epoch: peer.epoch,
                nonce_sequence,
                kind,
                payload: if matches!(kind, Kind::Established) {
                    &established
                } else {
                    &echoed
                },
            },
        ))
    };

    receiver.last_seen = aged_seen;
    let mut reads = 0;
    receiver.check_liveness(
        shared,
        now,
        |receiver| {
            reads += 1;
            receiver.handle_liveness_read(shared, frame(Kind::Pong, 11))
        },
        || now,
    );
    assert_eq!(reads, 1);
    assert_eq!(shared.current_peer(), Some(peer));
    assert!(!receiver.expiry_due(Instant::now()));
    assert_eq!(generation(), initial_generation);

    // The old one-read path expired on this ordinary duplicate, losing the
    // already-ready fresh packet and needlessly changing link generation.
    receiver.last_seen = aged_seen;
    reads = 0;
    receiver.check_liveness(
        shared,
        now,
        |receiver| {
            reads += 1;
            receiver
                .handle_liveness_read(shared, frame(Kind::Pong, if reads == 1 { 11 } else { 12 }))
        },
        || now,
    );
    assert_eq!(reads, 2);
    assert_eq!(shared.current_peer(), Some(peer));
    assert!(!receiver.expiry_due(Instant::now()));
    assert_eq!(generation(), initial_generation);

    // The same queue check keeps ready program audio, using normal LC3 intake.
    let mut encoder = codec::PrimaryEncoder::new().unwrap();
    let plan = codec::PrimaryEncoding::new(codec::Rate::default().bitrate, 1);
    let mut encoded = [0; codec::MAX_PACKET];
    let len = encoder
        .encode(&[200; codec::FRAME_SAMPLES], plan, &mut encoded)
        .unwrap();
    let audio = [
        codec::typed_header(0, true, 1, plan.format, false).as_slice(),
        &encoded[..len],
    ]
    .concat();
    let before_audio = shared.received.load(Ordering::Relaxed);
    receiver.last_seen = aged_seen;
    reads = 0;
    receiver.check_liveness(
        shared,
        now,
        |receiver| {
            reads += 1;
            let message = if reads == 1 {
                frame(Kind::Pong, 12)
            } else {
                Some((
                    peer.addr,
                    Frame {
                        epoch: peer.epoch,
                        nonce_sequence: 13,
                        kind: Kind::Lc3Audio,
                        payload: &audio,
                    },
                ))
            };
            receiver.handle_liveness_read(shared, message)
        },
        || now,
    );
    assert_eq!(reads, 2);
    assert_eq!(shared.received.load(Ordering::Relaxed), before_audio + 1);
    assert_eq!(shared.current_peer(), Some(peer));
    assert!(!receiver.expiry_due(Instant::now()));
    assert_eq!(generation(), initial_generation);

    // A frozen clock and an endless duplicate prefix cannot preserve a link.
    receiver.last_seen = aged_seen;
    reads = 0;
    receiver.check_liveness(
        shared,
        now,
        |receiver| {
            reads += 1;
            receiver.handle_liveness_read(shared, frame(Kind::Pong, 12))
        },
        || now,
    );
    assert_eq!(reads, 16);
    assert_eq!(receiver.last_seen, aged_seen);
    assert!(shared.current_peer().is_none());
    assert!(!session.has_authenticated_peer());
    assert_eq!(generation(), initial_generation + 1);

    receiver.connect(shared, peer, 20, || {});
    let before_silence = generation();
    receiver.last_seen = aged_seen;
    reads = 0;
    receiver.check_liveness(
        shared,
        now,
        |receiver| {
            reads += 1;
            receiver.handle_liveness_read(
                shared,
                if reads == 1 {
                    frame(Kind::Pong, 20)
                } else {
                    None
                },
            )
        },
        || now,
    );
    assert_eq!(reads, 2);
    assert!(shared.current_peer().is_none());
    assert!(!shared.remote_disconnected.load(Ordering::Acquire));
    assert_eq!(generation(), before_silence + 1);

    receiver.connect(shared, peer, 30, || {});
    let before_close = generation();
    receiver.last_seen = aged_seen;
    reads = 0;
    receiver.check_liveness(
        shared,
        now,
        |receiver| {
            reads += 1;
            receiver.handle_liveness_read(
                shared,
                if reads == 1 {
                    frame(Kind::Pong, 30)
                } else {
                    Some((
                        peer.addr,
                        Frame {
                            epoch: peer.epoch,
                            nonce_sequence: 31,
                            kind: Kind::Goodbye,
                            payload: &[],
                        },
                    ))
                },
            )
        },
        || now,
    );
    assert_eq!(reads, 2);
    assert!(shared.current_peer().is_none());
    assert!(shared.remote_disconnected.load(Ordering::Acquire));
    assert!(!session.has_authenticated_peer());
    assert!(shared.stopped.load(Ordering::Acquire));
    assert!(receiver.expired_peer.is_none());
    assert_eq!(generation(), before_close + 1);

    // Goodbye is terminal for its Session. Start the independent drain cases
    // with a fresh binding and prime its replay floor through connect.
    let (session, mut receiver, now) = parked_fixture();
    let shared = &session.inner;
    assert!(!shared.remote_disconnected.load(Ordering::Acquire));
    receiver.connect(shared, peer, 40, || {});
    assert_eq!(shared.current_peer(), Some(peer));
    receiver.handle_liveness_read(shared, frame(Kind::Pong, 41));
    assert_eq!(receiver.latest_bound_counter, 41);
    let generation = || shared.audio_evidence.link_generation.load(Ordering::Acquire);
    let before_time_cap = generation();
    let aged_seen = now - LINK_TIMEOUT;
    receiver.last_seen = aged_seen;
    let elapsed = std::cell::Cell::new(Duration::ZERO);
    reads = 0;
    receiver.check_liveness(
        shared,
        now,
        |receiver| {
            reads += 1;
            elapsed.set(elapsed.get() + Duration::from_millis(2));
            receiver.handle_liveness_read(shared, frame(Kind::Pong, 41))
        },
        || now + elapsed.get(),
    );
    assert_eq!(reads, 2);
    assert_eq!(receiver.last_seen, aged_seen);
    assert!(shared.current_peer().is_none());
    assert_eq!(generation(), before_time_cap + 1);

    // Preserve expiry-before-handshake, including a same-peer handshake.
    receiver.connect(shared, peer, 50, || {});
    let before_handshake = generation();
    receiver.last_seen = aged_seen;
    reads = 0;
    receiver.check_liveness(
        shared,
        now,
        |receiver| {
            reads += 1;
            receiver.handle_liveness_read(shared, frame(Kind::Established, 51))
        },
        || now,
    );
    assert_eq!(reads, 1);
    assert!(shared.current_peer().is_none());
    assert_eq!(generation(), before_handshake + 1);

    // A shutdown between reads cannot turn into transport recovery.
    receiver.connect(shared, peer, 60, || {});
    receiver.last_seen = aged_seen;
    reads = 0;
    receiver.check_liveness(
        shared,
        now,
        |receiver| {
            reads += 1;
            if reads == 2 {
                shared.stopped.store(true, Ordering::Release);
            }
            receiver.handle_liveness_read(shared, frame(Kind::Pong, 60))
        },
        || now,
    );
    assert_eq!(reads, 2);
    assert!(shared.stopped.load(Ordering::Acquire));
    assert!(receiver.expired_peer.is_none());
    assert_eq!(receiver.last_seen, aged_seen);
}

#[test]
fn authenticates_and_transfers_lc3_in_both_directions() {
    let key = PairingKey::generate().unwrap();
    assert_eq!(
        key.to_string().parse::<PairingKey>().unwrap().to_string(),
        key.to_string()
    );
    assert!(format!("{key:?}").contains("REDACTED"));
    let host = Session::start(Config {
        bind: bind(),
        mode: Mode::Host,
        key: key.clone(),
    })
    .unwrap();
    let stranger = Session::start(Config {
        bind: bind(),
        mode: Mode::Join(host.local_addr()),
        key: PairingKey::generate().unwrap(),
    })
    .unwrap();
    let join = Session::start(Config {
        bind: bind(),
        mode: Mode::Join(host.local_addr()),
        key,
    })
    .unwrap();
    assert!(wait_until(Duration::from_secs(2), || {
        join.stats().peer == Some(host.local_addr()) && host.stats().peer == Some(join.local_addr())
    }));
    assert!(stranger.stats().peer.is_none());
    assert_eq!(stranger.push_capture(&[99; PACKET_SAMPLES]), 0);

    for (tx, rx) in [(&host, &join), (&join, &host)] {
        assert!(transfer_audio(tx, rx));
        assert_eq!(rx.stats().received_signal_packets, 2);
    }
}

#[test]
fn one_way_audio_quality_reaches_both_peers_and_expires_after_idle() {
    check_one_way_audio_quality_after_idle(false);
}

#[test]
fn compact_dense_audio_reports_real_loss_without_silence_certificates() {
    check_one_way_audio_quality_after_idle(true);
}

fn check_one_way_audio_quality_after_idle(compact: bool) {
    let key = PairingKey::generate().unwrap();
    let host = Session::start(Config {
        bind: bind(),
        mode: Mode::Host,
        key: key.clone(),
    })
    .unwrap();
    let join = Session::start(Config {
        bind: bind(),
        mode: Mode::Join(host.local_addr()),
        key,
    })
    .unwrap();
    let timeout = Duration::from_secs(2);
    assert!(wait_until(timeout, || host.stats().peer.is_some()
        && join.stats().peer.is_some()));
    let both = |expected| {
        [host.stats(), join.stats()]
            .iter()
            .all(|stats| stats.audio_error_permille == expected)
    };
    assert!(both(None));
    let mut encoder = codec::PrimaryEncoder::new().unwrap();
    let plan = codec::PrimaryEncoding::new(codec::Rate::default().bitrate, 1);
    let mut send = |sequence| {
        let mut encoded = [0; codec::MAX_PACKET];
        let len = encoder
            .encode(&[0; codec::FRAME_SAMPLES], plan, &mut encoded)
            .unwrap();
        let mut packed = [0; codec::MAX_PACKET];
        let bytes = if compact {
            let len = codec::write_plain(plan.format, false, &encoded[..len], &mut packed);
            assert_eq!(len, 1, "the fixture must send compact canonical LC3");
            &packed[..len]
        } else {
            &encoded[..len]
        };
        let payload = [
            codec::typed_header(sequence, false, 1, plan.format, false).as_slice(),
            bytes,
        ]
        .concat();
        assert!(host.inner.send(join.local_addr(), Kind::Lc3Audio, &payload));
    };
    for sequence in 0..3 {
        send(sequence);
    }
    assert!(wait_until(timeout, || both(Some(0))));
    assert_eq!(host.stats().peer_error_permille, Some(0));
    assert_eq!(join.stats().peer_error_permille, None);

    // Capture resumes at the following sequence. Only the deliberately skipped
    // packet is a real loss, even though playout filled the previous silent tail.
    for sequence in [3, 5, 6] {
        send(sequence);
    }
    // The opposite stream is clean. It must not mask the outbound losses on
    // the host, or the inbound losses on the joiner.
    assert!(transfer_audio(&join, &host));
    // Only three accepted packets and one loss belong to this slice.
    assert!(wait_until(timeout, || both(Some(250))
        && join.stats().peer_error_permille == Some(0)));
    assert_eq!(join.stats().lost_packets, 1);
    assert!(wait_until(timeout, || both(None)));
    for sequence in 7..10 {
        send(sequence);
    }
    assert!(wait_until(timeout, || both(Some(0))));
    join.disconnect();
    assert!(wait_until(timeout, || host.stats().peer.is_none() && both(None)));
}

fn transfer_audio(tx: &Session, rx: &Session) -> bool {
    let pcm: [i16; codec::FRAME_SAMPLES] = std::array::from_fn(|i| {
        let phase = (i / CHANNELS) as f32 * std::f32::consts::TAU / 48.0;
        (phase.sin() * 10000.0) as i16
    });
    let failed = |stage: &str, slot: u64| {
        eprintln!(
            "Audio transfer failed during {stage} at source slot {slot}: sender {:?}, receiver {:?}, receive evidence {:?}",
            tx.stats(), rx.stats(), rx.audio_evidence()
        );
        false
    };
    for count in 1..=2 {
        if tx.push_capture(&pcm) != pcm.len() {
            return failed("capture", count);
        }
        if !wait_until(Duration::from_secs(1), || {
            rx.stats().received_packets >= count
        }) {
            return failed("receive", count);
        }
    }
    let mut output = [0; codec::MAX_SAMPLES];
    if !wait_until(Duration::from_secs(1), || {
        rx.stats().queued_frames >= output.len() / CHANNELS
    }) {
        return failed("decode queue", 2);
    }
    if rx.pull_playback(&mut output) != output.len() {
        return failed("playback", 2);
    }
    output.iter().any(|s| s.unsigned_abs() > 1000) || failed("audible PCM", 2)
}

#[test]
fn authenticated_audio_settings_roundtrip_preserves_local_approval() {
    let key = PairingKey::generate().unwrap();
    let host = Session::start(Config {
        bind: bind(),
        mode: Mode::Host,
        key: key.clone(),
    })
    .unwrap();
    let peer = Session::start(Config {
        bind: bind(),
        mode: Mode::Join(host.local_addr()),
        key,
    })
    .unwrap();
    let timeout = Duration::from_secs(2);
    assert!(wait_until(timeout, || {
        host.stats().peer.is_some() && peer.stats().peer.is_some()
    }));
    peer.request_audio_route(AudioRoute::Send, AudioRouteIntent::RememberOn)
        .unwrap();
    host.request_audio_route(AudioRoute::Receive, AudioRouteIntent::RememberOff)
        .unwrap();

    let poll = |session: &Session| {
        let deadline = Instant::now() + timeout;
        loop {
            let mut requests = session.take_audio_route_requests();
            if let Some(request) = requests.pop() {
                assert!(requests.is_empty());
                return request;
            }
            assert!(Instant::now() < deadline, "Audio route request timed out");
            thread::sleep(Duration::from_millis(2));
        }
    };

    let send = poll(&host);
    assert_eq!(send.route, AudioRoute::Send);
    assert_eq!(send.intent, AudioRouteIntent::RememberOn);
    assert!(host.is_audio_route_request_current(send.request_id));
    assert_eq!(
        peer.audio_route_status(AudioRoute::Send),
        AudioRouteStatus::Pending
    );
    assert_eq!(host.stats().sent_packets, 0);
    host.complete_audio_route_request(send.request_id, AudioRouteResult::Rejected);

    let receive = poll(&peer);
    assert_eq!(receive.route, AudioRoute::Receive);
    assert_eq!(receive.intent, AudioRouteIntent::RememberOff);
    peer.complete_audio_route_request(receive.request_id, AudioRouteResult::Applied);

    assert!(wait_until(timeout, || {
        peer.audio_route_status(AudioRoute::Send) == AudioRouteStatus::Rejected
            && host.audio_route_status(AudioRoute::Receive) == AudioRouteStatus::Applied
    }));
    assert!(host.take_audio_route_requests().is_empty());
    assert!(peer.take_audio_route_requests().is_empty());
}

#[test]
fn authenticated_route_intents_reject_conflicts_and_stale_frames() {
    let key = PairingKey::generate().unwrap();
    let original = Wire::new(&key, false).unwrap();
    let replacement = Wire::new(&key, false).unwrap();
    let host = Session::start(Config {
        bind: bind(),
        mode: Mode::Host,
        key,
    })
    .unwrap();
    host.shutdown();
    let shared = &host.inner;
    let addr = "127.0.0.1:49761".parse().unwrap();
    let now = Instant::now();
    let mut receiver = Receiver {
        activity: ReceiveActivity::default(),
        peer: None,
        pending: None,
        established_retry: None,
        last_seen: now,
        replay: ReplayWindow::default(),
        first_counter: 0,
        latest_bound_counter: 0,
        returns: Default::default(),
        expired_peer: None,
        feedback_counter: 0,
        opus: codec::Playback::new(codec::PrimaryDecoder::new().unwrap(), now),
        quality: quality::QualitySample::default(),
    };

    let authenticate = |remote: &Wire, receiver: &mut Receiver| {
        let mut buffer = [0; wire::MAX_WIRE_FRAME];
        let mut sealed = remote
            .seal(Kind::Ping, &[0; 8], &mut buffer)
            .unwrap()
            .to_vec();
        let authenticated = shared.wire.open(&mut sealed).unwrap();
        let peer = Peer {
            addr,
            epoch: authenticated.epoch,
        };
        receiver.connect(shared, peer, authenticated.nonce_sequence, || {});
    };
    let deliver = |remote: &Wire, receiver: &mut Receiver, kind, id: u64, route, value| {
        let mut body = [0; routes::MESSAGE_BYTES];
        body[..8].copy_from_slice(&id.to_le_bytes());
        body[8] = route as u8;
        body[9] = value;
        let mut buffer = [0; wire::MAX_WIRE_FRAME];
        let mut sealed = remote.seal(kind, &body, &mut buffer).unwrap().to_vec();
        receiver.handle(shared, addr, shared.wire.open(&mut sealed).unwrap());
    };
    let transmitted = |remote: &Wire| {
        let mut frames = Vec::new();
        shared
            .routes
            .transmit(remote.epoch, Instant::now(), |kind, body| {
                frames.push((
                    kind,
                    u64::from_le_bytes(body[..8].try_into().unwrap()),
                    body[8],
                    body[9],
                ));
                true
            });
        frames
    };
    let send = AudioRoute::Send;
    let receive = AudioRoute::Receive;
    let off = AudioRouteIntent::RememberOff;
    let on = AudioRouteIntent::RememberOn;
    let stop = AudioRouteIntent::StopLive;
    let request = |remote, receiver: &mut Receiver, id, value| {
        deliver(remote, receiver, Kind::AudioRouteRequest, id, send, value);
    };
    let ack = |remote, receiver: &mut Receiver, id, value| {
        deliver(remote, receiver, Kind::AudioRouteAck, id, receive, value);
    };

    authenticate(&original, &mut receiver);
    request(&original, &mut receiver, 50, 0x80);
    assert!(host.take_audio_route_requests().is_empty());
    assert!(transmitted(&original).is_empty());

    request(&original, &mut receiver, 10, off as u8);
    let first = host.take_audio_route_requests().pop().unwrap();
    assert_eq!(first.intent, off);
    let pending = [(Kind::AudioRouteAck, 10, send as u8, 0)];
    assert_eq!(transmitted(&original), pending);
    request(&original, &mut receiver, 10, stop as u8);
    assert!(host.is_audio_route_request_current(first.request_id));
    assert!(host.take_audio_route_requests().is_empty());
    assert!(transmitted(&original).is_empty());
    request(&original, &mut receiver, 10, off as u8);
    assert_eq!(transmitted(&original), pending);
    assert!(host.take_audio_route_requests().is_empty());

    request(&original, &mut receiver, 12, on as u8);
    request(&original, &mut receiver, 11, off as u8);
    host.complete_audio_route_request(first.request_id, AudioRouteResult::Applied);
    let superseding = host.take_audio_route_requests().pop().unwrap();
    assert_eq!(superseding.intent, on);
    assert!(host.is_audio_route_request_current(superseding.request_id));
    assert!(!host.is_audio_route_request_current(first.request_id));
    assert_eq!(
        transmitted(&original),
        [(Kind::AudioRouteAck, 12, send as u8, 0)]
    );

    authenticate(&replacement, &mut receiver);
    assert!(!host.is_audio_route_request_current(superseding.request_id));
    request(&original, &mut receiver, 80, on as u8);
    assert!(host.take_audio_route_requests().is_empty());
    assert!(transmitted(&replacement).is_empty());

    host.request_audio_route(receive, on).unwrap();
    let earlier = transmitted(&replacement);
    let [(Kind::AudioRouteRequest, earlier_id, direction, 3)] = earlier.as_slice() else {
        panic!("expected the first remembered Receive request");
    };
    assert_eq!(*direction, receive as u8);
    host.request_audio_route(receive, off).unwrap();
    let newer = transmitted(&replacement);
    let [(Kind::AudioRouteRequest, newer_id, direction, 2)] = newer.as_slice() else {
        panic!("expected the replacement remembered Receive request");
    };
    assert_eq!(*direction, receive as u8);
    assert!(newer_id > earlier_id);
    ack(&original, &mut receiver, *newer_id, 1);
    ack(&replacement, &mut receiver, *earlier_id, 1);
    ack(&replacement, &mut receiver, *newer_id, 3);
    assert_eq!(host.audio_route_status(receive), AudioRouteStatus::Pending);
    ack(&replacement, &mut receiver, *newer_id, 2);
    assert_eq!(host.audio_route_status(receive), AudioRouteStatus::Rejected);
}

#[test]
fn one_way_outage_recovers_the_audio_link_and_explicit_close_ends_it() {
    let key = PairingKey::generate().unwrap();
    let relay = UdpSocket::bind(bind()).unwrap();
    relay
        .set_read_timeout(Some(Duration::from_millis(20)))
        .unwrap();
    let host = Session::start(Config {
        bind: bind(),
        mode: Mode::Host,
        key: key.clone(),
    })
    .unwrap();
    let join = Session::start(Config {
        bind: bind(),
        mode: Mode::Join(relay.local_addr().unwrap()),
        key,
    })
    .unwrap();
    let host_addr = host.local_addr();
    let join_addr = join.local_addr();
    let block_host = AtomicBool::new(false);
    let stop_relay = AtomicBool::new(false);

    let (paired, one_way_loss, recovered, delivered, disconnected) = thread::scope(|scope| {
        scope.spawn(|| {
            let mut packet = [0; MAX_FRAME];
            while !stop_relay.load(Ordering::Acquire) {
                if let Ok((len, from)) = relay.recv_from(&mut packet) {
                    let to = if from == join_addr {
                        host_addr
                    } else if from == host_addr && !block_host.load(Ordering::Acquire) {
                        join_addr
                    } else {
                        continue;
                    };
                    relay.send_to(&packet[..len], to).unwrap();
                }
            }
        });

        let linked = || host.stats().peer.is_some() && join.stats().peer.is_some();
        let paired = wait_until(Duration::from_secs(2), linked);
        block_host.store(true, Ordering::Release);
        let one_way_loss = wait_until(LINK_TIMEOUT + Duration::from_secs(1), || {
            host.stats().peer.is_some() && join.stats().peer.is_none()
        });
        block_host.store(false, Ordering::Release);
        let recovered = wait_until(Duration::from_secs(1), linked);
        let delivered = transfer_audio(&host, &join);
        join.disconnect();
        let disconnected = wait_until(Duration::from_secs(1), || {
            let state = host.stats();
            state.peer.is_none() && state.remote_disconnected
        });
        stop_relay.store(true, Ordering::Release);
        (paired, one_way_loss, recovered, delivered, disconnected)
    });

    assert!(paired);
    assert!(one_way_loss, "the host must retain its prior binding");
    assert!(recovered, "both sockets must recover without a new offer");
    assert!(delivered, "the restored link must deliver decoded audio");
    assert!(disconnected, "manual close must end the peer's link intent");
}

#[test]
fn host_first_outage_retains_the_old_socket_only_with_returning_peer_traffic() {
    let key = PairingKey::generate().unwrap();
    let relay = UdpSocket::bind(bind()).unwrap();
    relay
        .set_read_timeout(Some(Duration::from_millis(20)))
        .unwrap();
    let host = Session::start(Config {
        bind: bind(),
        mode: Mode::Host,
        key: key.clone(),
    })
    .unwrap();
    let join = Session::start(Config {
        bind: bind(),
        mode: Mode::Join(relay.local_addr().unwrap()),
        key,
    })
    .unwrap();
    let host_addr = host.local_addr();
    let join_addr = join.local_addr();
    let block_join = AtomicBool::new(false);
    let block_host = AtomicBool::new(false);
    let stop_relay = AtomicBool::new(false);
    let checks = thread::scope(|scope| {
        scope.spawn(|| {
            let mut packet = [0; MAX_FRAME];
            while !stop_relay.load(Ordering::Acquire) {
                if let Ok((len, from)) = relay.recv_from(&mut packet) {
                    let to = if from == host_addr && !block_host.load(Ordering::Acquire) {
                        join_addr
                    } else if from == join_addr && !block_join.load(Ordering::Acquire) {
                        host_addr
                    } else {
                        continue;
                    };
                    relay.send_to(&packet[..len], to).unwrap();
                }
            }
        });
        let linked = || host.stats().peer.is_some() && join.stats().peer.is_some();
        let host_first = || host.stats().peer.is_none() && join.stats().peer.is_some();
        let paired = wait_until(Duration::from_secs(2), linked);
        let neither_had_audio = host.stats().sent_packets == 0 && join.stats().sent_packets == 0;

        block_host.store(true, Ordering::Release);
        block_join.store(true, Ordering::Release);
        let full_outage = wait_until(LINK_TIMEOUT + Duration::from_secs(1), || {
            host.stats().peer.is_none() && join.stats().peer.is_none()
        });
        let no_full_outage_wait = !host.keep_socket_after_soft_timeout();
        block_host.store(false, Ordering::Release);
        block_join.store(false, Ordering::Release);
        let full_recovery = wait_until(Duration::from_secs(2), linked);

        block_join.store(true, Ordering::Release);
        let one_way_loss = wait_until(LINK_TIMEOUT + Duration::from_secs(1), host_first);
        block_join.store(false, Ordering::Release);
        let restored = Instant::now();
        let early_recovery = wait_until(Duration::from_millis(1_500), linked);
        let keep_at_desktop_deadline = host.keep_socket_after_soft_timeout();
        let before_android_deadline = wait_until(Duration::from_millis(300), linked);
        let keep_at_android_deadline = host.keep_socket_after_soft_timeout();
        let same_socket_recovery = wait_until(Duration::from_secs(2), linked);
        eprintln!(
            "asymmetric same-socket recovery in {:?}",
            restored.elapsed()
        );
        let delivered = same_socket_recovery && transfer_audio(&host, &join);

        block_join.store(true, Ordering::Release);
        let expired_before_cancel = wait_until(LINK_TIMEOUT + Duration::from_secs(1), host_first);
        block_join.store(false, Ordering::Release);
        let waited_before_cancel = wait_until(Duration::from_secs(1), || {
            host_first() && host.keep_socket_after_soft_timeout()
        });
        host.disconnect();
        let explicit_disconnect = wait_until(Duration::from_secs(1), || {
            let state = join.stats();
            state.peer.is_none() && state.remote_disconnected
        });
        let no_hint_after_cancel =
            !host.keep_socket_after_soft_timeout() && !join.keep_socket_after_soft_timeout();
        stop_relay.store(true, Ordering::Release);

        [
            ("silent sockets pair", paired && neither_had_audio),
            (
                "full outage retains original app deadline",
                full_outage && no_full_outage_wait,
            ),
            ("full outage can still recover", full_recovery),
            ("host expired before the joiner", one_way_loss),
            (
                "desktop retains the original socket",
                !early_recovery && keep_at_desktop_deadline,
            ),
            (
                "Android retains the original socket",
                !before_android_deadline && keep_at_android_deadline,
            ),
            ("original sockets recover and deliver PCM", delivered),
            (
                "explicit cancel was during the wait",
                expired_before_cancel && waited_before_cancel,
            ),
            (
                "explicit cancel stops both sockets",
                explicit_disconnect && no_hint_after_cancel,
            ),
        ]
    });
    for (check, passed) in checks {
        assert!(passed, "{check}");
    }
}

#[test]
fn same_socket_retry_evidence_requires_fresh_probes_from_the_expired_conversation() {
    let peer = Peer {
        addr: bind(),
        epoch: [1; 16],
    };
    let other = Peer {
        epoch: [2; 16],
        ..peer
    };
    let mut expired = ExpiredPeer {
        peer,
        deadline_us: 3_300_000,
        latest_counter: 18,
        latest_pending_counter: 18,
        first_ping_us: None,
    };
    assert_eq!(expired.retry_deadline(other, 100, 100_000), None);
    assert_eq!(expired.retry_deadline(peer, 18, 300_000), None);
    assert_eq!(expired.retry_deadline(peer, 19, 400_000), None);
    assert_eq!(expired.retry_deadline(peer, 20, 401_000), None);
    assert_eq!(expired.retry_deadline(peer, 20, 750_000), None);
    assert_eq!(expired.retry_deadline(peer, 21, 750_000), Some(3_300_000));
    assert_eq!(expired.retry_deadline(peer, 22, 3_200_000), Some(3_300_000));
    assert_eq!(expired.retry_deadline(peer, 23, 3_300_000), None);
}

#[test]
fn only_the_expired_peers_fresh_pending_recovery_can_preserve_its_socket() {
    let session = Session::start(Config {
        bind: bind(),
        mode: Mode::Host,
        key: PairingKey::generate().unwrap(),
    })
    .unwrap();
    let shared = &session.inner;
    let peer = Peer {
        addr: bind(),
        epoch: [1; 16],
    };
    let cap = shared.elapsed_micros() + 3_300_000;
    let now = Instant::now();
    let pending = |peer, issued| Pending {
        peer,
        challenge: [3; 16],
        issued,
    };
    let mut receiver = Receiver {
        activity: ReceiveActivity::default(),
        peer: None,
        pending: Some(pending(peer, now)),
        established_retry: None,
        last_seen: now,
        replay: ReplayWindow::default(),
        first_counter: 0,
        latest_bound_counter: 20,
        returns: Default::default(),
        expired_peer: None,
        feedback_counter: 0,
        opus: codec::Playback::new(codec::PrimaryDecoder::new().unwrap(), now),
        quality: quality::QualitySample::default(),
    };
    receiver.observe_pending_recovery(shared, peer, 21);
    assert!(!session.keep_socket_after_soft_timeout());

    receiver.expired_peer = Some(ExpiredPeer {
        peer,
        deadline_us: cap,
        latest_counter: 20,
        latest_pending_counter: 20,
        first_ping_us: None,
    });
    receiver.observe_pending_recovery(shared, peer, 20);
    assert!(!session.keep_socket_after_soft_timeout());
    receiver.observe_pending_recovery(shared, peer, 21);
    let fresh_deadline = shared.peer.lock().unwrap().pending_retry_until_us;
    assert!(fresh_deadline < cap);
    assert!(session.keep_socket_after_soft_timeout());
    assert_eq!(
        session.try_retire_expired_transport(),
        Some(SoftTimeoutState::Keep)
    );
    assert!(!session.has_authenticated_peer());

    receiver.pending = Some(pending(peer, now + Duration::from_millis(100)));
    receiver.observe_pending_recovery(shared, peer, 21);
    receiver.observe_pending_recovery(shared, peer, 19);
    assert_eq!(
        shared.peer.lock().unwrap().pending_retry_until_us,
        fresh_deadline
    );

    let other = Peer {
        epoch: [2; 16],
        ..peer
    };
    receiver.observe_pending_recovery(shared, other, 30);
    assert_eq!(
        shared.peer.lock().unwrap().pending_retry_until_us,
        fresh_deadline
    );
    receiver.pending = Some(pending(other, now));
    shared.peer.lock().unwrap().same_socket_retry_until_us = fresh_deadline;
    receiver.observe_pending_recovery(shared, other, 30);
    assert_eq!(shared.peer.lock().unwrap().pending_retry_until_us, 0);
    assert!(session.keep_socket_after_soft_timeout());
    shared.peer.lock().unwrap().same_socket_retry_until_us = 0;
    assert!(!session.keep_socket_after_soft_timeout());

    receiver.pending = Some(pending(peer, now - CHALLENGE_TIMEOUT));
    receiver.observe_pending_recovery(shared, peer, 22);
    assert!(!session.keep_socket_after_soft_timeout());

    receiver.pending = Some(pending(peer, now));
    let short_cap = shared.elapsed_micros() + 1_000_000;
    receiver.expired_peer.as_mut().unwrap().deadline_us = short_cap;
    receiver.observe_pending_recovery(shared, peer, 23);
    assert_eq!(
        shared.peer.lock().unwrap().pending_retry_until_us,
        short_cap
    );
    assert!(session.keep_socket_after_soft_timeout());

    receiver.expired_peer.as_mut().unwrap().deadline_us = 0;
    receiver.observe_pending_recovery(shared, peer, 24);
    assert!(!session.keep_socket_after_soft_timeout());

    receiver.expired_peer.as_mut().unwrap().deadline_us = cap;
    receiver.observe_pending_recovery(shared, peer, 25);
    shared.set_peer(None);
    assert!(!session.keep_socket_after_soft_timeout());
    receiver.observe_pending_recovery(shared, peer, 26);
    assert!(!session.has_authenticated_peer());
    session.disconnect();
    assert!(!session.keep_socket_after_soft_timeout());
    assert!(!session.has_authenticated_peer());
    // Stop wins even while a worker is finishing an in-flight peer publication.
    shared.set_peer(Some(peer));
    assert!(!session.has_authenticated_peer());
}

#[test]
fn replacing_an_output_discards_audio_queued_for_the_previous_output() {
    let session = Session::start(Config {
        bind: bind(),
        mode: Mode::Host,
        key: PairingKey::generate().unwrap(),
    })
    .unwrap();
    session.inner.connected.store(true, Ordering::Release);
    let mut playback = [0; codec::MAX_SAMPLES];
    assert_eq!(
        session.inner.playback.push(&[1; codec::MAX_SAMPLES]),
        codec::MAX_SAMPLES
    );
    session.reset_playback();
    let short_packet = [2; codec::FRAME_SAMPLES];
    assert_eq!(
        session.inner.playback.push(&short_packet),
        short_packet.len()
    );
    assert_eq!(session.pull_playback(&mut playback[..PACKET_SAMPLES]), 0);
    assert_eq!(
        session.inner.playback.push(&short_packet),
        short_packet.len()
    );
    assert_eq!(session.pull_playback(&mut playback), codec::MAX_SAMPLES);
    assert_eq!(playback, [2; codec::MAX_SAMPLES]);
}

#[test]
fn a_twenty_millisecond_capture_callback_delivers_both_packets() {
    let key = PairingKey::generate().unwrap();
    let host = Session::start(Config {
        bind: bind(),
        mode: Mode::Host,
        key: key.clone(),
    })
    .unwrap();
    let peer = Session::start(Config {
        bind: bind(),
        mode: Mode::Join(host.local_addr()),
        key,
    })
    .unwrap();
    let timeout = Duration::from_secs(2);
    assert!(wait_until(timeout, || {
        host.inner.connected.load(Ordering::Acquire) && peer.inner.connected.load(Ordering::Acquire)
    }));

    let pcm = [1000; codec::MAX_SAMPLES];
    assert_eq!(host.push_capture(&pcm), pcm.len());
    assert!(wait_until(timeout, || peer.stats().received_signal_packets == 2));
    assert_eq!(host.stats().dropped_capture_frames, 0);
}

fn workerless_session() -> Session {
    let session = Session::start(Config {
        bind: bind(),
        mode: Mode::Host,
        key: PairingKey::generate().unwrap(),
    })
    .unwrap();
    session.shutdown();
    assert!(session.workers.lock().unwrap().is_none());
    assert!(session.inner.stopped.load(Ordering::Acquire));
    // Only this test fixture restores live private state after both workers
    // have joined. Public shutdown remains terminal; no worker is restarted.
    session.inner.stopped.store(false, Ordering::Release);
    session
}

fn paused_capture_sender() -> Session {
    let session = workerless_session();
    // Exercise capture and sender reads without a concurrent transport consumer.
    session.inner.connected.store(true, Ordering::Release);
    session
}

#[test]
fn shutdown_rejects_capture_even_if_connection_flag_is_stale() {
    let session = Session::start(Config {
        bind: bind(),
        mode: Mode::Host,
        key: PairingKey::generate().unwrap(),
    })
    .unwrap();
    session.shutdown();
    let s = &session.inner;
    assert!(s.stopped.load(Ordering::Acquire));
    s.connected.store(true, Ordering::Release);

    assert_eq!(session.push_capture(&[900; 120 * CHANNELS]), 0);
    assert_eq!(
        session.push_capture_with::<1>(&[900; 120], Instant::now, |_, _| {
            panic!("stopped capture published samples")
        }),
        0
    );
    assert_eq!(s.capture.len(), 0);
    let _capture = s.capture_writing.lock().unwrap();
    assert_eq!(session.push_capture(&[900; 120 * CHANNELS]), 0);
    assert_eq!(session.audio_evidence().capture_callback_conflict_frames, 0);
    assert_eq!(session.stats().dropped_capture_frames, 0);
}

// Model the start of a rejection interval without sleeping the capture thread.
fn set_overrun_start(session: &Session, since: Instant) {
    session.inner.capture_writing.lock().unwrap().overrun = Some(CaptureOverrun {
        first: since,
        last: Instant::now(),
        samples: 0,
    });
}

#[test]
fn changing_capture_source_keeps_the_first_whole_frame_of_the_replacement() {
    let session = paused_capture_sender();
    let s = &session.inner;
    let old = s.capture_source.load(Ordering::Acquire);
    let partial = [123; codec::FRAME_SAMPLES / 4];
    let replacement = std::array::from_fn::<_, { codec::FRAME_SAMPLES }, _>(|i| {
        if i % CHANNELS == 0 {
            -2000
        } else {
            4000
        }
    });
    assert_eq!(session.push_capture(&partial), partial.len());
    session.retire_capture_source();
    assert_eq!(session.push_capture(&replacement), replacement.len());

    let mut read = [0; codec::FRAME_SAMPLES];
    assert_eq!(
        s.read_capture_source(&mut read, old, s.audio_evidence.link_generation.load(Ordering::Acquire)),
        CapturePacket::Expired
    );
    assert_eq!(s.read_capture_packet(&mut read), CapturePacket::Ready);
    assert_eq!(read, replacement);
    assert_eq!(s.read_capture_packet(&mut read), CapturePacket::Pending);
}

#[test]
fn a_pausable_source_can_admit_whole_fragments_without_trimming_its_input() {
    let session = paused_capture_sender();
    let fragment = [200; codec::FRAME_SAMPLES];
    for _ in 0..3 {
        assert!(!session.capture_fragment_needs_drain(fragment.len()));
        if session.inner.capture.len() < codec::MAX_SAMPLES {
            assert!(!session.capture_fragment_needs_drain(CAPTURE_BURST_SAMPLES));
        }
        assert_eq!(session.push_capture(&fragment), fragment.len());
    }
    assert!(session.capture_fragment_needs_drain(CHANNELS));
    assert!(!session.capture_fragment_needs_drain(0));
    assert!(!session.capture_fragment_needs_drain(CAPTURE_BURST_SAMPLES + CHANNELS));
    let mut packet = [0; codec::FRAME_SAMPLES];
    assert_eq!(
        session.inner.read_capture_packet(&mut packet),
        CapturePacket::Ready
    );
    assert!(!session.capture_fragment_needs_drain(fragment.len()));
    assert_eq!(packet, fragment);
    assert_eq!(session.stats().dropped_capture_frames, 0);
}

#[test]
fn sender_discards_retained_audio_after_a_sustained_capture_stall() {
    for size in [codec::FRAME_SAMPLES, codec::MAX_SAMPLES] {
        let session = paused_capture_sender();
        let s = &session.inner;
        let retained = [100; 4096];
        assert_eq!(session.push_capture(&retained), retained.len());

        let newer = [200; codec::MAX_SAMPLES];
        let start = Instant::now();
        let rejected_runs = 25; // 500 ms of capture while the worker cannot drain.
        for callback in 0..rejected_runs {
            let now = start + Duration::from_millis(20 * callback as u64);
            assert_eq!(session.push_capture_with::<CHANNELS>(&newer, || now, |_, _| {}), 0);
        }

        let mut scratch = [0; codec::MAX_SAMPLES];
        let packet = &mut scratch[..size];
        assert_eq!(s.read_capture_packet(packet), CapturePacket::Expired);
        assert_eq!(s.capture.len(), 0);
        assert_eq!(s.read_capture_packet(packet), CapturePacket::Pending);
        assert_eq!(
            session.stats().dropped_capture_frames,
            ((retained.len() + newer.len() * rejected_runs) / CHANNELS) as u64
        );

        let fresh = [300; codec::MAX_SAMPLES];
        assert_eq!(session.push_capture(&fresh[..size]), size);
        assert_eq!(s.read_capture_packet(packet), CapturePacket::Ready);
        assert_eq!(packet, &fresh[..size]);
    }
}

#[test]
fn rejected_silence_and_immediate_retries_preserve_admitted_signal() {
    for rejected in [0, 123] {
        let session = paused_capture_sender();
        let s = &session.inner;
        let signal: [i16; 4096] = std::array::from_fn(|i| i as i16 - 2047);
        assert_eq!(session.push_capture(&signal), signal.len());
        let mut scratch = [0; codec::FRAME_SAMPLES];
        assert_eq!(s.read_capture_packet(&mut scratch), CapturePacket::Ready);
        assert_eq!(scratch.as_slice(), &signal[..scratch.len()]);
        assert_eq!(session.push_capture(&signal[..scratch.len()]), scratch.len());
        let start = Instant::now();
        for n in 0..8 {
            // Silence continues through a real stall. Rapid retries all arrive
            // at the same instant.
            let now = if rejected == 0 { start + CAPTURE_STALE_TIME * n } else { start };
            assert_eq!(session.push_capture_with::<CHANNELS>(
                &[rejected; CAPTURE_STALE_SAMPLES], || now, |_, _| {},
            ), 0);
        }
        assert!(!s.discard_stale_capture(scratch.len()));
        assert_eq!(session.stats().dropped_capture_frames, (8 * CAPTURE_STALE_SAMPLES / CHANNELS) as u64);
        let mut queued = [0; 4096];
        assert_eq!(s.capture.pop(&mut queued), queued.len());
        assert_eq!(queued[..signal.len() - scratch.len()], signal[scratch.len()..]);
        assert_eq!(queued[signal.len() - scratch.len()..], scratch);
    }
}

#[test]
fn competing_capture_requires_a_continuous_episode() {
    let start = Instant::now();
    let tick = Duration::from_millis(10);
    let mut state = None;
    for n in 0..4 {
        assert!(!CaptureOverrun::observe(&mut state, start + tick * n, codec::FRAME_SAMPLES));
    }
    assert!(CaptureOverrun::observe(&mut state, start + tick * 4, codec::FRAME_SAMPLES));
    assert!(!CaptureOverrun::observe(&mut state, start + tick * 20, CAPTURE_STALE_SAMPLES));
}

#[test]
fn a_silent_rejection_breaks_a_signal_overrun_in_either_lane() {
    for lane in 0..CHANNELS {
        let session = paused_capture_sender();
        assert_eq!(session.push_capture(&[17; 4096]), 4096);
        let mut rival = [0; codec::FRAME_SAMPLES];
        rival[rival.len() - CHANNELS + lane] = -1;
        assert_eq!(session.push_capture(&rival), 0);
        assert!(session.inner.capture_writing.lock().unwrap().overrun.is_some());
        assert_eq!(session.push_capture(&[0; CAPTURE_STALE_SAMPLES * 3]), 0);
        assert!(session.inner.capture_writing.lock().unwrap().overrun.is_none());
        assert_eq!(session.push_capture(&rival), 0);
        let mut packet = [0; codec::FRAME_SAMPLES];
        assert_eq!(session.inner.read_capture_packet(&mut packet), CapturePacket::Ready);
        assert_eq!(packet, [17; codec::FRAME_SAMPLES]);
        assert_eq!(session.push_capture(&rival), rival.len());
        assert!(session.inner.capture_writing.lock().unwrap().overrun.is_none());
    }
}

#[test]
fn long_contiguous_capture_callbacks_recover_from_a_real_stall() {
    for period_ms in [40, 80] {
        let session = paused_capture_sender();
        assert_eq!(session.push_capture(&[17; 4096]), 4096);
        let start = Instant::now();
        let callback = vec![1; (period_ms * SAMPLE_RATE as u64 / 1000) as usize * CHANNELS];
        let submit = |at| session.push_capture_with::<CHANNELS>(&callback, || at, |_, _| {});
        assert_eq!(submit(start), 0);
        let delayed = start + Duration::from_millis(period_ms * 3);
        assert_eq!(submit(delayed), 0);
        assert!(!session.inner.capture_expired.load(Ordering::Acquire));
        assert_eq!(submit(delayed + Duration::from_millis(period_ms + 1)), 0);
        assert!(session.inner.discard_stale_capture(0));
        assert_eq!(session.push_capture(&[23; codec::FRAME_SAMPLES]), codec::FRAME_SAMPLES);
        let mut packet = [0; codec::FRAME_SAMPLES];
        assert_eq!(session.inner.read_capture_packet(&mut packet), CapturePacket::Ready);
        assert_eq!(packet, [23; codec::FRAME_SAMPLES]);
    }
}

#[test]
fn a_short_overrun_followed_by_a_partial_write_does_not_expire_capture() {
    let session = paused_capture_sender();
    let s = &session.inner;
    assert_eq!(session.push_capture(&[100; 4096]), 4096);
    let almost_stale = [200; CAPTURE_STALE_SAMPLES - CHANNELS];
    assert_eq!(session.push_capture(&almost_stale), 0);
    let mut packet = [0; codec::FRAME_SAMPLES];
    assert_eq!(s.read_capture_packet(&mut packet), CapturePacket::Ready);
    assert_eq!(packet, [100; codec::FRAME_SAMPLES]);

    assert_eq!(
        session.push_capture(&[300; codec::MAX_SAMPLES]),
        packet.len()
    );
    assert_eq!(session.push_capture(&[400; CHANNELS]), 0);
    assert_eq!(s.read_capture_packet(&mut packet), CapturePacket::Ready);
}

#[test]
fn an_overrun_while_encoding_invalidates_sender_scratch() {
    let session = paused_capture_sender();
    let s = &session.inner;
    let mut packet = [0; codec::FRAME_SAMPLES];
    assert_eq!(session.push_capture(&[100; 4096]), 4096);
    assert_eq!(s.read_capture_packet(&mut packet), CapturePacket::Ready);
    assert_eq!(packet, [100; codec::FRAME_SAMPLES]);

    // Source callbacks continue while the sender is descheduled with PCM
    // in scratch. The same pre-send check must veto that copied packet.
    assert_eq!(
        session.push_capture(&[200; codec::FRAME_SAMPLES]),
        packet.len()
    );
    set_overrun_start(&session, Instant::now() - CAPTURE_STALE_TIME);
    assert_eq!(session.push_capture(&[300; CAPTURE_STALE_SAMPLES]), 0);
    assert!(s.discard_stale_capture(packet.len()));
    assert_eq!(
        session.stats().dropped_capture_frames,
        ((4096 + CAPTURE_STALE_SAMPLES + packet.len()) / CHANNELS) as u64
    );
    assert_eq!(
        session.push_capture(&[400; codec::FRAME_SAMPLES]),
        packet.len()
    );
    assert_eq!(s.read_capture_packet(&mut packet), CapturePacket::Ready);
    assert_eq!(packet, [400; codec::FRAME_SAMPLES]);
}

#[cfg(feature = "audio-latency")]
#[test]
fn a_full_capture_ring_counts_the_entire_native_mono_callback() {
    let session = paused_capture_sender();
    let s = &session.inner;
    let retained = [100; 4096];
    assert_eq!(session.push_capture(&retained), retained.len());

    let input = [200; codec::FRAME_SAMPLES / CHANNELS];
    set_overrun_start(&session, Instant::now() - CAPTURE_STALE_TIME);
    let expected_callbacks = CAPTURE_STALE_SAMPLES / (input.len() * CHANNELS);
    let dropped_before_expiry: Vec<_> = (0..CAPTURE_STALE_SAMPLES / (PACKET_FRAMES * CHANNELS))
        .map_while(|_| {
            if s.capture_expired.load(Ordering::Acquire) {
                return None;
            }
            assert_eq!(session.push_mono_capture_witnessed(&input, 0, 0), 0);
            Some(session.stats().dropped_capture_frames)
        })
        .collect();
    let expected_drops: Vec<_> = (1..=expected_callbacks)
        .map(|callback| (input.len() * callback) as u64)
        .collect();
    assert_eq!(
        dropped_before_expiry.len(),
        expected_callbacks,
        "{dropped_before_expiry:?}"
    );
    assert_eq!(dropped_before_expiry, expected_drops);
    assert!(s.capture_expired.load(Ordering::Acquire));

    let expired_input = [250; PACKET_FRAMES + 1];
    assert_eq!(session.push_mono_capture_witnessed(&expired_input, 0, 0), 0);

    let mut packet = [0; codec::FRAME_SAMPLES];
    assert_eq!(s.read_capture_packet(&mut packet), CapturePacket::Expired);
    assert_eq!(s.read_capture_packet(&mut packet), CapturePacket::Pending);
    assert_eq!(
        session.stats().dropped_capture_frames,
        ((retained.len() + CAPTURE_STALE_SAMPLES) / CHANNELS + expired_input.len()) as u64
    );
    let fresh = [300; codec::FRAME_SAMPLES / CHANNELS];
    assert_eq!(
        session.push_mono_capture_witnessed(&fresh, 0, 0),
        fresh.len()
    );
    assert_eq!(s.read_capture_packet(&mut packet), CapturePacket::Ready);
    assert_eq!(packet, [300; codec::FRAME_SAMPLES]);
}

#[cfg(feature = "audio-latency")]
#[test]
fn a_partial_native_mono_callback_accounts_for_all_drops_and_marks_its_prefix() {
    for free_frames in [37, PACKET_FRAMES + 37] {
        let session = paused_capture_sender();
        let s = &session.inner;
        let route = 5;
        session.set_native_capture_timing_route(route, false);
        s.latency.peer_support.store(true, Ordering::Release);
        let cutoff = s.latency.capture_after.load(Ordering::Acquire);
        let before = cutoff + 1_000_000;
        let retained = [100; 4096];
        let prefix = retained.len() - free_frames * CHANNELS;
        assert_eq!(session.push_capture(&retained[..prefix]), prefix);

        let input: [i16; codec::FRAME_SAMPLES / CHANNELS] =
            std::array::from_fn(|frame| 200 + frame as i16);
        assert_eq!(
            session.push_mono_capture_witnessed(&input, route, before),
            free_frames
        );
        assert_eq!(
            session.stats().dropped_capture_frames,
            (input.len() - free_frames) as u64
        );
        assert_eq!(
            s.capture_writing.lock().unwrap().overrun.as_ref().unwrap().samples,
            (input.len() - free_frames) * CHANNELS
        );
        assert!(!s.capture_expired.load(Ordering::Acquire));

        s.capture.discard(prefix);
        let mut output = [0; codec::FRAME_SAMPLES];
        let output = &mut output[..free_frames * CHANNELS];
        let cursor = s.capture.read_cursor();
        assert_eq!(s.read_capture_packet(output), CapturePacket::Ready);
        for (frame, &sample) in output.chunks_exact(CHANNELS).zip(&input) {
            assert_eq!(frame, [sample; CHANNELS]);
        }
        let mark = s.latency.capture.load().unwrap();
        assert_eq!(
            mark.packet_offset(cursor, output.len(), mark.epoch, cutoff),
            Some(0)
        );
        assert!(mark.origin.resolve(route, before + 8_000_000).is_some());
        assert_eq!(s.read_capture_packet(output), CapturePacket::Pending);
    }
}

#[cfg(feature = "audio-latency")]
#[test]
fn native_mono_keeps_an_odd_callback_intact_when_wrapping_and_counts_a_conflict() {
    let session = paused_capture_sender();
    let s = &session.inner;
    let prefix = [100; 4096 - 2 * CHANNELS];
    let input: [i16; PACKET_FRAMES + 1] = std::array::from_fn(|frame| frame as i16 - 75);
    assert_eq!(session.push_capture(&prefix), prefix.len());
    s.capture.discard(prefix.len());
    assert_eq!(s.capture.read_cursor(), prefix.len());

    let writer = s.capture_writing.lock().unwrap();
    assert_eq!(session.push_mono_capture_witnessed(&input, 0, 0), 0);
    assert_eq!(
        s.audio_evidence
            .capture_callback_conflict_frames
            .load(Ordering::Relaxed),
        input.len() as u64
    );
    assert_eq!(session.stats().dropped_capture_frames, 0);
    assert_eq!(s.capture.len(), 0);
    drop(writer);

    assert_eq!(
        session.push_mono_capture_witnessed(&input, 0, 0),
        input.len()
    );
    let mut output = [0; (PACKET_FRAMES + 1) * CHANNELS];
    assert_eq!(s.read_capture_packet(&mut output), CapturePacket::Ready);
    for (frame, &sample) in output.chunks_exact(CHANNELS).zip(&input) {
        assert_eq!(frame, [sample; CHANNELS]);
    }
    assert_eq!(session.stats().dropped_capture_frames, 0);
}

#[cfg(feature = "audio-latency")]
#[test]
fn a_timed_capture_restarts_on_the_fresh_ring_cursor_after_expiry() {
    let session = paused_capture_sender();
    let s = &session.inner;
    s.latency.peer_support.store(true, Ordering::Release);
    let time_ns = monotonic_ns();
    let timing = CaptureTiming {
        time_ns,
        uncertainty_ns: 100_000,
    };
    assert_eq!(session.push_capture_timed(&[100; 4096], timing), 4096);
    assert_eq!(s.latency.capture.load().unwrap().cursor, 0);
    set_overrun_start(&session, Instant::now() - CAPTURE_STALE_TIME);
    assert_eq!(
        session.push_capture_timed(&[200; CAPTURE_STALE_SAMPLES], timing),
        0
    );

    let mut packet = [0; codec::MAX_SAMPLES];
    assert_eq!(s.read_capture_packet(&mut packet), CapturePacket::Expired);
    let timing = CaptureTiming {
        time_ns: time_ns + 500_000_000,
        ..timing
    };
    assert_eq!(
        session.push_capture_timed(&[300; codec::MAX_SAMPLES], timing),
        packet.len()
    );
    let start = s.capture.read_cursor();
    assert_eq!(s.read_capture_packet(&mut packet), CapturePacket::Ready);
    assert_eq!(packet, [300; codec::MAX_SAMPLES]);
    assert_eq!(s.latency.capture.load().unwrap().cursor, start);
    assert_eq!(start, 4096);
}

#[cfg(feature = "audio-latency")]
#[test]
fn native_ingress_marker_follows_accepted_pcm_across_ring_loss_and_route_reset() {
    let session = paused_capture_sender();
    let s = &session.inner;
    let route = 3;
    session.set_native_capture_timing_route(route, false);
    let cutoff = s.latency.capture_after.load(Ordering::Acquire);
    let before = cutoff + 1_000_000;
    let epoch = s.latency.epoch.load(Ordering::Acquire);
    s.latency
        .native_sender_tick
        .store(before, Ordering::Release);
    assert_eq!(session.observe_native_capture_witness(route), 0);
    s.latency.peer_support.store(true, Ordering::Release);
    assert_eq!(session.observe_native_capture_witness(route), before);

    assert_eq!(session.push_capture_witnessed(&[11; 64], 0, before), 64);
    assert!(s.latency.capture.load().is_none());
    assert_eq!(
        session.push_capture_witnessed(&[22; 4_032], route, before),
        4_032
    );
    assert_eq!(s.latency.capture.load().unwrap().cursor, 64);
    set_overrun_start(&session, Instant::now() - CAPTURE_STALE_TIME);
    assert_eq!(
        session.push_capture_witnessed(&[33; CAPTURE_STALE_SAMPLES], route, before),
        0
    );

    let mut packet = [0; codec::FRAME_SAMPLES];
    assert_eq!(s.read_capture_packet(&mut packet), CapturePacket::Expired);
    let next = before + 200_000_000;
    assert_eq!(
        session.push_capture_witnessed(&[44; codec::FRAME_SAMPLES], route, next),
        packet.len()
    );
    let start = s.capture.read_cursor();
    assert_eq!(s.read_capture_packet(&mut packet), CapturePacket::Ready);
    assert_eq!(packet, [44; codec::FRAME_SAMPLES]);
    let mark = s.latency.capture.load().unwrap();
    assert_eq!(
        mark.packet_offset(start, packet.len(), epoch, cutoff),
        Some(0)
    );
    assert!(mark.origin.resolve(route, next + 8_000_000).is_some());

    // Several packets can arrive while the sender is catching up on one tick.
    // Only the original packet may use the marker.
    for value in [55, 66] {
        assert_eq!(
            session.push_capture_witnessed(&[value; codec::FRAME_SAMPLES], route, next),
            packet.len()
        );
        let start = s.capture.read_cursor();
        assert_eq!(s.read_capture_packet(&mut packet), CapturePacket::Ready);
        assert_eq!(packet, [value; codec::FRAME_SAMPLES]);
        let latest = s.latency.capture.load().unwrap();
        assert_eq!(latest.cursor, mark.cursor);
        assert!(latest
            .packet_offset(start, packet.len(), epoch, cutoff)
            .is_none());
    }

    session.set_native_capture_timing_route(route, true);
    session.set_native_capture_timing_route(route + 1, false);
    session.set_native_capture_timing_route(route, true); // A late old-route close.
    assert_eq!(session.observe_native_capture_witness(route), 0);
    let replacement_cutoff = s.latency.capture_after.load(Ordering::Acquire);
    s.latency
        .native_sender_tick
        .store(replacement_cutoff.saturating_sub(1), Ordering::Release);
    assert_eq!(session.observe_native_capture_witness(route + 1), 0);
    s.latency
        .native_sender_tick
        .store(replacement_cutoff + 1, Ordering::Release);
    assert_eq!(
        session.observe_native_capture_witness(route + 1),
        replacement_cutoff + 1
    );
    assert!(mark.origin.resolve(route + 1, next + 8_000_000).is_none());
}

#[test]
fn receive_worker_evidence_counts_only_overlong_active_intervals() {
    let start = Instant::now();
    let evidence = AudioEvidenceCounters::default();
    for delay in [4, 11, 12, 18] {
        evidence.record_receive_interval(None, start + Duration::from_millis(delay));
        evidence.record_receive_interval(Some(start), start + Duration::from_millis(delay));
    }
    assert_eq!(
        evidence.receive_worker_stall_us.load(Ordering::Relaxed),
        30_000
    );
}

#[test]
fn decode_read_wait_preserves_submillisecond_cutoffs_and_bounds_retries() {
    let start = Instant::now();
    let due = start + ACTIVE_RECEIVE_WAIT;
    assert_eq!(
        decode_read_wait(None, start, start),
        ReceiveWait::Read(IDLE_RECEIVE_WAIT)
    );
    for left in [Duration::from_micros(1), Duration::from_micros(250)] {
        assert_eq!(
            decode_read_wait(Some(due), start, due - left),
            ReceiveWait::Until(due)
        );
    }
    // The deadline elapsed while decoding. Give it one immediate scheduling turn.
    for finished in [due, due + Duration::from_micros(1)] {
        assert_eq!(
            decode_read_wait(Some(due), start, finished),
            ReceiveWait::Repoll
        );
    }
    // Seeing the same stale cutoff after that turn must yield to input.
    assert_eq!(
        decode_read_wait(Some(due), due, due),
        ReceiveWait::Read(ACTIVE_RECEIVE_WAIT)
    );
}

#[test]
fn known_decoder_deadlines_at_the_active_interval_use_a_precise_wait() {
    let checked = Instant::now();
    let bound = checked + ACTIVE_RECEIVE_WAIT;
    for due in [
        bound,
        bound + Duration::from_micros(1),
        bound + ACTIVE_RECEIVE_WAIT,
    ] {
        assert_eq!(
            decode_read_wait(Some(due), checked, checked),
            ReceiveWait::Until(bound),
        );
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
#[test]
fn decode_deadline_wait_observes_local_datagrams_without_consuming_them() {
    use std::io::ErrorKind;
    use std::os::unix::net::UnixDatagram;

    let (sender, receiver) = UnixDatagram::pair().unwrap();
    receiver.set_nonblocking(true).unwrap();
    let now = Instant::now();
    assert!(!crate::decode_wake::wait_readable(&receiver, now).unwrap());
    assert!(
        !crate::decode_wake::wait_readable(&receiver, now + Duration::from_micros(250)).unwrap()
    );

    sender.send(b"frame").unwrap();
    let cutoff = Instant::now() + Duration::from_secs(1);
    assert!(crate::decode_wake::wait_readable(&receiver, cutoff).unwrap());
    let mut bytes = [0; 8];
    let len = receiver.recv(&mut bytes).unwrap();
    assert_eq!(&bytes[..len], b"frame");
    assert_eq!(
        receiver.recv(&mut bytes).unwrap_err().kind(),
        ErrorKind::WouldBlock
    );
}

#[test]
fn combined_floor_first_authenticated_silence_uses_latest_committed_preference() {
    let session = Session::start(Config {
        bind: bind(), mode: Mode::Host, key: PairingKey::generate().unwrap(),
    }).unwrap();
    session.shutdown();
    let shared = &session.inner;
    let now = Instant::now();
    let mut receiver = Receiver {
        activity: ReceiveActivity::default(),
        peer: None,
        pending: None,
        established_retry: None,
        last_seen: now,
        replay: ReplayWindow::default(),
        first_counter: 0,
        latest_bound_counter: 0,
        returns: Default::default(),
        expired_peer: None,
        feedback_counter: 0,
        opus: codec::Playback::new(codec::PrimaryDecoder::new().unwrap(), now)
            .with_protection_floor(shared.preferences.policy().protection.strength()),
        quality: quality::QualitySample::default(),
    };
    let peer = Peer { addr: bind(), epoch: [1; 16] };
    receiver.connect(shared, peer, 10, || {});
    let local = "00".repeat(32);
    let remote = "11".repeat(32);
    let preference = AudioPreferences::default()
        .edited(AudioPreferenceField::Protection, 0, 0).unwrap();
    session.configure_audio_preferences(&local, &remote, preference, true).unwrap();
    let span = silence_run::SilenceSpan { first: 0, end: 3, format: codec::PrimaryFormat::Lc3Stereo10, unit_bytes: 40 };
    let before = Instant::now();
    receiver.handle(shared, peer.addr, Frame {
        epoch: peer.epoch, nonce_sequence: 11, kind: Kind::SilenceSpan, payload: &span.bytes(),
    });
    let after = Instant::now();
    let due = receiver.opus.next_wake().unwrap();
    let ordinary = Duration::from_millis(8);
    assert!((before + ordinary..=after + ordinary).contains(&due));
}
