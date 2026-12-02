//! Receiver dispatch and generation arbitration at the return-probe deadlines.
use super::*;

fn receiver(now: Instant) -> Receiver {
    Receiver {
        activity: Default::default(),
        peer: None,
        pending: None,
        established_retry: None,
        last_seen: now,
        replay: Default::default(),
        first_counter: 0,
        latest_bound_counter: 0,
        expired_peer: None,
        feedback_counter: 0,
        opus: codec::Playback::new(codec::PrimaryDecoder::new().unwrap(), now),
        quality: Default::default(),
        returns: Default::default(),
    }
}

#[test]
fn admitted_original_repeat_and_control_each_keep_only_the_ordinary_receive_timer() {
    let session = Session::start(Config {
        bind: bind(),
        mode: Mode::Host,
        key: PairingKey::generate().unwrap(),
    })
    .unwrap();
    session.shutdown();
    let s = &session.inner;
    s.stopped.store(false, Ordering::Release);
    let base = Instant::now();
    let t = |ms| EvidenceTime::model(base + Duration::from_millis(ms));
    let mut rx = receiver(base);
    let peer = Peer {
        addr: bind(),
        epoch: [8; 16],
    };
    rx.connect(s, peer, 1, || {});
    let scope = s.return_scope(
        rx.returns.generation,
        s.capture_source.load(Ordering::Acquire),
    );
    let deliver = |rx: &mut Receiver, ms, n, kind, bytes: &[u8]| {
        rx.handle_received(
            s,
            peer.addr,
            Frame {
                epoch: peer.epoch,
                nonce_sequence: n,
                kind,
                payload: bytes,
            },
            t(ms),
            Some(t(ms).active),
        );
    };
    let tick = |rx: &mut Receiver, ms| rx.return_tick_with(s, t(ms), || t(ms));
    // A valid current datagram establishes the untouched ordinary liveness anchor.
    deliver(&mut rx, 0, 2, Kind::Pong, &u64::MAX.to_le_bytes());
    s.return_path.primary(scope, t(2990));
    tick(&mut rx, 3000);
    assert!(session.stats().return_unconfirmed);
    let plan = codec::PrimaryEncoding::new(codec::Rate::default().bitrate, 1);
    let mut encoder = codec::PrimaryEncoder::new().unwrap();
    let mut encoded = [0; codec::MAX_PACKET];
    let len = encoder
        .encode(&[200; codec::FRAME_SAMPLES], plan, &mut encoded)
        .unwrap();
    let audio = [
        codec::typed_header(0, true, 1, plan.format, false).as_slice(),
        &encoded[..len],
    ]
    .concat();
    deliver(&mut rx, 3450, 3, Kind::Lc3Audio, &audio);
    assert_eq!(rx.last_seen, t(3450).active);
    deliver(&mut rx, 4000, 4, Kind::Lc3Repeat, &audio);
    assert_eq!(rx.last_seen, t(4000).active);
    assert!(session.stats().return_unconfirmed);
    deliver(&mut rx, 4100, 5, Kind::Pong, &u64::MAX.to_le_bytes());
    assert_eq!(rx.last_seen, t(4100).active);
    deliver(&mut rx, 4200, 6, Kind::Lc3Audio, &audio);
    assert_eq!(rx.last_seen, t(4200).active);
    assert_eq!(rx.peer, Some(peer));
    assert!(session.stats().return_unconfirmed);
    assert_eq!(session.stats().peer, Some(peer.addr));
    assert!(!session.stats().remote_disconnected);
    assert!(session.has_authenticated_peer());
    assert_eq!(
        session.try_retire_expired_transport(),
        Some(SoftTimeoutState::Keep)
    );
    assert_eq!(
        session.try_retire_if_unbound(),
        Some(UnboundRetirement::Bound(peer.addr))
    );
    // A capture-source replacement cannot revoke legitimate inbound liveness,
    // reissue the acceleration, or let an old-scope Ping clear the warning.
    let old_ping = s.rtt_evidence.begin_wire(
        scope.generation,
        37,
        t(4300),
        Some(crate::rtt_evidence::Echo::Basic),
    );
    s.rtt_evidence.complete(old_ping, true);
    let new_source = s
        .capture_source
        .fetch_add(1, Ordering::AcqRel)
        .wrapping_add(1);
    let new_scope = s.return_scope(scope.generation, new_source);
    tick(&mut rx, 4400);
    assert_eq!(rx.peer, Some(peer));
    assert_eq!(rx.returns.episode.unwrap().scope, new_scope);
    assert!(!s.return_path.take_nudge(new_scope, || t(4400)));
    s.rtt_evidence.pong_with_echo(
        scope.generation,
        37,
        t(4500),
        200_000,
        Some(crate::rtt_evidence::Echo::Basic),
    );
    tick(&mut rx, 4500);
    assert!(s.return_path.unconfirmed());
    assert_eq!(rx.last_seen, t(4200).active);
    // More local terminal success cannot buy a second grace after receive recovery.
    s.return_path.primary(new_scope, t(7199));
    tick(&mut rx, 7199);
    assert_eq!(s.current_peer(), Some(peer));
    tick(&mut rx, 7200);
    assert!(s.current_peer().is_none());
    assert!(!session.stats().return_unconfirmed);
}

#[test]
fn an_old_probe_cannot_retire_a_verified_rebinding_of_the_same_peer() {
    let session = Session::start(Config {
        bind: bind(),
        mode: Mode::Host,
        key: PairingKey::generate().unwrap(),
    })
    .unwrap();
    session.shutdown();
    let s = &session.inner;
    s.stopped.store(false, Ordering::Release);
    let peer = Peer {
        addr: bind(),
        epoch: [6; 16],
    };
    let base = Instant::now();
    let t = |ms| EvidenceTime::model(base + Duration::from_millis(ms));
    let mut old = receiver(base);
    old.connect(s, peer, 1, || {});
    let generation = old.returns.generation;
    let scope = s.return_scope(generation, s.capture_source.load(Ordering::Acquire));
    let episode = return_probe::Episode::new(scope, 0, t(0), t(3000)).unwrap();
    old.returns.episode = Some(episode);
    s.return_path.enter(episode);
    assert!(s.return_path.unconfirmed());
    let mut fresh = receiver(base);
    fresh.connect(s, peer, 8, || {});
    assert!(fresh.returns.generation > generation);
    old.return_tick_with(s, t(4050), || t(4050));
    assert_eq!(s.current_peer(), Some(peer));
    assert!(!s.return_path.unconfirmed());
    assert!(!s.publish_peer_if(Some((peer, generation)), None, Default::default(), None, || {}));
    assert_eq!(s.current_peer(), Some(peer));
    let next_scope = s.return_scope(
        fresh.returns.generation,
        s.capture_source.load(Ordering::Acquire),
    );
    let next = return_probe::Episode::new(next_scope, 0, t(4000), t(7000)).unwrap();
    fresh.returns.episode = Some(next);
    s.return_path.enter(next);
    fresh.handle_received(
        s,
        peer.addr,
        Frame {
            epoch: peer.epoch,
            kind: Kind::Goodbye,
            nonce_sequence: 9,
            payload: &[],
        },
        t(7001),
        Some(t(7001).active),
    );
    assert!(s.stopped.load(Ordering::Acquire));
    assert!(s.remote_disconnected.load(Ordering::Acquire));
    assert!(s.current_peer().is_none());
    assert!(!s.return_path.unconfirmed());
}
