use super::tests::{frames, player};
use super::*;
use std::cell::Cell;
use std::sync::mpsc;

fn sender() -> (MediaState, Instant) {
    let state = MediaState::default();
    state.bind_peer(Some([1; 16]));
    let now = Instant::now() + Duration::from_secs(1);
    let [(kind, snapshot)] = frames(&state, now).try_into().unwrap();
    assert_eq!(kind, Kind::MediaSnapshot);
    let mut receipt = [0; SNAPSHOT_RECEIPT_BYTES];
    receipt[..8].copy_from_slice(&snapshot[..8]);
    state.receive_at(Kind::MediaSnapshotReceipt, &receipt, now);
    state
        .data
        .lock()
        .unwrap()
        .replace_snapshot(vec![player(42, "A"), player(43, "B")]);
    (state, now)
}

fn applied(state: &MediaState, command: &[u8], now: Instant) {
    let mut ack = [0; ACK_BYTES];
    ack[..8].copy_from_slice(&command[..8]);
    ack[8] = MediaControlResult::Applied as u8;
    state.receive_at(Kind::MediaAck, &ack, now);
}

// Data only: no Session, publication, receiver, or runtime worker is started.
// Shared owns a socket field, so give it an unbound, unconnected descriptor.
// Every outgoing handoff and wait below is supplied by the fixture closures.
fn inert_sender(start: Instant) -> crate::Shared {
    let socket = socket2::Socket::new(
        socket2::Domain::IPV4,
        socket2::Type::DGRAM,
        Some(socket2::Protocol::UDP),
    )
    .unwrap();
    let shared = crate::Shared {
        socket: socket.into(),
        addr: "127.0.0.1:0".parse().unwrap(),
        mode: crate::Mode::Host,
        wire: crate::Wire::new(&crate::PairingKey::generate().unwrap(), true).unwrap(),
        start: start,
        #[cfg(feature = "audio-latency")]
        timing_origin: crate::monotonic_ns(),
        #[cfg(feature = "audio-latency")]
        timing_session: 1,
        #[cfg(all(feature = "sender-stage-diagnostics", not(target_os = "android")))]
        sender_stages: Default::default(),
        #[cfg(feature = "audio-latency")]
        latency: Default::default(),
        stopped: Default::default(),
        connected: std::sync::atomic::AtomicBool::new(true),
        bound_peer_present: std::sync::atomic::AtomicBool::new(true),
        remote_disconnected: Default::default(),
        peer: Mutex::new(crate::PeerAddress {
            current: Some(crate::Peer {
                addr: "127.0.0.1:1".parse().unwrap(),
                epoch: [1; 16],
            }),
            ..Default::default()
        }),
        media: Default::default(),
        mixer: Default::default(),
        routes: Default::default(),
        preferences: Default::default(),
        send_codec: Default::default(),
        audio_feedback: Default::default(),
        feedback_receipt: Default::default(),
        local_quality_report: Default::default(),
        peer_quality_report: Default::default(),
        last_bound_rx_us: Default::default(),
        peer_linear_generation: Default::default(),
        peer_opus_generation: Default::default(),
        peer_opus_repeat_generation: Default::default(),
        sent_encoding: Default::default(),
        received_encoding: Default::default(),
        tx_thread: Default::default(),
        capture: crate::capture_queue::CaptureQueue::new(1024),
        playback: crate::SampleRing::playback(1024),
        playback_gain: crate::playback_gain::PlaybackGain::new(),
        playback_floor: Default::default(),
        playback_publication: Default::default(),
        playback_owner: Default::default(),
        capture_writing: Default::default(),
        capture_reader: Default::default(),
        capture_source: Default::default(),
        capture_expired: Default::default(),
        playback_reading: Default::default(),
        playback_source_claimed: Default::default(),
        playback_startup_generation: Default::default(),
        standby_delivery: Default::default(),
        playout: crate::playout::Playout::new(),
        sent: Default::default(),
        received: Default::default(),
        sent_signal: Default::default(),
        received_signal: Default::default(),
        lost: Default::default(),
        late: Default::default(),
        underruns: Default::default(),
        audio_evidence: Default::default(),
        #[cfg(feature = "receive-burst-diagnostics")]
        receive_burst: crate::receive_burst::Control::new(start),
        #[cfg(all(feature = "audio-latency", feature = "receive-burst-diagnostics"))]
        output_shortfall_fence: Default::default(),
        dropped_capture: Default::default(),
        dropped_playback: Default::default(),
        rtt_micros: Default::default(),
        rtt_observed_ms: Default::default(),
        rtt_evidence: Default::default(),
        return_path: Default::default(),
    };
    shared
        .audio_evidence
        .link_generation
        .store(1, Ordering::Release);
    shared
}

#[test]
fn due_heartbeat_progresses_while_media_remains_locked() {
    for hold_media in [false, true] {
        let start = Instant::now();
        let shared = inert_sender(start);
        let s = &shared;
        assert_eq!(s.socket.local_addr().unwrap().port(), 0);
        assert!(s.socket.peer_addr().is_err());
        assert!(s.tx_thread.get().is_none());
        let held = hold_media.then(|| s.media.data.lock().unwrap());
        let (ping, observed) = mpsc::channel();
        let before_release = std::thread::scope(|scope| {
            let worker = scope.spawn(|| {
                let now = Cell::new(start);
                let count = Cell::new(0);
                crate::transmit_with_clock(
                    s,
                    crate::codec::PrimaryEncoder::new().unwrap(),
                    |_, kind, _, _| {
                        if kind == Kind::Ping {
                            count.set(count.get() + 1);
                            ping.send((count.get(), now.get())).unwrap();
                            if count.get() == 1 {
                                // The next heartbeat is due before the held media
                                // lock is attempted. No elapsed host sleep funds it.
                                now.set(start + crate::HEARTBEAT);
                            } else {
                                s.stopped.store(true, Ordering::Release);
                            }
                        }
                        true
                    },
                    |_, _, _| true,
                    || now.get(),
                    |delay| now.set(now.get() + delay),
                    true,
                );
            });
            assert_eq!(
                observed.recv_timeout(Duration::from_secs(2)).unwrap(),
                (1, start)
            );
            let deadline = Instant::now() + Duration::from_secs(2);
            while hold_media
                && s.media.sender_contentions.load(Ordering::Acquire) == 0
                && Instant::now() < deadline
            {
                std::thread::yield_now();
            }
            let reached_held_lock =
                !hold_media || s.media.sender_contentions.load(Ordering::Acquire) != 0;
            let before = observed.recv_timeout(Duration::from_millis(250)).ok();
            drop(held);
            let after = before.or_else(|| observed.recv_timeout(Duration::from_secs(2)).ok());
            s.stopped.store(true, Ordering::Release);
            worker.join().unwrap();
            assert!(
                reached_held_lock,
                "sender never observed the held media mutex"
            );
            assert_eq!(after, Some((2, start + crate::HEARTBEAT)));
            before
        });
        assert_eq!(s.socket.local_addr().unwrap().port(), 0);
        assert!(s.socket.peer_addr().is_err());
        assert!(s.tx_thread.get().is_none());
        assert_eq!(
            before_release,
            Some((2, start + crate::HEARTBEAT)),
            "known-due heartbeat remained blocked after the sender observed media contention"
        );
    }
}

#[test]
fn completed_offer_settles_once_with_its_original_time_after_contention() {
    for accepted in [false, true] {
        let (state, now) = sender();
        state.request(42, MediaAction::Next, now).unwrap();
        let mut held = None;
        state.try_transmit([1; 16], now, |kind, _| {
            assert_eq!(kind, Kind::MediaCommand);
            held = Some(state.data.lock().unwrap());
            accepted
        });
        let data = held.as_ref().unwrap();
        assert_eq!(data.pending_offers.len(), 1);
        assert!(data.outbound[0].offer == CommandOffer::InFlight);
        assert_eq!(
            data.pending_offers[0].result.load(Ordering::Acquire),
            if accepted { 2 } else { 1 }
        );
        drop(held);
        let later = now + Duration::from_millis(20);
        state.sender_wait_time(later);
        let first = {
            let data = state.data.lock().unwrap();
            assert!(data.pending_offers.is_empty());
            assert_eq!(data.outbound[0].last_sent, accepted.then_some(now));
            if !accepted {
                assert!(data.outbound[0].offer == CommandOffer::RefusedUntil(now + COMMAND_RETRY));
            }
            (data.outbound[0].last_sent, data.outbound[0].retry_at())
        };
        state.sender_wait_time(later);
        let data = state.data.lock().unwrap();
        assert_eq!(
            (data.outbound[0].last_sent, data.outbound[0].retry_at()),
            first
        );
    }
}

#[test]
fn unresolved_offer_allows_lane_yield_and_successor_ack() {
    let (state, now) = sender();
    state.request(42, MediaAction::Next, now).unwrap();
    state.request(42, MediaAction::SeekForward, now).unwrap();
    let yielded = now + COMMAND_TIMEOUT / 2;
    state.try_transmit([1; 16], now, |kind, old| {
        assert_eq!(kind, Kind::MediaCommand);
        state.try_transmit([1; 16], yielded, |kind, successor| {
            assert_eq!(
                (kind, successor[12]),
                (Kind::MediaCommand, MediaAction::SeekForward as u8)
            );
            assert_ne!(&old[..8], &successor[..8]);
            applied(&state, successor, yielded);
            true
        });
        false
    });
    let data = state.data.lock().unwrap();
    assert!(data.pending_offers.is_empty());
    assert!(data.waiting_for_ack.is_empty() && data.outbound.is_empty());
    assert_eq!(data.status, MediaActionStatus::TimedOut);
}

#[test]
fn legacy_service_settles_old_ack_without_rearming_after_same_peer_rebind() {
    let (remote, now) = sender();
    remote.request(42, MediaAction::Next, now).unwrap();
    let mut command = Vec::new();
    remote.try_transmit([1; 16], now, |kind, bytes| {
        assert_eq!(kind, Kind::MediaCommand);
        command.extend_from_slice(bytes);
        true
    });
    let host = MediaState::default();
    host.bind_peer(Some([2; 16]));
    host.publish(vec![player(42, "A")]).unwrap();
    host.receive_at(Kind::MediaCommand, &command, now);
    let request = host.take(now).unwrap();
    host.complete_at(request.request_id, MediaControlResult::Applied, now);
    let mut held = None;
    host.try_transmit([2; 16], now, |kind, _| {
        assert_eq!(kind, Kind::MediaAck);
        host.bind_peer(None);
        host.bind_peer(Some([2; 16]));
        held = Some(host.data.lock().unwrap());
        false
    });
    assert!(held.as_ref().unwrap().inbound[0].ack.in_flight);
    drop(held);
    host.transmit([2; 16], now, |kind, _| {
        assert_ne!(kind, Kind::MediaAck, "old refusal must not rearm its ACK");
        true
    });
    {
        let data = host.data.lock().unwrap();
        assert!(data.pending_offers.is_empty());
        assert!(!data.inbound[0].ack.in_flight);
    }
    host.receive_at(Kind::MediaCommand, &command, now);
    let mut replayed = false;
    host.try_transmit([2; 16], now, |kind, _| {
        assert_eq!(kind, Kind::MediaAck);
        replayed = true;
        true
    });
    assert!(
        replayed,
        "a later duplicate must not remain stuck behind the old in-flight claim"
    );
}

#[test]
fn full_completion_storage_preserves_control_and_has_positive_wakes() {
    let (state, now) = sender();
    state.request(42, MediaAction::Next, now).unwrap();
    let class = {
        let mut data = state.data.lock().unwrap();
        for index in 0..MAX_PENDING_OFFERS {
            data.pending_offers.push(PendingOffer {
                token: ControlToken::Command {
                    id: u64::MAX - index as u64,
                    first: true,
                },
                offered_at: now,
                result: Arc::new(AtomicU8::new(0)),
            });
        }
        data.snapshots.advertise_state = true;
        data.next_control_class as u8
    };
    let mut independent = None;
    state.try_transmit([1; 16], now, |kind, _| {
        independent = Some(kind);
        true
    });
    assert_eq!(independent, Some(Kind::MediaStateCapability));
    let wait = state.sender_wait_time(now);
    assert!(wait > Duration::ZERO && wait <= MEDIA_CONTENTION_RECHECK);
    let data = state.data.lock().unwrap();
    assert_eq!(data.pending_offers.len(), MAX_PENDING_OFFERS);
    assert_eq!(data.next_control_class as u8, class);
    assert!(data.outbound[0].offer == CommandOffer::Ready);
}

#[test]
fn uncontended_idle_wait_and_artwork_service_are_unchanged() {
    let state = MediaState::default();
    let now = Instant::now();
    assert_eq!(
        state.sender_wait_time(now),
        state.wait_time(now).min(state.artwork_wait_time(now))
    );
    state.bind_peer(Some([1; 16]));
    let now = Instant::now();
    let mut first = Vec::new();
    state.try_transmit_artwork([1; 16], now, |kind, bytes| {
        first.push((kind, bytes.to_vec()));
        true
    });
    assert_eq!(first.len(), 1);
    assert_eq!(
        state.sender_wait_time(now),
        state.wait_time(now).min(state.artwork_wait_time(now))
    );
    let held = state.data.lock().unwrap();
    assert_eq!(state.sender_wait_time(now), MEDIA_CONTENTION_RECHECK);
    state.try_transmit_artwork([1; 16], now, |_, _| panic!("held artwork must yield"));
    drop(held);
}

#[test]
fn heartbeat_crossed_during_capture_runs_before_another_batch_and_reanchors() {
    let start = Instant::now();
    let shared = inert_sender(start);
    let s = &shared;
    assert_eq!(s.socket.local_addr().unwrap().port(), 0);
    assert!(s.socket.peer_addr().is_err());
    assert!(s.tx_thread.get().is_none());
    let crossed_at = start + crate::HEARTBEAT * 2 + Duration::from_millis(1);
    let following = crossed_at + crate::HEARTBEAT;
    let edge = following - Duration::from_nanos(1);
    let now = Cell::new(start);
    let pings = Cell::new(0usize);
    let primaries = Cell::new(0usize);
    let second_ping = Cell::new(None);
    let third_ping = Cell::new(None);
    let waits = Cell::new(0usize);
    let reads = Cell::new(0usize);
    let frame: [i16; crate::codec::FRAME_SAMPLES] = std::array::from_fn(|index| {
        if (index / crate::CHANNELS) % 16 < 8 { 2000 } else { -2000 }
    });
    let enqueue = || {
        assert_eq!(
            s.capture.push_interleaved_with::<{ crate::CHANNELS }>(&frame, |_, _| {}),
            frame.len(),
            "the inert queue must admit the next complete capture unit"
        );
    };
    crate::transmit_with_clock(
        s,
        crate::codec::PrimaryEncoder::new().unwrap(),
        |_, kind, _, _| {
            if kind == Kind::Ping {
                pings.set(pings.get() + 1);
                match pings.get() {
                    1 => {
                        assert_eq!(now.get(), start);
                        assert_eq!(primaries.get(), 0);
                        // Establish the first regular deadline before any capture.
                        enqueue();
                        now.set(start + crate::HEARTBEAT - Duration::from_millis(1));
                    }
                    2 => second_ping.set(Some((primaries.get(), now.get()))),
                    3 => {
                        third_ping.set(Some(now.get()));
                        s.stopped.store(true, Ordering::Release);
                    }
                    _ => panic!("unexpected extra heartbeat"),
                }
            } else if kind == Kind::Lc3Audio {
                primaries.set(primaries.get() + 1);
                assert!(primaries.get() <= 24, "capture schedule did not finish");
                if primaries.get() == 1 {
                    assert_eq!(pings.get(), 1);
                    // The due crossing happens inside accepted capture work.
                    // Later handoffs consume no additional virtual time.
                    now.set(crossed_at);
                }
                if pings.get() == 1 && primaries.get() < 16 {
                    enqueue();
                }
            }
            true
        },
        |_, _, _| true,
        || {
            reads.set(reads.get() + 1);
            assert!(reads.get() <= 4096, "sender did not reach a bounded decision");
            now.get()
        },
        |delay| {
            if s.stopped.load(Ordering::Acquire) { return; }
            assert_eq!(pings.get(), 2, "sender slept before the crossed heartbeat");
            match waits.get() {
                0 => {
                    assert_eq!(now.get(), crossed_at);
                    now.set(edge);
                }
                1 => {
                    assert_eq!(now.get(), edge);
                    assert_eq!(delay, Duration::from_nanos(1));
                    now.set(following);
                }
                _ => panic!("unexpected extra sender wait"),
            }
            waits.set(waits.get() + 1);
        },
        true,
    );
    assert_eq!(s.socket.local_addr().unwrap().port(), 0);
    assert!(s.socket.peer_addr().is_err());
    assert!(s.tx_thread.get().is_none());
    assert_eq!(second_ping.get().map(|(_, at)| at), Some(crossed_at));
    assert_eq!(third_ping.get(), Some(following));
    assert_eq!(waits.get(), 2);
    assert_eq!(
        second_ping.get().map(|(count, _)| count),
        Some(8),
        "due heartbeat waited for another capture batch"
    );
}
