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
fn authenticates_and_transfers_exact_pcm_in_both_directions() {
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
        jitter_packets: 1,
    })
    .unwrap();
    let stranger = Session::start(Config {
        bind: bind(),
        mode: Mode::Join(host.local_addr()),
        key: PairingKey::generate().unwrap(),
        jitter_packets: 1,
    })
    .unwrap();
    let join = Session::start(Config {
        bind: bind(),
        mode: Mode::Join(host.local_addr()),
        key,
        jitter_packets: 1,
    })
    .unwrap();
    assert!(wait_until(Duration::from_secs(2), || {
        join.stats().peer == Some(host.local_addr()) && host.stats().peer == Some(join.local_addr())
    }));
    assert!(stranger.stats().peer.is_none());
    assert_eq!(stranger.push_capture(&[99; PACKET_SAMPLES]), 0);

    let mut timed = Vec::new();
    for (tx, rx) in [(&host, &join), (&join, &host)] {
        for i in 1..=32 {
            let sent: [i16; PACKET_SAMPLES] =
                std::array::from_fn(|sample| if sample % 2 == 0 { i } else { -i });
            let start = Instant::now();
            assert_eq!(tx.push_capture(&sent), PACKET_SAMPLES);
            assert!(wait_until(Duration::from_secs(1), || rx
                .stats()
                .queued_frames
                >= PACKET_FRAMES));
            let mut received = [0; PACKET_SAMPLES];
            assert_eq!(rx.pull_playback(&mut received), PACKET_SAMPLES);
            assert_eq!(received, sent);
            timed.push(start.elapsed().as_micros());
        }
        assert_eq!(rx.stats().received_packets, 32);
        assert_eq!(rx.stats().lost_packets, 0);
    }
    timed.sort_unstable();
    eprintln!(
        "loopback, 64 PCM packets, enqueue to successful read: median {} µs, p95 {} µs (no audio hardware)",
        timed[timed.len() / 2],
        timed[(timed.len() * 95).div_ceil(100) - 1],
    );
}

#[test]
fn reordering_plays_packets_in_order_and_conceals_a_gap() {
    let session = Session::start(Config {
        bind: bind(),
        mode: Mode::Host,
        key: PairingKey::generate().unwrap(),
        jitter_packets: 2,
    })
    .unwrap();
    let s = &session.inner;
    let mut jitter = ReorderBuffer::default();

    let body = |sequence: u64, sample: i16| {
        let mut packet = [0; AUDIO_BYTES];
        packet[..8].copy_from_slice(&sequence.to_le_bytes());
        for output in packet[8..].as_chunks_mut::<2>().0 {
            *output = sample.to_le_bytes();
        }
        packet
    };
    jitter.ingest(s, &body(0, 1000));
    jitter.ingest(s, &body(2, 3000));
    assert_eq!(s.playback.len(), PACKET_SAMPLES);
    jitter.ingest(s, &body(1, 2000));

    let mut packet = [0; PACKET_SAMPLES];
    for expected in [1000, 2000, 3000] {
        assert_eq!(s.playback.pop(&mut packet), PACKET_SAMPLES);
        assert_eq!(packet, [expected; PACKET_SAMPLES]);
    }

    jitter.ingest(s, &body(4, 5000));
    jitter.ingest(s, &body(5, 6000));
    assert_eq!(s.playback.pop(&mut packet), PACKET_SAMPLES);
    assert!(packet[0] < 3000 && packet[0] > 2900);
    assert_eq!(&packet[PACKET_SAMPLES - CHANNELS..], &[0, 0]);
    assert_eq!(s.lost.load(Ordering::Relaxed), 1);

    jitter.ingest(s, &body(3, 4000));
    assert_eq!(s.late.load(Ordering::Relaxed), 1);
    assert_eq!(s.playback.pop(&mut packet), PACKET_SAMPLES);
    assert_eq!(packet, [5000; PACKET_SAMPLES]);
}
