use super::*;
use crate::feedback_wire::{Timing, METRIC_BYTES, SAMPLE_BYTES};
use std::sync::Barrier;

const MS: u64 = 1_000_000;

struct FeedbackRelay {
    session: Session,
    receiver: Receiver,
    remote: Wire,
    peer: Peer,
}

impl FeedbackRelay {
    fn new() -> Self {
        let key = PairingKey::generate().unwrap();
        let remote = Wire::new(&key, false).unwrap();
        let session = Session::start(Config {
            bind: "127.0.0.1:0".parse().unwrap(),
            mode: Mode::Host,
            key,
        })
        .unwrap();
        session.shutdown();
        let start = session.inner.start;
        let peer = Peer {
            addr: "127.0.0.1:49763".parse().unwrap(),
            epoch: remote.epoch,
        };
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
        // The receiver's binding consumed the first forward nonce.
        let mut packet = [0; wire::MAX_WIRE_FRAME];
        let reserved = remote.seal(Kind::Ping, &[0; 8], &mut packet).unwrap();
        let nonce = session
            .inner
            .wire
            .open(&mut reserved.to_vec())
            .unwrap()
            .nonce_sequence;
        assert_eq!(nonce, 0);
        receiver.connect(&session.inner, peer, nonce, || {});
        Self {
            session,
            receiver,
            remote,
            peer,
        }
    }

    fn raw(&self, body: &[u8]) -> Vec<u8> {
        let mut packet = [0; wire::MAX_WIRE_FRAME];
        self.remote
            .seal(Kind::AudioFeedback, body, &mut packet)
            .unwrap()
            .to_vec()
    }

    fn seal(&self, timing: Timing, loss: u8) -> Vec<u8> {
        let mut body = [0; SAMPLE_BYTES];
        self.raw(timing.encode([loss, 0, 83, 0], &mut body))
    }

    fn deliver(&mut self, mut packet: Vec<u8>, now: u64) {
        let shared = &self.session.inner;
        let frame = shared
            .wire
            .open(&mut packet)
            .expect("authenticated current feedback");
        self.receiver.handle_at(
            shared,
            self.peer.addr,
            frame,
            shared.start + Duration::from_nanos(now),
        );
    }

    fn send(&mut self, timing: Timing, loss: u8, now: u64) {
        let packet = self.seal(timing, loss);
        self.deliver(packet, now);
    }

    fn snapshot(&self, now: u64) -> LatencySnapshot {
        let shared = &self.session.inner;
        shared.latency.peer_presentation_snapshot(
            || {
                shared
                    .audio_evidence
                    .link_generation
                    .load(Ordering::Acquire)
            },
            || now,
            0,
            0,
        )
    }

    fn loss(&self) -> u16 {
        self.session.inner.audio_feedback.load(Ordering::Relaxed) as u16
    }

    fn reauthenticate(&mut self) {
        let mut packet = [0; wire::MAX_WIRE_FRAME];
        let sealed = self
            .remote
            .seal(Kind::Confirm, &[0; 16], &mut packet)
            .unwrap();
        let authenticated = self
            .session
            .inner
            .wire
            .open(&mut sealed.to_vec())
            .unwrap()
            .nonce_sequence;
        self.receiver
            .connect(&self.session.inner, self.peer, authenticated, || {});
    }
}

fn zero_offset_probe(shared: &Shared, at: u64) {
    let epoch = shared.latency.epoch.load(Ordering::Acquire);
    assert!(shared.latency.begin_exchange(epoch, at));
    shared
        .latency
        .record_exchange([at, at + MS, at + 2 * MS, at + 3 * MS]);
    assert!(shared.latency.peer_support.load(Ordering::Acquire));
}

fn receipt(source: u64, presented: u64) -> [u8; feedback_wire::RECEIPT_BYTES] {
    let mut out = [0; feedback_wire::RECEIPT_BYTES];
    out[..8].copy_from_slice(&presented.to_le_bytes());
    out[8..16].copy_from_slice(&source.to_le_bytes());
    out[16..20].copy_from_slice(&(49 * MS as u32).to_le_bytes());
    out[20..24].copy_from_slice(&(51 * MS as u32).to_le_bytes());
    out
}

fn sample(generation: u64, source_ms: u64) -> Timing {
    Timing::Sample(generation, receipt(source_ms * MS, (source_ms + 50) * MS))
}

#[test]
fn authenticated_keep_duplicates_and_reordering_preserve_the_original_timing_age() {
    let mut relay = FeedbackRelay::new();
    zero_offset_probe(&relay.session.inner, 1_000 * MS);
    let first = sample(7, 1_200);
    relay.send(first, 11, 1_270 * MS);
    let snapshot = relay.snapshot(1_270 * MS);
    let observation = snapshot.observation.expect("qualified initial sample");
    assert_eq!(observation.event.id, 1_250 * MS);
    assert_eq!(observation.reading.expires_at_ns, 1_249 * MS + 1_498_501_498);

    let reordered = relay.seal(Timing::Withdraw(7), 12);
    relay.send(Timing::Keep(7), 13, 1_500 * MS);
    relay.deliver(reordered, 1_510 * MS);
    assert_eq!(relay.loss(), 13);
    assert_eq!(relay.snapshot(1_510 * MS), snapshot);

    relay.send(first, 14, 1_600 * MS);
    assert_eq!(relay.snapshot(1_600 * MS), snapshot);
    relay.send(Timing::Keep(7), 15, observation.reading.expires_at_ns - 1);
    assert_eq!(
        relay.snapshot(observation.reading.expires_at_ns - 1),
        snapshot
    );
    assert!(relay
        .snapshot(observation.reading.expires_at_ns)
        .observation
        .is_none());
}

#[test]
fn authenticated_withdrawal_is_terminal_and_malformed_timing_is_not() {
    let mut relay = FeedbackRelay::new();
    zero_offset_probe(&relay.session.inner, 1_000 * MS);
    relay.send(sample(7, 1_200), 11, 1_270 * MS);
    assert!(relay.snapshot(1_270 * MS).observation.is_some());
    relay.send(Timing::Withdraw(7), 12, 1_300 * MS);
    relay.send(sample(7, 1_350), 13, 1_420 * MS);
    assert_eq!(relay.loss(), 13);
    assert!(relay.snapshot(1_420 * MS).observation.is_none());

    relay.send(sample(8, 1_450), 14, 1_520 * MS);
    let live = relay.snapshot(1_520 * MS);
    assert!(live.observation.is_some());
    let mut physically_truncated = relay.seal(sample(8, 1_550), 15);
    physically_truncated.pop().unwrap();
    assert!(relay
        .session
        .inner
        .wire
        .open(&mut physically_truncated)
        .is_none());
    assert_eq!(relay.loss(), 14);
    assert_eq!(relay.snapshot(1_530 * MS), live);

    let mut body = [0; SAMPLE_BYTES];
    let encoded = sample(8, 1_550).encode([16, 0, 83, 0], &mut body);
    let signed_partial = relay.raw(&encoded[..14]);
    relay.deliver(signed_partial, 1_625 * MS);
    assert_eq!(relay.loss(), 16);
    assert_eq!(relay.snapshot(1_625 * MS), live);
    let old_length = relay.raw(&encoded[..37]);
    relay.deliver(old_length, 1_626 * MS);
    assert_eq!(relay.snapshot(1_626 * MS), live);
    relay.send(Timing::Unavailable, 16, 1_627 * MS);
    let unavailable = relay.snapshot(1_627 * MS);
    assert!(unavailable.observation.is_none());
    assert_ne!(unavailable.scope, live.scope);

    relay.send(sample(8, 1_600), 17, 1_670 * MS);
    assert_eq!(
        relay.snapshot(1_670 * MS).observation.unwrap().event.id,
        1_650 * MS
    );
    let previous = relay.snapshot(1_670 * MS);
    let mut unknown = [0; SAMPLE_BYTES];
    Timing::Keep(8).encode([18, 0, 83, 0], &mut unknown);
    unknown[METRIC_BYTES] = 255;
    let unknown = relay.raw(&unknown[..feedback_wire::SHORT_BYTES]);
    relay.deliver(unknown, 1_680 * MS);
    assert_eq!(relay.loss(), 18);
    assert_eq!(relay.snapshot(1_680 * MS), previous);
    relay.send(sample(8, 1_650), 19, 1_720 * MS);
    assert!(relay.snapshot(1_720 * MS).observation.is_some());

    relay.send(Timing::Keep(9), 20, 1_730 * MS);
    relay.send(sample(8, 1_700), 21, 1_770 * MS);
    assert_eq!(relay.loss(), 21);
    assert!(relay.snapshot(1_770 * MS).observation.is_none());
    relay.send(sample(9, 1_750), 22, 1_820 * MS);
    assert!(relay.snapshot(1_820 * MS).observation.is_some());
    let receive_scope = relay.session.latest_presentation_snapshot().scope;
    relay.send(Timing::Unavailable, 23, 1_821 * MS);
    let cleared = relay.snapshot(1_821 * MS);
    relay.send(Timing::Unavailable, 23, 1_822 * MS);
    relay.send(Timing::Withdraw(9), 23, 1_823 * MS);
    relay.send(Timing::Withdraw(9), 23, 1_824 * MS);
    relay.send(Timing::Keep(9), 23, 1_825 * MS);
    assert!(cleared.observation.is_none());
    assert_eq!(relay.snapshot(1_825 * MS), cleared);
    assert_eq!(
        relay.session.latest_presentation_snapshot().scope,
        receive_scope
    );
}

#[test]
fn same_address_and_epoch_reauthentication_retires_timing_but_keeps_capture_and_clock() {
    let mut relay = FeedbackRelay::new();
    let shared = &relay.session.inner;
    let original_capture = shared.latency.capture_after.load(Ordering::Acquire);
    let capture_source = shared.capture_source.load(Ordering::Acquire);
    let clock_epoch = shared.latency.epoch.load(Ordering::Acquire);
    let binding = shared
        .audio_evidence
        .link_generation
        .load(Ordering::Acquire);
    zero_offset_probe(shared, original_capture + MS);
    relay.send(
        Timing::Sample(1, receipt(original_capture, original_capture + 50 * MS)),
        11,
        original_capture + 70 * MS,
    );
    assert!(relay
        .snapshot(original_capture + 70 * MS)
        .observation
        .is_some());
    relay.reauthenticate();
    let shared = &relay.session.inner;
    assert_ne!(
        shared
            .audio_evidence
            .link_generation
            .load(Ordering::Acquire),
        binding
    );
    assert_eq!(
        shared.latency.capture_after.load(Ordering::Acquire),
        original_capture
    );
    assert_eq!(
        shared.capture_source.load(Ordering::Acquire),
        capture_source
    );
    assert_eq!(shared.latency.epoch.load(Ordering::Acquire), clock_epoch);
    assert!(shared.latency.peer_support.load(Ordering::Acquire));
    let fresh_capture = shared.timing_now() + latency::MAX_CAPTURE_UNCERTAINTY_NS + MS;
    assert!(relay.snapshot(fresh_capture).observation.is_none());

    // An apparently newer event cannot reuse pre-reauthentication capture.
    relay.send(
        Timing::Sample(1, receipt(original_capture, original_capture + 51 * MS)),
        12,
        fresh_capture,
    );
    assert!(relay.snapshot(fresh_capture).observation.is_none());
    // The old zero-offset estimator still rejects a contradictory remote stamp.
    relay.send(
        Timing::Sample(1, receipt(fresh_capture, fresh_capture + 400 * MS)),
        13,
        fresh_capture + 70 * MS,
    );
    assert!(relay
        .snapshot(fresh_capture + 70 * MS)
        .observation
        .is_none());
    relay.send(
        Timing::Sample(1, receipt(fresh_capture, fresh_capture + 50 * MS)),
        14,
        fresh_capture + 71 * MS,
    );
    assert_eq!(
        relay
            .snapshot(fresh_capture + 71 * MS)
            .observation
            .unwrap()
            .event
            .source_time,
        fresh_capture
    );
}

#[test]
fn reset_and_feedback_offer_observe_one_coherent_output_scope() {
    let relay = FeedbackRelay::new();
    let shared = &relay.session.inner;
    let binding = shared
        .audio_evidence
        .link_generation
        .load(Ordering::Acquire);
    let route = shared.playout.recovery_epoch();
    zero_offset_probe(shared, 1_000 * MS);
    let tag = latency::LocatedTag {
        cursor: 0,
        timing: CaptureTiming {
            time_ns: 1_200 * MS,
            uncertainty_ns: MS,
        },
        epoch: shared.latency.epoch.load(Ordering::Acquire),
        route_epoch: route,
    };
    let device = DeviceFrameTime {
        frame_offset: 0,
        time_ns: 1_250 * MS,
        before_ns: MS,
        after_ns: MS,
    };
    assert!(shared.latency.present(tag, device, 1_251 * MS).is_some());
    let (before_route, before, token) = shared.feedback_offer(binding, || 1_270 * MS);
    let Timing::Sample(generation, _) = before else {
        panic!("missing pre-reset sample");
    };
    assert_eq!(before_route, route);
    assert!(shared.feedback_offer_is_current(binding, route, token));

    let barrier = Barrier::new(2);
    let (observed_route, during, _) = std::thread::scope(|scope| {
        let reset = scope.spawn(|| {
            barrier.wait();
            shared.reset_playback();
        });
        barrier.wait();
        let observed = shared.feedback_offer(binding, || 1_270 * MS);
        reset.join().unwrap();
        observed
    });
    let (after_route, after, _) = shared.feedback_offer(binding, || 1_270 * MS);
    assert_ne!(after_route, route);
    assert_eq!(after, Timing::Withdraw(generation));
    if observed_route == route {
        assert_eq!(during, before);
    } else {
        assert_eq!((observed_route, during), (after_route, after));
    }
    assert!(!shared.feedback_offer_is_current(binding, route, token));
    assert_eq!(
        shared
            .feedback_offer(binding.wrapping_sub(1), || 1_270 * MS)
            .1,
        Timing::Unavailable
    );
}

#[cfg(all(feature = "sender-stage-diagnostics", not(target_os = "android")))]
#[path = "sender_stage_tests.rs"]
mod sender_stage_tests;

#[test]
fn retained_feedback_metrics_reach_the_authenticated_peer_in_the_current_wire_schema() {
    use std::thread;
    let bind = "127.0.0.1:0".parse().unwrap();
    let key = PairingKey::generate().unwrap();
    let source = Session::start(Config { bind, mode: Mode::Host, key: key.clone() }).unwrap();
    let sink = Session::start(Config { bind, mode: Mode::Join(source.local_addr()), key: key.clone() }).unwrap();
    let wait = |predicate: &dyn Fn() -> bool| {
        let deadline = Instant::now() + Duration::from_secs(2);
        while !predicate() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(1));
        }
        assert!(predicate());
    };
    wait(&|| source.has_authenticated_peer() && sink.has_authenticated_peer());
    sink.enable_same_socket_continuation();
    let owner = sink.prepare_playback_owner().unwrap();
    owner.activate();
    let shared = &sink.inner;
    shared.playback_owner.retain(playback_owner::NativeOriginal {
        owner: shared.playback_owner.active().unwrap(),
        route: shared.playout.recovery_epoch(),
        received: EvidenceTime::capture(),
    }, shared.start);
    assert!(sink.is_receive_only());
    let binding = shared.audio_evidence.link_generation.load(Ordering::Acquire);
    assert_ne!(binding, 0);
    let metrics = [123, 0, 234, 0];
    let before = source.inner.audio_feedback.load(Ordering::Relaxed);
    assert_ne!(before as u16, 123);

    // Actual wire validator is exercised independently. The previous retained
    // four-byte payload cannot even be authenticated on the sender side.
    let tx = Wire::new(&key, false).unwrap();
    let rx = Wire::new(&key, true).unwrap();
    let mut packet = [0; wire::MAX_WIRE_FRAME];
    assert!(tx.seal(Kind::AudioFeedback, &metrics, &mut packet).is_none());
    let mut body = [0; SAMPLE_BYTES];
    let payload = Timing::Unavailable.encode(metrics, &mut body);
    assert_eq!(payload.len(), feedback_wire::SHORT_BYTES);
    let mut sealed = tx.seal(Kind::AudioFeedback, payload, &mut packet).unwrap().to_vec();
    let opened = rx.open(&mut sealed).unwrap();
    assert_eq!(opened.kind, Kind::AudioFeedback);
    assert_eq!(&opened.payload[..METRIC_BYTES], &metrics);
    assert_eq!(Timing::decode(opened.payload), Some(Timing::Unavailable));

    // Real retained branch -> encrypted UDP -> remote authenticated receive
    // mailbox. No artificial direct update at the receiving endpoint.
    shared.send_feedback(source.local_addr(), binding, metrics);
    wait(&|| {
        let seen = source.inner.audio_feedback.load(Ordering::Relaxed);
        seen != before && seen as u16 == 123
    });
    assert!(source.latest_peer_presentation_latency().is_none());
    assert!(sink.is_receive_only());
    // Invalid generation remains excluded; a subsequent valid update succeeds.
    let received = source.inner.audio_feedback.load(Ordering::Relaxed);
    shared.send_feedback(source.local_addr(), binding.wrapping_add(1), [124, 0, 234, 0]);
    thread::sleep(Duration::from_millis(20));
    assert_eq!(source.inner.audio_feedback.load(Ordering::Relaxed), received);
    shared.send_feedback(source.local_addr(), binding, [125, 0, 234, 0]);
    wait(&|| source.inner.audio_feedback.load(Ordering::Relaxed) as u16 == 125);
    assert!(source.latest_peer_presentation_latency().is_none());
}
