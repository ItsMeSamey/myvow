//! A transaction outcome is independent of ordinary authenticated receive
//! liveness. The application and the replay window each consume their own state.
use super::*;
use crate::tests::primary_return_blackout::with_control_clock;
use crate::{codec, wire, Config, EvidenceTime, Mode, PairingKey, Peer, Receiver, Session, Wire};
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
