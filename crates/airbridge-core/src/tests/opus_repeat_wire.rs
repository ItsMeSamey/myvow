//! Authenticated receive + ordinary PCM-ring callback witness. Sender funding is tested separately.
use super::*;

fn packets() -> Vec<Vec<u8>> {
    let mut encoder = codec::Encoder::new().unwrap();
    let mut rate = codec::Rate::default();
    rate.bitrate = 96_000;
    (0..6)
        .map(|sequence| {
            let pcm: [i16; codec::FRAME_SAMPLES] = std::array::from_fn(|sample| {
                let frame = sequence * 480 + sample / CHANNELS;
                let hz = [397.0, 971.0][sample % CHANNELS];
                (9000.0 * (frame as f64 * hz * std::f64::consts::TAU / SAMPLE_RATE as f64).sin())
                    as i16
            });
            let mut bytes = [0; codec::MAX_PACKET];
            let len = encoder.encode(&pcm, rate, &mut bytes).unwrap();
            assert_ne!(
                bytes[0] & 4,
                0,
                "encoded stereo, not a duplicated mono lane"
            );
            let mut body =
                codec::typed_header(sequence as u64, true, 1, codec::PrimaryFormat::Opus, false)
                    .to_vec();
            body.extend_from_slice(&bytes[..len]);
            body
        })
        .collect()
}

struct Endpoint {
    session: Session,
    remote: wire::Wire,
    receiver: Receiver,
    peer: Peer,
}

impl Endpoint {
    fn new(start: Instant) -> Self {
        let key = PairingKey::generate().unwrap();
        let remote = wire::Wire::new(&key, false).unwrap();
        // Existing Session fixture convention: pause real workers before delivering
        // any test datagram. All test media is sealed/opened in process.
        let session = Session::start(Config {
            bind: bind(),
            mode: Mode::Host,
            key,
        })
        .unwrap();
        session.shutdown();
        let peer = Peer {
            addr: bind(),
            epoch: remote.epoch,
        };
        let s = &session.inner;
        s.stopped.store(false, Ordering::Release);
        s.set_peer(Some(peer));
        let mut first = [0; wire::MAX_WIRE_FRAME];
        let length = remote.seal(Kind::Hello, &[], &mut first).unwrap().len();
        let first = s.wire.open(&mut first[..length]).unwrap();
        let first_counter = first.nonce_sequence;
        let mut replay = ReplayWindow::default();
        assert!(replay.accept(first_counter));
        let receiver = Receiver {
            activity: ReceiveActivity::default(),
            peer: Some(peer),
            pending: None,
            established_retry: None,
            last_seen: start,
            replay,
            first_counter,
            latest_bound_counter: first_counter,
            expired_peer: None,
            returns: return_probe::State {
                generation: s.audio_evidence.link_generation.load(Ordering::Acquire),
                last: Some(EvidenceTime::model(start)),
                ..Default::default()
            },
            feedback_counter: first_counter,
            opus: codec::Playback::new(codec::PrimaryDecoder::new().unwrap(), start)
                .with_protection_floor(100),
            quality: quality::QualitySample::default(),
        };
        // Ordinary registered PCM consumption establishes the actual output route.
        // This explicit silent primer is outside the source/decode accounting below.
        let mut primer = [0; PLAYOUT_TARGET_FRAMES * CHANNELS];
        assert_eq!(s.enqueue_playback(&primer), primer.len());
        assert_eq!(session.pull_playback(&mut primer), primer.len());
        assert!(s.playout.playing_route().is_some());
        let mut endpoint = Self {
            session,
            remote,
            receiver,
            peer,
        };
        let capability = (PING_OPUS_DECODER | PING_OPUS_REPEAT).to_le_bytes();
        let mut bytes = [0; wire::MAX_WIRE_FRAME];
        let length = endpoint
            .remote
            .seal(Kind::Ping, &capability, &mut bytes)
            .unwrap()
            .len();
        let frame = endpoint
            .session
            .inner
            .wire
            .open(&mut bytes[..length])
            .unwrap();
        endpoint
            .receiver
            .handle_at(&endpoint.session.inner, endpoint.peer.addr, frame, start);
        let generation = endpoint
            .session
            .inner
            .audio_evidence
            .link_generation
            .load(Ordering::Acquire);
        assert!(endpoint.session.inner.peer_accepts_opus_repeat(generation));
        endpoint
    }

    fn deliver(&mut self, kind: Kind, body: &[u8], at: Instant) {
        let mut bytes = [0; wire::MAX_WIRE_FRAME];
        let length = self.remote.seal(kind, body, &mut bytes).unwrap().len();
        let frame = self.session.inner.wire.open(&mut bytes[..length]).unwrap();
        assert_eq!(frame.payload, body);
        self.receiver
            .handle_at(&self.session.inner, self.peer.addr, frame, at);
    }

    fn callback(&mut self, source: u64, due: Instant) -> Vec<i16> {
        assert_eq!(
            self.receiver.opus.source_deadline_for_test(),
            Some((source, due))
        );
        self.receiver
            .schedule_opus_with_budget(&self.session.inner, due, 1);
        let mut pcm = vec![0; codec::FRAME_SAMPLES];
        let written = self.session.pull_playback(&mut pcm);
        assert_eq!(
            written,
            pcm.len(),
            "full physical callback at ordinary cutoff"
        );
        pcm
    }
}

#[test]
fn authenticated_buffered_opus_copy_matches_native_routed_callbacks_once() {
    let start = Instant::now();
    let packets = packets();
    let mut native = Endpoint::new(start);
    let mut repeated = Endpoint::new(start);
    for (sequence, body) in packets[..4].iter().enumerate() {
        for endpoint in [&mut native, &mut repeated] {
            endpoint.deliver(
                Kind::Lc3Audio,
                body,
                start + Duration::from_millis(sequence as u64 * 10),
            );
        }
    }
    let mut heard = Vec::new();
    let due0 = start + Duration::from_millis(36);
    assert_eq!(repeated.callback(0, due0), native.callback(0, due0));
    native.deliver(
        Kind::Lc3Audio,
        &packets[4],
        start + Duration::from_millis(40),
    );
    assert_eq!(
        repeated.callback(1, due0 + Duration::from_millis(10)),
        native.callback(1, due0 + Duration::from_millis(10))
    );
    let pending = repeated.receiver.opus.source_deadline_for_test();
    assert_eq!(pending, Some((2, start + Duration::from_millis(56))));
    let native_count = repeated.session.inner.received.load(Ordering::Relaxed);
    // Source4 was captured at40ms. Its copy at47ms is inside the sender's
    // +3..<8ms window while sources2 and3 still await their ordinary decisions.
    repeated.deliver(
        Kind::Lc3Repeat,
        &packets[4],
        start + Duration::from_millis(47),
    );
    repeated.deliver(
        Kind::Lc3Repeat,
        &packets[4],
        start + Duration::from_millis(47),
    );
    assert_eq!(repeated.receiver.opus.source_deadline_for_test(), pending);
    assert_eq!(
        repeated.session.inner.received.load(Ordering::Relaxed),
        native_count
    );
    assert_eq!(
        repeated
            .session
            .inner
            .audio_evidence
            .repeat_frames
            .load(Ordering::Relaxed),
        0,
        "candidate admission earns no decoded-repeat credit before settlement"
    );
    for endpoint in [&mut native, &mut repeated] {
        endpoint.deliver(
            Kind::Lc3Audio,
            &packets[5],
            start + Duration::from_millis(50),
        );
    }
    for source in 2..=5 {
        let due = due0 + Duration::from_millis(source * 10);
        let actual = repeated.callback(source, due);
        assert_eq!(
            actual,
            native.callback(source, due),
            "source {source}, full callback PCM"
        );
        if source == 4 {
            assert!(
                actual
                    .chunks_exact(CHANNELS)
                    .any(|f| f[0] != f[1] && f[0] != 0 && f[1] != 0),
                "the repaired physical callback contains distinct nonzero stereo"
            );
        }
        heard.extend(actual);
    }
    assert!(
        heard
            .chunks_exact(CHANNELS)
            .any(|frame| frame[0] != frame[1] && frame[0] != 0 && frame[1] != 0)
    );
    let e = &repeated.session.inner.audio_evidence;
    assert_eq!(e.original_frames.load(Ordering::Relaxed), 5 * 480);
    assert_eq!(e.repeat_frames.load(Ordering::Relaxed), 480);
    assert_eq!(e.plc_frames.load(Ordering::Relaxed), 0);
    // Existing public fec_frames is an umbrella including exact repeats.
    assert_eq!(e.fec_frames.load(Ordering::Relaxed), 480);
    assert_eq!(
        native
            .session
            .inner
            .audio_evidence
            .original_frames
            .load(Ordering::Relaxed),
        6 * 480
    );
    let before = (
        e.original_frames.load(Ordering::Relaxed),
        e.repeat_frames.load(Ordering::Relaxed),
        repeated.session.inner.playback.write_cursor(),
    );
    repeated.deliver(
        Kind::Lc3Audio,
        &packets[4],
        start + Duration::from_millis(87),
    );
    repeated.deliver(
        Kind::Lc3Repeat,
        &packets[4],
        start + Duration::from_millis(88),
    );
    let e = &repeated.session.inner.audio_evidence;
    assert_eq!(
        before,
        (
            e.original_frames.load(Ordering::Relaxed),
            e.repeat_frames.load(Ordering::Relaxed),
            repeated.session.inner.playback.write_cursor()
        )
    );
    assert_eq!(
        repeated.receiver.opus.source_deadline_for_test(),
        native.receiver.opus.source_deadline_for_test()
    );
}
