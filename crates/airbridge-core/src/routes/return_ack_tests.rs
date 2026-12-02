//! A transaction outcome is independent of ordinary authenticated receive
//! liveness. The application and the replay window each consume their own state.
use super::*;
use crate::tests::primary_return_blackout::with_control_clock;
use crate::{codec, wire, Config, EvidenceTime, Mode, PairingKey, Peer, Receiver, Session, Wire, CHANNELS};
use std::sync::atomic::Ordering;

fn seal(remote: &Wire, kind: Kind, body: &[u8]) -> Vec<u8> {
    let mut buf = [0; wire::MAX_WIRE_FRAME];
    remote.seal(kind, body, &mut buf).unwrap().to_vec()
}
fn receive(
    rx: &mut Receiver,
    s: &crate::Shared,
    peer: Peer,
    at: EvidenceTime,
    mut bytes: Vec<u8>,
) -> u64 {
    let frame = s.wire.open(&mut bytes).unwrap();
    let nonce = frame.nonce_sequence;
    rx.handle_received(s, peer.addr, frame, at, Some(at.active));
    nonce
}
fn bound() -> (Session, Wire, Receiver, Peer, Instant) {
    let addr = "127.0.0.1:0".parse().unwrap();
    let key = PairingKey::generate().unwrap();
    let remote = Wire::new(&key, false).unwrap();
    let session = Session::start(Config {
        bind: addr,
        mode: Mode::Host,
        key,
    })
    .unwrap();
    session.shutdown();
    let s = &session.inner;
    s.stopped.store(false, Ordering::Release);
    let base = Instant::now();
    let mut rx = Receiver {
        activity: Default::default(),
        peer: None,
        pending: None,
        established_retry: None,
        last_seen: base,
        replay: Default::default(),
        first_counter: 0,
        latest_bound_counter: 0,
        expired_peer: None,
        feedback_counter: 0,
        opus: codec::Playback::new(codec::PrimaryDecoder::new().unwrap(), base),
        quality: Default::default(),
        returns: Default::default(),
    };
    let mut hello = seal(&remote, Kind::Hello, &[]);
    let initial = s.wire.open(&mut hello).unwrap();
    let peer = Peer {
        addr,
        epoch: initial.epoch,
    };
    rx.connect(s, peer, initial.nonce_sequence, || {});
    receive(
        &mut rx,
        s,
        peer,
        EvidenceTime::model(base),
        seal(&remote, Kind::Pong, &u64::MAX.to_le_bytes()),
    );
    (session, remote, rx, peer, base)
}

fn enter(rx: &mut Receiver, s: &crate::Shared, base: Instant) {
    let t = |ms| EvidenceTime::model(base + Duration::from_millis(ms));
    let scope = s.return_scope(
        rx.returns.generation,
        s.capture_source.load(Ordering::Acquire),
    );
    s.return_path.primary(scope, t(2999));
    rx.return_tick_with(s, t(3000), || t(3000));
    assert!(s.return_path.unconfirmed());
}

#[test]
fn ordinary_ingress_counts_delayed_pre_entry_and_reordered_results_even_without_a_new_handoff() {
    let (session, remote, mut rx, peer, base) = bound();
    let s = &session.inner;
    let t = |ms| EvidenceTime::model(base + Duration::from_millis(ms));
    s.routes
        .request(
            AudioRoute::Receive,
            AudioRouteIntent::StartLive,
            t(100).active,
        )
        .unwrap();
    let mut sent = vec![];
    s.routes.transmit(peer.epoch, t(110).active, |kind, body| {
        s.send_with_retry(peer.addr, kind, body, None, |sealed| {
            sent.extend_from_slice(sealed);
            Ok(sealed.len())
        })
    });
    let request = remote.open(&mut sent).unwrap();
    assert_eq!(request.kind, Kind::AudioRouteRequest);
    let mut result = <[u8; MESSAGE_BYTES]>::try_from(request.payload).unwrap();
    result[9] = 1;
    let delayed = seal(&remote, Kind::AudioRouteAck, &result);
    let unrelated = seal(&remote, Kind::MediaAck, &[0; 9]);
    enter(&mut rx, s, base);
    // A later unrelated authenticated result is valid receive activity even
    // if the application has no transaction to complete. The outstanding
    // pre-entry result then arrives inside replay while a retry is in flight.
    let higher = receive(&mut rx, s, peer, t(3890), unrelated);
    assert_eq!(rx.last_seen, t(3890).active);
    let mut attempts = 0;
    s.routes.transmit(peer.epoch, t(3900).active, |kind, _| {
        assert_eq!(kind, Kind::AudioRouteRequest);
        attempts += 1;
        let lower = receive(&mut rx, s, peer, t(3900), delayed.clone());
        assert_eq!(lower + 1, higher);
        false
    });
    assert_eq!(attempts, 1);
    assert_eq!(
        session.audio_route_status(AudioRoute::Receive),
        AudioRouteStatus::Applied
    );
    assert_eq!(rx.last_seen, t(3900).active);
    receive(&mut rx, s, peer, t(4200), delayed);
    assert_eq!(rx.last_seen, t(3900).active);
    result[9] = 0;
    receive(
        &mut rx,
        s,
        peer,
        t(4500),
        seal(&remote, Kind::AudioRouteAck, &result),
    );
    assert_eq!(rx.last_seen, t(4500).active);
    assert_eq!(session.stats().peer, Some(peer.addr));
    assert!(session.stats().return_unconfirmed);
    assert!(session.stats().rtt_ms.is_none());
    rx.return_tick_with(s, t(7499), || t(7499));
    assert_eq!(session.stats().peer, Some(peer.addr));
    rx.return_tick_with(s, t(7500), || t(7500));
    assert!(session.stats().peer.is_none());
}

#[test]
fn spent_normal_deadline_drains_duplicates_before_fresh_ingress_but_bonus_cutoff_is_strict() {
    for spent in [false, true] {
        let (session, remote, mut rx, peer, base) = bound();
        let s = &session.inner;
        let t = |ms| EvidenceTime::model(base + Duration::from_millis(ms));
        enter(&mut rx, s, base);
        let old = seal(&remote, Kind::MediaAck, &[0; 9]);
        if spent {
            receive(&mut rx, s, peer, t(3300), old.clone());
        }
        let due = if spent { 6301 } else { 4050 };
        let mut queue = std::collections::VecDeque::new();
        if spent {
            queue.push_back(old);
        }
        queue.push_back(seal(&remote, Kind::MediaAck, &[0; 9]));
        with_control_clock(t(due).active, || {
            if rx.returns.poll_before_drain(t(due)) {
                rx.return_tick(s, t(due));
            }
            if rx.expiry_due(t(due).active) {
                rx.check_liveness(
                    s,
                    t(due).active,
                    |r| {
                        let mut bytes = queue.pop_front().unwrap();
                        let frame = s.wire.open(&mut bytes).unwrap();
                        r.handle_liveness_received(s, Some((peer.addr, frame)), t(due))
                    },
                    || t(due).active,
                );
            }
        });
        if spent {
            assert!(queue.is_empty());
            assert_eq!(rx.peer, Some(peer));
            assert_eq!(rx.last_seen, t(due).active);
            assert!(session.stats().return_unconfirmed);
        } else {
            assert_eq!(queue.len(), 1);
            assert!(rx.peer.is_none());
        }
    }
}

#[test]
fn capture_change_before_ingress_preserves_the_original_strict_probe_cutoff() {
    for arrival in [4049, 4050] {
        let (session, remote, mut rx, peer, base) = bound();
        let s = &session.inner;
        let t = |ms| EvidenceTime::model(base + Duration::from_millis(ms));
        enter(&mut rx, s, base);
        let previous = s.rtt_evidence.begin(rx.returns.generation, 37, t(3500));
        s.rtt_evidence.complete(previous, true);
        let source = s.capture_source.fetch_add(1, Ordering::AcqRel) + 1;
        let scope = s.return_scope(rx.returns.generation, source);
        rx.return_tick_with(s, t(3700), || t(3700));
        assert_eq!(rx.peer, Some(peer));
        assert!(!s.return_path.take_nudge(scope, || t(3700)));
        s.rtt_evidence.pong(scope.generation, 37, t(3800), 300_000);
        rx.return_tick_with(s, t(3800), || t(3800));
        assert!(s.return_path.unconfirmed());
        receive(
            &mut rx,
            s,
            peer,
            t(arrival),
            seal(&remote, Kind::MediaAck, &[0; 9]),
        );
        assert_eq!(rx.peer.is_some(), arrival == 4049);
        if arrival == 4049 {
            rx.return_tick_with(s, t(4051), || t(4051));
            assert_eq!(rx.last_seen, t(arrival).active);
            assert!(s.return_path.unconfirmed());
        }
    }
}

#[test]
fn earlier_post_entry_echo_can_confirm_after_newer_ingress_without_backdating_the_receive_timer() {
    let (session, remote, mut rx, peer, base) = bound();
    let s = &session.inner;
    let t = |ms| EvidenceTime::model(base + Duration::from_millis(ms));
    enter(&mut rx, s, base);
    let generation = rx.returns.generation;
    let older = s.rtt_evidence.begin(generation, 20, t(3100));
    s.rtt_evidence.pong(generation, 20, t(3110), 10000);
    receive(
        &mut rx,
        s,
        peer,
        t(3320),
        seal(&remote, Kind::MediaAck, &[0; 9]),
    );
    let newer = s.rtt_evidence.begin(generation, 30, t(3330));
    s.rtt_evidence.complete(newer, true);
    s.rtt_evidence
        .pong_with_echo(generation, 30, t(3340), 10000, None);
    rx.return_tick_with(s, t(3340), || t(3340));
    assert!(s.return_path.unconfirmed());
    s.rtt_evidence.complete(older, true);
    rx.return_tick_with(s, t(3350), || t(3350));
    assert!(!s.return_path.unconfirmed());
    assert_eq!(session.stats().rtt_ms, Some(10.0));
    assert_eq!(rx.last_seen, t(3320).active);
}

#[test]
fn spent_receive_with_unknown_age_preserves_stock_timer_but_cannot_confirm_the_echo() {
    let (session, remote, mut rx, peer, base) = bound();
    let s = &session.inner;
    let t = |ms| EvidenceTime::model(base + Duration::from_millis(ms));
    enter(&mut rx, s, base);
    receive(
        &mut rx,
        s,
        peer,
        t(3300),
        seal(&remote, Kind::MediaAck, &[0; 9]),
    );
    let mut datagram = seal(&remote, Kind::MediaAck, &[0; 9]);
    let frame = s.wire.open(&mut datagram).unwrap();
    let unknown = EvidenceTime {
        age: None,
        ..t(3400)
    };
    rx.handle_received(s, peer.addr, frame, unknown, Some(t(3410).active));
    assert_eq!(rx.last_seen, t(3410).active);
    let generation = rx.returns.generation;
    let probe = s.rtt_evidence.begin(generation, 73, t(3420));
    s.rtt_evidence.complete(probe, true);
    s.rtt_evidence.pong(generation, 73, t(3430), 10000);
    rx.return_tick_with(s, t(3440), || EvidenceTime {
        age: None,
        ..t(3440)
    });
    assert!(s.return_path.unconfirmed());
    let suspended = t(3441).with_age(t(35000).age.unwrap());
    rx.return_tick_with(s, suspended, || suspended);
    assert_eq!(session.stats().peer, Some(peer.addr));
    assert!(session.stats().rtt_ms.is_none());
    rx.return_tick_with(s, t(6410), || t(6410));
    assert!(session.stats().peer.is_none());
}

#[test]
fn admitted_pong_keeps_the_link_when_only_the_measurement_bracket_failed() {
    let (session, remote, mut rx, peer, base) = bound();
    let s = &session.inner;
    let t = |ms| EvidenceTime::model(base + Duration::from_millis(ms));
    enter(&mut rx, s, base);
    let unpaired = EvidenceTime {
        age: None,
        uncertainty: Duration::MAX,
        ..t(3500)
    };
    let generation = rx.returns.generation;
    rx.return_tick_with(s, unpaired, || unpaired);
    assert_eq!(s.current_peer(), Some(peer));
    assert!(!rx.returns.episode.unwrap().has_recovered());

    let pong = seal(&remote, Kind::Pong, &u64::MAX.to_le_bytes());
    receive(&mut rx, s, peer, unpaired, pong.clone());
    assert!(rx.returns.episode.unwrap().has_recovered());
    assert_eq!(rx.last_seen, t(3500).active);
    assert!(session.stats().return_unconfirmed);
    assert!(session.stats().rtt_ms.is_none());

    // Fresh ordinary ingress renewed the active timer. This replay cannot.
    receive(&mut rx, s, peer, t(6200), pong);
    rx.return_tick_with(s, t(6499), || t(6499));
    assert_eq!(s.current_peer(), Some(peer));
    assert_eq!(rx.returns.generation, generation);
    rx.return_tick_with(s, t(6500), || t(6500));
    assert!(s.current_peer().is_none());
}

#[test]
fn explicit_stop_or_retirement_wins_a_pending_timeout_publication() {
    for stopped in [false, true] {
        let (session, _remote, mut rx, peer, base) = bound();
        let s = &session.inner;
        let t = |ms| EvidenceTime::model(base + Duration::from_millis(ms));
        enter(&mut rx, s, base);
        let generation = rx.returns.generation;
        if stopped {
            s.stopped.store(true, Ordering::Release);
        } else {
            s.peer.lock().unwrap().retired_unbound = true;
        }
        rx.return_tick_with(s, t(4050), || t(4050));
        assert_eq!(s.current_peer(), Some(peer));
        assert!(rx.expired_peer.is_none());
        assert_eq!(
            s.audio_evidence.link_generation.load(Ordering::Acquire),
            generation
        );
        s.set_peer(None);
        assert!(s.current_peer().is_none());
    }
}

fn continue_on_socket(rx: &mut Receiver, session: &Session, base: Instant, audible: bool) -> crate::return_probe::Scope {
    session.enable_same_socket_continuation();
    let s = &session.inner;
    let t = |ms| EvidenceTime::model(base + Duration::from_millis(ms));
    enter(rx, s, base);
    let scope = s.return_scope(rx.returns.generation, s.capture_source.load(Ordering::Acquire));
    if audible {
        s.return_path.primary(scope, t(4049));
    }
    rx.return_tick_with(s, t(4050), || t(4050));
    assert!(s.return_path.recovering(scope.generation));
    scope
}

#[test]
fn idle_capture_cannot_join_a_control_only_continuation() {
    let (session, remote, mut rx, peer, base) = bound();
    let s = &session.inner;
    let t = |ms| EvidenceTime::model(base + Duration::from_millis(ms));
    let scope = continue_on_socket(&mut rx, &session, base, false);
    assert!(s.return_path.recovery_live(scope.generation, t(4050)));
    assert!(!s.return_path.permits_capture(scope, || t(4051)));
    with_control_clock(t(4051).active, || {
        assert_eq!(session.push_capture(&[100; codec::FRAME_SAMPLES]), 0);
    });
    assert_eq!(s.capture.len(), 0);
    receive(&mut rx, s, peer, t(7000), seal(&remote, Kind::MediaAck, &[0; 9]));
    assert_eq!(rx.last_seen, t(7000).active);
    assert!(session.stats().return_unconfirmed);
    rx.return_tick_with(s, t(7349), || t(7349));
    assert_eq!(session.stats().peer, Some(peer.addr));
    let deadline = t(7349).with_age(t(7350).age.unwrap());
    rx.return_tick_with(s, deadline, || deadline);
    assert!(session.stats().peer.is_none());
}

#[test]
fn only_the_late_exact_pong_confirms_the_old_generation_after_the_probe() {
    let (session, remote, mut rx, peer, base) = bound();
    let s = &session.inner;
    let t = |ms| EvidenceTime::model(base + Duration::from_millis(ms));
    let old_send = (base - Duration::from_millis(1)).max(s.start);
    let old_cookie = old_send.duration_since(s.start).as_micros() as u64;
    let old_token = s.rtt_evidence.begin(rx.returns.generation, old_cookie, EvidenceTime::model(old_send));
    s.rtt_evidence.complete(old_token, true);
    let replay = seal(&remote, Kind::Pong, &(old_cookie | crate::PING_CAPABILITIES).to_le_bytes());
    receive(&mut rx, s, peer, t(0), replay.clone());
    assert!(session.stats().rtt_ms.is_some());
    let scope = continue_on_socket(&mut rx, &session, base, true);
    receive(&mut rx, s, peer, t(4500), replay);
    assert_eq!(rx.last_seen, t(0).active);
    assert!(session.stats().return_unconfirmed);
    let sent = t(4500);
    let cookie = sent.active.duration_since(s.start).as_micros() as u64;
    let token = s.rtt_evidence.begin(scope.generation, cookie, sent);
    s.rtt_evidence.complete(token, true);
    let pong = seal(&remote, Kind::Pong, &(cookie | crate::PING_CAPABILITIES).to_le_bytes());
    with_control_clock(t(4510).active, || receive(&mut rx, s, peer, t(4510), pong));
    assert!(!session.stats().return_unconfirmed);
    assert_eq!(session.stats().rtt_ms, Some(10.0));
    assert_eq!(session.stats().peer, Some(peer.addr));
    assert_eq!(rx.returns.generation, scope.generation);
}

#[test]
fn same_socket_proof_cannot_publish_on_a_replaced_scope_or_at_the_commit_limit() {
    for (commit_ms, replace_source) in [(7349, false), (7350, false), (7349, true)] {
        let (session, _remote, mut rx, peer, base) = bound();
        let s = &session.inner;
        let t = |ms| EvidenceTime::model(base + Duration::from_millis(ms));
        let scope = continue_on_socket(&mut rx, &session, base, true);
        if replace_source {
            session.retire_capture_source();
        }
        let mut announced = false;
        // Handshake dispatch was on time. The peer publication clock is sampled
        // separately, after taking its ownership and capture locks.
        assert!(s.return_path.recovery_live(scope.generation, t(7348)));
        with_control_clock(t(commit_ms).active, || {
            rx.connect(s, peer, rx.latest_bound_counter + 1, || announced = true);
        });
        let valid = commit_ms == 7349 && !replace_source;
        assert_eq!(announced, valid);
        assert_eq!(rx.returns.generation != scope.generation, valid);
        assert_eq!(session.stats().return_unconfirmed, !valid);
    }
}

#[test]
fn same_socket_commit_retires_queued_pcm_on_revocation_or_queue_expiry() {
    for revoked in [true, false] {
        let (session, _remote, mut rx, peer, base) = bound();
        let s = &session.inner;
        let t = |ms| EvidenceTime::model(base + Duration::from_millis(ms));
        let scope = continue_on_socket(&mut rx, &session, base, true);
        let pcm = [100; codec::FRAME_SAMPLES];
        with_control_clock(t(4051).active, || assert_eq!(session.push_capture(&pcm), pcm.len()));
        let dropped = s.dropped_capture.load(Ordering::Acquire);
        if revoked {
            session.revoke_capture_handoff();
        } else {
            s.capture_expired.store(true, Ordering::Release);
        }
        with_control_clock(t(4052).active, || {
            rx.connect(s, peer, rx.latest_bound_counter + 1, || {});
        });
        assert_ne!(rx.returns.generation, scope.generation);
        assert_eq!(s.capture.read_position(), s.capture.write_position());
        assert_eq!(s.dropped_capture.load(Ordering::Acquire) - dropped, (pcm.len() / CHANNELS) as u64);
        if revoked {
            with_control_clock(t(4053).active, || assert_eq!(session.push_capture(&pcm), 0));
        }
    }
}

#[test]
fn same_socket_commit_at_the_grant_cutoff_cannot_give_queued_pcm_to_a_new_generation() {
    let (session, _remote, mut rx, peer, base) = bound();
    let s = &session.inner;
    let t = |ms| EvidenceTime::model(base + Duration::from_millis(ms));
    let scope = continue_on_socket(&mut rx, &session, base, true);
    s.return_path.primary(scope, t(7349));
    let pcm = [100; codec::FRAME_SAMPLES];
    with_control_clock(t(7349).active, || {
        assert_eq!(session.push_capture(&pcm), pcm.len());
    });
    with_control_clock(t(7350).active, || {
        rx.connect(s, peer, rx.latest_bound_counter + 1, || panic!("expired grant cannot rebind"));
        assert_eq!(session.push_capture(&pcm), 0);
    });
    assert_eq!(rx.returns.generation, scope.generation);
    rx.return_tick_with(s, t(7350), || t(7350));
    assert!(session.stats().peer.is_none());
    assert_eq!(s.capture.read_position(), s.capture.write_position());
}

#[test]
fn local_capture_revocation_and_authenticated_goodbye_fence_the_incumbent() {
    for action in ["send off", "permission stop", "source replacement", "goodbye", "disconnect"] {
        let (session, remote, mut rx, peer, base) = bound();
        let s = &session.inner;
        let t = |ms| EvidenceTime::model(base + Duration::from_millis(ms));
        let scope = continue_on_socket(&mut rx, &session, base, true);
        with_control_clock(t(4051).active, || {
            assert_eq!(session.push_capture(&[100; codec::FRAME_SAMPLES]), codec::FRAME_SAMPLES);
        });
        match action {
            "send off" | "permission stop" => session.revoke_capture_handoff(),
            "source replacement" => session.retire_capture_source(),
            "goodbye" => {
                receive(&mut rx, s, peer, t(4052), seal(&remote, Kind::Goodbye, &[]));
                assert!(session.stats().remote_disconnected);
            }
            "disconnect" => s.stopped.store(true, Ordering::Release),
            _ => unreachable!(),
        }
        with_control_clock(t(4053).active, || {
            assert_eq!(session.push_capture(&[100; codec::FRAME_SAMPLES]), 0, "{action}");
        });
        match action {
            "send off" | "permission stop" => {
                assert!(!s.return_path.permits_capture(scope, || t(4053)), "{action}");
            }
            "source replacement" => {
                let replacement = s.return_scope(scope.generation, s.capture_source.load(Ordering::Acquire));
                assert_ne!(replacement, scope);
                assert!(!s.return_path.permits_capture(replacement, || t(4053)));
            }
            _ => assert!(s.stopped.load(Ordering::Acquire)),
        }
    }
}

fn feed_current_audio(
    session: &Session,
    remote: &Wire,
    rx: &mut Receiver,
    peer: Peer,
    base: Instant,
    first_ms: u64,
    ingress_lag_ms: u64,
    sequence: std::ops::Range<u64>,
    encoder: &mut codec::PrimaryEncoder,
) -> Vec<u8> {
    let mut latest = Vec::new();
    let encoding = codec::PrimaryEncoding::new(64_000, 1);
    for (index, sequence) in sequence.enumerate() {
        let at = EvidenceTime::model(base + Duration::from_millis(first_ms + index as u64 * 10));
        let pcm = [2200; codec::FRAME_SAMPLES];
        let mut bytes = [0; codec::MAX_PACKET];
        let size = encoder.encode(&pcm, encoding, &mut bytes).unwrap();
        let header = codec::typed_header(sequence, true, 1, encoding.format, false);
        latest = seal(remote, Kind::Lc3Audio, &[&header[..], &bytes[..size]].concat());
        with_control_clock(at.active, || {
            let s = &session.inner;
            let mut bytes = latest.clone();
            let frame = s.wire.open(&mut bytes).unwrap();
            let ingress = EvidenceTime::model(at.active - Duration::from_millis(ingress_lag_ms));
            rx.handle_received(s, peer.addr, frame, ingress, Some(at.active));
            rx.schedule_opus(s, at.active);
        });
        let mut output = [0; 240 * CHANNELS];
        session.pull_playback(&mut output);
    }
    latest
}

#[test]
fn current_native_output_keeps_receiving_after_outgoing_grant_expires() {
    let (session, remote, mut rx, peer, base) = bound();
    let s = &session.inner;
    let t = |ms| EvidenceTime::model(base + Duration::from_millis(ms));
    let scope = continue_on_socket(&mut rx, &session, base, true);
    let owner = session.prepare_playback_owner().unwrap();
    owner.activate();
    let mut encoder = codec::PrimaryEncoder::new().unwrap();
    let duplicate = feed_current_audio(&session, &remote, &mut rx, peer, base, 7110, 0, 0..23, &mut encoder);
    assert!(rx.returns.native_original.is_some());
    let route = s.playout.recovery_epoch();
    let floor = s.playback_floor.load(Ordering::Acquire);
    let first_counter = rx.first_counter;
    let media_scope = session.remote_media_with_peer_revision().0.unwrap();
    let pcm = [100; codec::FRAME_SAMPLES - 2 * CHANNELS];
    s.return_path.primary(scope, t(7349));
    with_control_clock(t(7349).active, || assert_eq!(session.push_capture(&pcm), pcm.len()));
    let before = s.audio_evidence.original_frames.load(Ordering::Acquire);
    let mut output = [0; 240 * CHANNELS];
    let write = s.playback.write_cursor();
    let prior_dropped = s.dropped_capture.load(Ordering::Acquire);

    rx.return_tick_with(s, t(7350), || t(7350));
    let stats = session.stats();
    assert!(stats.receive_only && stats.return_unconfirmed && stats.rtt_ms.is_none());
    assert!(session.is_receive_only() && !session.has_authenticated_peer());
    assert_eq!(session.try_soft_timeout_state(), Some(crate::SoftTimeoutState::Keep));
    assert_eq!(stats.peer, Some(peer.addr));
    assert_eq!(rx.first_counter, first_counter);
    assert_eq!(rx.returns.generation, scope.generation);
    assert_eq!(s.playout.recovery_epoch(), route);
    assert_eq!(s.playback_floor.load(Ordering::Acquire), floor);
    assert_eq!(s.playback.write_cursor(), write);
    assert_eq!(session.remote_media_with_peer_revision().0, Some(media_scope));
    assert_eq!(s.capture.read_position(), s.capture.write_position());
    assert_eq!(s.dropped_capture.load(Ordering::Acquire) - prior_dropped,
        (pcm.len() / CHANNELS) as u64);
    assert_eq!(session.push_capture(&pcm), 0);
    assert!(session.request_audio_route(AudioRoute::Send, AudioRouteIntent::StartLive).is_err());

    let last_native = rx.returns.native_original.unwrap().received.active;
    with_control_clock(t(7351).active, || {
        receive(&mut rx, s, peer, t(7351), duplicate);
        receive(&mut rx, s, peer, t(7351), seal(&remote, Kind::AudioRouteRequest,
            &packet(1, AudioRoute::Send, AudioRouteIntent::StartLive as u8)));
    });
    assert_eq!(rx.returns.native_original.unwrap().received.active, last_native);
    assert!(session.take_audio_route_requests().is_empty());
    feed_current_audio(&session, &remote, &mut rx, peer, base, 7360, 0, 23..33, &mut encoder);
    assert!(rx.returns.native_original.unwrap().received.active > last_native);
    assert!(s.audio_evidence.original_frames.load(Ordering::Acquire) > before);
    assert!(session.pull_playback(&mut output) > 0);
    assert!(output.iter().any(|sample| *sample != 0));
    receive(&mut rx, s, peer, t(7452), seal(&remote, Kind::AudioRouteRequest,
        &packet(2, AudioRoute::Send, AudioRouteIntent::StopLive as u8)));
    let requests = session.take_audio_route_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].intent, AudioRouteIntent::StopLive);
}

#[test]
fn absent_unstarted_revoked_replaced_or_stale_output_cannot_carry_the_receive_binding() {
    for state in ["absent", "opening", "revoked", "replaced", "route", "stale", "delayed", "suspended"] {
        let (session, remote, mut rx, peer, base) = bound();
        assert!(session.prepare_playback_owner().is_none());
        let s = &session.inner;
        let t = |ms| EvidenceTime::model(base + Duration::from_millis(ms));
        continue_on_socket(&mut rx, &session, base, false);
        let owner = (state != "absent").then(|| session.prepare_playback_owner().unwrap());
        if let Some(owner) = owner.as_ref().filter(|_| state != "opening") {
            owner.activate();
        }
        let first_ms = if state == "stale" { 4160 } else { 7100 };
        let ingress_lag = if state == "delayed" { 3_100 } else { 0 };
        feed_current_audio(&session, &remote, &mut rx, peer, base, first_ms, ingress_lag, 0..23,
            &mut codec::PrimaryEncoder::new().unwrap());
        assert!(s.audio_evidence.original_frames.load(Ordering::Acquire) > 0);
        assert_eq!(rx.returns.native_original.is_some(), !matches!(state, "absent" | "opening" | "delayed"));
        if let Some(owner) = owner.as_ref().filter(|_| state == "revoked") {
            owner.revoke();
            owner.activate();
        }
        let successor = (state == "replaced").then(|| session.prepare_playback_owner().unwrap());
        if let Some(successor) = &successor {
            successor.activate();
            owner.as_ref().unwrap().revoke();
        }
        if state == "route" {
            session.reset_playback();
        }
        let boundary = if state == "suspended" {
            t(7350).with_age(t(11000).age.unwrap())
        } else {
            t(7350)
        };
        rx.return_tick_with(s, boundary, || boundary);
        assert!(!session.is_receive_only(), "{state}");
        assert!(session.stats().peer.is_none(), "{state}");
    }
}

#[test]
fn retained_receive_owner_expires_and_goodbye_or_real_rebind_ends_its_custody() {
    for outcome in ["revoke", "stale", "goodbye", "rebind"] {
        let (session, remote, mut rx, peer, base) = bound();
        let s = &session.inner;
        let t = |ms| EvidenceTime::model(base + Duration::from_millis(ms));
        let scope = continue_on_socket(&mut rx, &session, base, false);
        let owner = session.prepare_playback_owner().unwrap();
        owner.activate();
        feed_current_audio(&session, &remote, &mut rx, peer, base, 7100, 0, 0..23,
            &mut codec::PrimaryEncoder::new().unwrap());
        rx.return_tick_with(s, t(7350), || t(7350));
        assert!(session.is_receive_only(), "{outcome}");
        let route = s.playout.recovery_epoch();
        let last = rx.returns.native_original.unwrap().received.active;
        match outcome {
            "revoke" => {
                owner.revoke();
                assert!(session.stats().peer.is_none());
                assert!(session.is_outgoing_paused());
                assert_eq!(session.pull_playback(&mut [8; 480 * CHANNELS]), 0);
                rx.return_tick_with(s, t(7351), || t(7351));
            }
            "stale" => {
                let later = EvidenceTime::model(last + crate::LINK_TIMEOUT);
                receive(&mut rx, s, peer, later, seal(&remote, Kind::Ping, &0u64.to_le_bytes()));
            }
            "goodbye" => {
                receive(&mut rx, s, peer, t(7351), seal(&remote, Kind::Goodbye, &[]));
                assert!(session.stats().remote_disconnected);
            }
            "rebind" => {
                with_control_clock(t(7351).active, || {
                    receive(&mut rx, s, peer, t(7351), seal(&remote, Kind::Hello, &[]));
                    let challenge = rx.pending.as_ref().unwrap().challenge;
                    let first = receive(&mut rx, s, peer, t(7352), seal(&remote, Kind::Confirm, &challenge));
                    assert_eq!(rx.first_counter, first);
                });
                assert_ne!(rx.returns.generation, scope.generation);
                assert!(rx.returns.native_original.is_none());
                assert!(session.has_authenticated_peer());
            }
            _ => unreachable!(),
        }
        assert!(!session.is_receive_only());
        assert_ne!(s.playout.recovery_epoch(), route);
        assert_eq!(session.stats().peer, (outcome == "rebind").then_some(peer.addr));
    }
}

#[test]
fn obsolete_retained_callback_silences_its_delivery_without_discarding_rebound_pcm() {
    let (session, remote, mut rx, peer, base) = bound();
    let s = &session.inner;
    let t = |ms| EvidenceTime::model(base + Duration::from_millis(ms));
    continue_on_socket(&mut rx, &session, base, false);
    let owner = session.prepare_playback_owner().unwrap();
    owner.activate();
    feed_current_audio(&session, &remote, &mut rx, peer, base, 7100, 0, 0..23,
        &mut codec::PrimaryEncoder::new().unwrap());
    rx.return_tick_with(s, t(7350), || t(7350));
    assert!(session.is_receive_only());
    // Rebind once the old callback starts reading. Successor PCM is held
    // until this specific callback finishes.
    let mut concurrent_floor = None;
    let mut pcm = [0; 96 * CHANNELS];
    let mut after = [0; 96 * CHANNELS];
    let old = with_control_clock(t(7351).active, || {
        session.consume_playback_supported::<true, _>(
            &mut pcm,
            true,
            None,
            |_, _, _, _| {
                if concurrent_floor.is_none() {
                    s.set_peer(Some(peer));
                    let floor = s.playback_floor.load(Ordering::Acquire);
                    assert!(!s.playback_owner.publication_ready());
                    assert_eq!(s.enqueue_playback(&[1700; codec::FRAME_SAMPLES]), 0);
                    concurrent_floor = Some(floor);
                }
            },
            |rendered, _| rendered.samples,
        )
    });
    let floor = concurrent_floor.expect("the actually rendered callback must race reset");
    assert_eq!(old, Some(0));
    assert!(pcm.iter().all(|&sample| sample == 0));
    let next_reader = crate::CallbackGuard::acquire_playback(s).unwrap();
    assert!(s.playback_owner.publication_ready(),
        "the next callback cannot keep the previous reader's fence alive");
    assert_eq!(s.enqueue_playback(&[1700; 2 * codec::FRAME_SAMPLES]), 2 * codec::FRAME_SAMPLES);
    drop(next_reader);
    assert_eq!(s.playback.write_cursor().wrapping_sub(floor), 2 * codec::FRAME_SAMPLES);
    assert!(session.pull_playback(&mut after) > 0);
    assert!(after.iter().any(|&sample| sample != 0));
}

#[test]
fn quiet_current_ingress_retains_receive_and_fresh_echo_restores_transport_in_place() {
    let (session, remote, mut rx, peer, base) = bound();
    let s = &session.inner;
    let t = |ms| EvidenceTime::model(base + Duration::from_millis(ms));
    let scope = continue_on_socket(&mut rx, &session, base, true);
    let owner = session.prepare_playback_owner().unwrap();
    owner.activate();
    feed_current_audio(&session, &remote, &mut rx, peer, base, 7100, 0, 0..23,
        &mut codec::PrimaryEncoder::new().unwrap());
    let probe = |ms| {
        let sent = t(ms);
        let cookie = sent.active.duration_since(s.start).as_micros() as u64;
        let token = s.rtt_evidence.begin(scope.generation, cookie, sent);
        s.rtt_evidence.complete(token, true);
        cookie
    };
    let old_cookie = probe(7349);
    rx.return_tick_with(s, t(7350), || t(7350));
    assert!(session.is_receive_only());

    let before = (s.playout.recovery_epoch(), s.playback_floor.load(Ordering::Acquire),
        s.playback.write_cursor(), rx.first_counter);
    let span = crate::silence_run::SilenceSpan {
        first: 23, end: 30, format: codec::PrimaryEncoding::new(64_000, 1).format, unit_bytes: 80,
    };
    let mut quiet = seal(&remote, Kind::SilenceSpan, &span.bytes());
    let quiet_frame = s.wire.open(&mut quiet).unwrap();
    let handled = EvidenceTime { age: None, ..t(8_000) };
    crate::tests::primary_return_blackout::with_evidence_time(handled, || {
        rx.handle_with_ingress(s, peer.addr, quiet_frame, t(8_000));
        assert!(session.is_receive_only());
    });
    assert_eq!(rx.returns.last.unwrap().active, t(8_000).active);
    for tick in [9_500, 11_000, 12_500] {
        with_control_clock(t(tick).active, || {
            receive(&mut rx, s, peer, t(tick), seal(&remote, Kind::Ping, &tick.to_le_bytes()));
            assert!(session.stats().receive_only && session.stats().rtt_ms.is_none());
        });
    }
    let old_pong = seal(&remote, Kind::Pong, &(old_cookie | crate::PING_CAPABILITIES).to_le_bytes());
    with_control_clock(t(12_510).active, || receive(&mut rx, s, peer, t(12_510), old_pong));
    assert!(session.is_receive_only());

    let cookie = probe(12_520);
    with_control_clock(t(12_525).active, || {
        receive(&mut rx, s, peer, t(12_525), seal(&remote, Kind::AudioRouteRequest,
            &packet(12, AudioRoute::Send, AudioRouteIntent::StopLive as u8)));
    });
    let pong = seal(&remote, Kind::Pong, &(cookie | crate::PING_CAPABILITIES).to_le_bytes());
    with_control_clock(t(12_530).active, || receive(&mut rx, s, peer, t(12_530), pong.clone()));
    assert!(session.is_receive_only(), "a current Stop must win over positive transport proof");
    session.revoke_capture_handoff();
    let stop = session.take_audio_route_requests().pop().unwrap();
    session.complete_audio_route_request(stop.request_id, AudioRouteResult::Applied);
    with_control_clock(t(12_535).active, || {
        receive(&mut rx, s, peer, t(12_535), pong);
        assert!(!session.is_receive_only() && session.has_authenticated_peer());
        assert_eq!(session.stats().rtt_ms, Some(10.0));
        assert_eq!(session.push_capture(&[100; codec::FRAME_SAMPLES]), 0);
    });
    assert_eq!(rx.returns.generation, scope.generation);
    assert_eq!((s.playout.recovery_epoch(), s.playback_floor.load(Ordering::Acquire),
        s.playback.write_cursor(), rx.first_counter), before);
}

#[test]
fn rebind_before_retained_callback_read_defers_successor_publication_once() {
    let (session, remote, mut rx, peer, base) = bound();
    let s = &session.inner;
    let t = |ms| EvidenceTime::model(base + Duration::from_millis(ms));
    continue_on_socket(&mut rx, &session, base, false);
    let owner = session.prepare_playback_owner().unwrap();
    owner.activate();
    feed_current_audio(&session, &remote, &mut rx, peer, base, 7100, 0, 0..23,
        &mut codec::PrimaryEncoder::new().unwrap());
    rx.return_tick_with(s, t(7350), || t(7350));
    crate::tests::primary_return_blackout::on_before_playback_read(move |s| {
        assert!(s.playback_reading.load(Ordering::Acquire));
        s.set_peer(Some(peer));
        assert!(!s.playback_owner.publication_ready());
        assert_eq!(s.enqueue_playback(&[1400; codec::FRAME_SAMPLES]), 0);
    });
    let mut pcm = [1; 240 * CHANNELS];
    assert_eq!(session.pull_playback(&mut pcm), 0);
    assert!(pcm.iter().all(|&sample| sample == 0));
    let next_callback = crate::CallbackGuard::acquire_playback(s).unwrap();
    assert!(s.playback_owner.publication_ready());
    assert_eq!(s.enqueue_playback(&[1400; 2 * codec::FRAME_SAMPLES]), 2 * codec::FRAME_SAMPLES);
    drop(next_callback);
    assert!(session.pull_playback(&mut pcm) != 0);
}

#[test]
fn predeadline_quiet_ingress_cannot_restore_receive_after_suspend_during_dispatch() {
    let (session, remote, mut rx, peer, base) = bound();
    let s = &session.inner;
    let t = |ms| EvidenceTime::model(base + Duration::from_millis(ms));
    continue_on_socket(&mut rx, &session, base, false);
    let owner = session.prepare_playback_owner().unwrap();
    owner.activate();
    feed_current_audio(&session, &remote, &mut rx, peer, base, 7100, 0, 0..23,
        &mut codec::PrimaryEncoder::new().unwrap());
    rx.return_tick_with(s, t(7350), || t(7350));
    assert!(session.is_receive_only());

    let last = rx.returns.last.unwrap();
    let ingress = EvidenceTime::model(last.active + crate::LINK_TIMEOUT - Duration::from_millis(2));
    let handled = EvidenceTime::model(ingress.active + Duration::from_millis(1))
        .with_age(EvidenceTime::model(last.active + crate::LINK_TIMEOUT + Duration::from_millis(20)).age.unwrap());
    let mut packet = seal(&remote, Kind::Ping, &0u64.to_le_bytes());
    let frame = s.wire.open(&mut packet).unwrap();
    crate::tests::primary_return_blackout::with_evidence_time(handled, || {
        rx.handle_with_ingress(s, peer.addr, frame, ingress);
    });
    assert!(session.stats().peer.is_none());
    assert!(!session.is_receive_only());
}

#[test]
fn ordinary_output_reset_fences_the_callback_that_replaced_the_previous_reader() {
    let (session, _remote, _rx, _peer, _base) = bound();
    session.enable_same_socket_continuation();
    let s = &session.inner;
    let owner = session.prepare_playback_owner().unwrap();
    owner.activate();

    let earlier = crate::CallbackGuard::acquire_playback(s).unwrap();
    drop(earlier);
    let old = crate::CallbackGuard::acquire_playback(s).unwrap();
    session.reset_playback();
    assert!(!s.playback_owner.publication_ready());
    assert!(crate::CallbackGuard::acquire_playback(s).is_none());
    assert_eq!(s.enqueue_playback(&[1400; codec::FRAME_SAMPLES]), 0);
    drop(old);
    let successor = crate::CallbackGuard::acquire_playback(s).unwrap();
    assert!(s.playback_owner.publication_ready());
    assert_eq!(s.enqueue_playback(&[1400; codec::FRAME_SAMPLES]), codec::FRAME_SAMPLES);
    drop(successor);
}

#[test]
fn obsolete_busy_callback_cannot_invalidate_successor_device_or_conflict_counters() {
    let (session, _remote, _rx, peer, _base) = bound();
    session.enable_same_socket_continuation();
    let s = &session.inner;
    let owner = session.prepare_playback_owner().unwrap();
    owner.activate();

    let old = crate::CallbackGuard::acquire_playback(s).unwrap();
    let (entered, reached) = std::sync::mpsc::sync_channel(1);
    let (resume, leave) = std::sync::mpsc::sync_channel(1);
    let timeout = Duration::from_secs(2);
    std::thread::scope(|scope| {
        let session = &session;
        let late = scope.spawn(move || {
            use crate::tests::primary_return_blackout::{on_playback_conflict, ConflictStage};
            on_playback_conflict(ConflictStage::Busy, move |_| {
                entered.send(()).unwrap();
                leave.recv_timeout(timeout).unwrap();
            });
            let mut samples = [1; 240 * CHANNELS];
            assert_eq!(session.pull_playback(&mut samples), 0);
            assert!(samples.iter().all(|&sample| sample == 0));
        });
        reached.recv_timeout(timeout).unwrap();
        drop(old);
        s.set_peer(Some(peer));
        assert_eq!(s.enqueue_playback(&[1700; 2 * codec::FRAME_SAMPLES]), 2 * codec::FRAME_SAMPLES);
        assert!(session.pull_playback(&mut [0; 96 * CHANNELS]) > 0);
        let device = s.playout.device_generation();
        let conflicts = s.audio_evidence.render_callback_conflict_frames.load(Ordering::Acquire);
        resume.send(()).unwrap();
        late.join().unwrap();
        assert_eq!(s.playout.device_generation(), device);
        assert_eq!(s.audio_evidence.render_callback_conflict_frames.load(Ordering::Acquire), conflicts);
    });
}

#[test]
fn live_busy_callback_holds_the_transition_fence_through_its_mutations() {
    use crate::tests::primary_return_blackout::{on_playback_conflict, ConflictStage};

    let (session, _remote, _rx, _peer, _base) = bound();
    session.enable_same_socket_continuation();
    let s = &session.inner;
    let owner = session.prepare_playback_owner().unwrap();
    owner.activate();
    let _incumbent = crate::CallbackGuard::acquire_playback(s).unwrap();
    let witnessed = std::rc::Rc::new(std::cell::Cell::new(false));
    let callback = witnessed.clone();
    on_playback_conflict(ConflictStage::Scoped, move |s| {
        assert!(s.playback_owner.try_conflict().is_none());
        callback.set(true);
    });
    let generation = s.playout.device_generation();
    let before = s.audio_evidence.render_callback_conflict_frames.load(Ordering::Acquire);
    assert_eq!(session.pull_playback(&mut [1; 192 * CHANNELS]), 0);
    assert!(witnessed.get(), "same-route conflict must reach its guarded mutation");
    assert_ne!(s.playout.device_generation(), generation);
    assert_eq!(s.audio_evidence.render_callback_conflict_frames.load(Ordering::Acquire) - before, 192);
}
