use super::*;
use std::cell::{Cell, RefCell};

const SOURCE_FRAMES: usize = 42;
const SOURCE_INTERVAL: Duration = Duration::from_millis(10);
const SPIKE_SLOT: usize = 6;

#[derive(Clone, Copy)]
enum Reports {
    None,
    Clean,
    LossSpike,
}

impl Reports {
    fn loss(self, slot: usize) -> Option<u16> {
        match self {
            Self::None => None,
            Self::Clean => Some(0),
            Self::LossSpike => (slot >= SPIKE_SLOT).then_some(750),
        }
    }

    fn format(self, slot: usize) -> codec::PrimaryFormat {
        if matches!(self, Self::LossSpike) && slot >= SPIKE_SLOT {
            codec::PrimaryFormat::Lc3Mono10
        } else {
            codec::PrimaryFormat::Lc3Stereo10
        }
    }
}

struct Packet {
    kind: Kind,
    body: Vec<u8>,
    has_history: bool,
    since_capture: Duration,
}

fn tone(slot: usize) -> [i16; codec::FRAME_SAMPLES] {
    std::array::from_fn(|sample| {
        let frame = slot * (codec::FRAME_SAMPLES / CHANNELS) + sample / CHANNELS;
        let hz = [437.0, 911.0][sample % CHANNELS];
        let phase = (frame as f64) * hz * std::f64::consts::TAU / (SAMPLE_RATE as f64);
        (phase.sin() * 8000.0) as i16
    })
}

// No application traffic leaves the process. Capture is presented at the normal callback
// cadence so the sender earns its actual bounded repair credit between source frames.
fn generated_transmissions(
    source_frames: usize,
    capture_slots: usize,
    reports: Reports,
) -> Vec<Vec<Packet>> {
    generated_with_worker_delay(source_frames, capture_slots, reports, Duration::ZERO).0
}

fn generated_with_worker_delay(
    source_frames: usize,
    capture_slots: usize,
    reports: Reports,
    worker_wait_floor: Duration,
) -> (Vec<Vec<Packet>>, u64) {
    let key = PairingKey::generate().unwrap();
    let remote = wire::Wire::new(&key, false).unwrap();
    let session = Session::start(Config {
        bind: bind(),
        mode: Mode::Host,
        key,
    })
    .unwrap();
    session.shutdown();
    let s = &session.inner;
    s.set_peer(Some(Peer {
        addr: bind(),
        epoch: [1; 16],
    }));
    s.stopped.store(false, Ordering::Release);

    let mut sources: Vec<Vec<Packet>> = Vec::new();
    assert!(source_frames.is_multiple_of(capture_slots));
    let start = Instant::now();
    let now = Cell::new(start);
    let push = |first| {
        if let Some(loss) = reports.loss(first) {
            let [lo, hi] = loss.to_le_bytes();
            Receiver::record_feedback(s, &[lo, hi, lo, hi]);
        }
        let callback: Vec<_> = (first..first + capture_slots).flat_map(tone).collect();
        assert_eq!(session.push_capture(&callback), callback.len());
    };
    push(0);
    let mut first = capture_slots;
    {
        let capture_record =
            RefCell::new(|optional: bool, kind: Kind, payload: &[u8]| {
                if !matches!(kind, Kind::Lc3Audio | Kind::Lc3Repeat) {
                    return true;
                }
                let mut wire_bytes = [0; wire::MAX_FRAME];
                let len = s.wire.seal(kind, payload, &mut wire_bytes).unwrap().len();
                let frame = remote.open(&mut wire_bytes[..len]).unwrap();
                assert_eq!(
                    frame.kind,
                    if optional {
                        Kind::Lc3Repeat
                    } else {
                        Kind::Lc3Audio
                    }
                );
                let header = &frame.payload[..codec::HEADER];
                let matches = |sequence, history| {
                    header
                        == codec::typed_header(
                            sequence as u64,
                            true,
                            1,
                            reports.format(sequence),
                            history,
                        )
                };
                let next = sources.len();
                let fresh = frame.kind == Kind::Lc3Audio;
                let sequence = if fresh {
                    next
                } else {
                    next.checked_sub(1).unwrap()
                };
                let has_history = matches(sequence, true);
                assert!(
                    has_history || matches(sequence, false),
                    "unexpected LC3 format or sequence"
                );
                let callback_slot = sequence / capture_slots * capture_slots;
                let capture_time = start + SOURCE_INTERVAL * callback_slot as u32;
                let since_capture = now.get().checked_duration_since(capture_time).unwrap();
                if fresh {
                    assert_eq!(since_capture, Duration::ZERO);
                    sources.push(Vec::new());
                }
                sources[sequence].push(Packet {
                    kind: frame.kind,
                    body: frame.payload.to_vec(),
                    has_history,
                    since_capture,
                });
                true
            });
        transmit_with_clock(
            s,
            codec::PrimaryEncoder::new().unwrap(),
            |_, kind, payload, _| capture_record.borrow_mut()(false, kind, payload),
            |_, kind, payload| capture_record.borrow_mut()(true, kind, payload),
            || now.get(),
            |delay| {
                let next_capture = start + SOURCE_INTERVAL * first as u32;
                let clock = now.get();
                // A capture callback wakes the sender even if its optional timer is delayed.
                let elapsed = delay.max(worker_wait_floor).min(next_capture - clock);
                assert!(!elapsed.is_zero(), "sender requested a zero-time wake at {clock:?}");
                now.set(clock + elapsed);
                if now.get() == next_capture {
                    if first == source_frames {
                        s.stopped.store(true, Ordering::Release);
                    } else {
                        push(first);
                        first += capture_slots;
                    }
                }
            },
        );
    }
    s.set_peer(None);
    assert_eq!(sources.len(), source_frames);
    // Charge each additional datagram including its headers against the current
    // target. Only clean reports can increase that target beyond its initial value.
    const IPV4_UDP_BYTES: usize = 28;
    let mut budget = codec::RateControl::default();
    let mut available = 0;
    for slot in 0..source_frames {
        if let Some(loss) = reports.loss(slot) {
            budget.observe(loss, None);
        }
        available +=
            IPV4_UDP_BYTES + wire::OVERHEAD + codec::HEADER + budget.rate.bitrate as usize / 800;
    }
    let actual_bytes: usize = sources
        .iter()
        .flatten()
        .map(|p| IPV4_UDP_BYTES + wire::OVERHEAD + p.body.len())
        .sum();
    assert!(actual_bytes <= available);
    let evidence = s.audio_evidence.snapshot(s);
    let primary_bytes: usize = sources
        .iter()
        .flatten()
        .filter(|p| p.kind == Kind::Lc3Audio)
        .map(|p| IPV4_UDP_BYTES + wire::OVERHEAD + p.body.len())
        .sum();
    let repeats = sources
        .iter()
        .flatten()
        .filter(|p| p.kind == Kind::Lc3Repeat)
        .count();
    assert_eq!(evidence.primary_wire_bytes, primary_bytes as u64);
    assert_eq!(
        evidence.repeat_wire_bytes,
        (actual_bytes - primary_bytes) as u64
    );
    assert_eq!(evidence.repeat_packets, repeats as u64);
    assert_eq!(
        evidence.history_payload_bytes != 0,
        sources.iter().flatten().any(|p| p.has_history)
    );
    (sources, evidence.repeat_deadline_expired)
}

fn playback(start: Instant) -> codec::Playback {
    codec::Playback::new(codec::PrimaryDecoder::new().unwrap(), start)
}

fn render(player: &mut codec::Playback, at: Instant) -> Vec<i16> {
    let mut block = None;
    player.drain(at, |pcm, _| {
        assert!(block.is_none(), "more than one source interval rendered");
        block = Some(pcm.to_vec());
    });
    block.expect("no PCM at the existing playback deadline")
}

#[test]
fn normal_sender_lc3_history_recovers_in_time_and_never_replays_late_audio() {
    let sources = generated_transmissions(SOURCE_FRAMES, 1, Reports::None);
    // The wire mask is one bit per preceding unit, bit zero for the immediate predecessor.
    let successor = (2..sources.len() - 1)
        .find(|&i| {
            let p = &sources[i][0];
            p.has_history && p.body[codec::HEADER] & 1 != 0
        })
        .expect("the default stereo sender must proactively attach immediate history");
    let missing = successor - 1;

    for early_successor in [true, false] {
        let start = Instant::now();
        let mut direct = playback(start);
        let mut impaired = playback(start);
        for (i, records) in sources.iter().take(successor + 2).enumerate() {
            let time = start + SOURCE_INTERVAL * i as u32;
            if i != successor || !early_successor {
                direct.ingest(&records[0].body, time);
                if i != missing {
                    impaired.ingest(&records[0].body, time);
                }
            }
            if i == missing && early_successor {
                // A faster following delivery arrives 7ms after the missing primary,
                // inside the normal 8ms initial hold. The same record at +10ms is late.
                let next = &sources[successor][0].body;
                direct.ingest(next, time + Duration::from_millis(7));
                impaired.ingest(next, time + Duration::from_millis(7));
            }
            let deadline = time + Duration::from_millis(if i == missing { 8 } else { 9 });
            let reference = render(&mut direct, deadline);
            let output = render(&mut impaired, deadline);
            if early_successor || i < missing {
                assert_eq!(output, reference, "source slot {i}");
            }
            if i == missing {
                assert!(reference
                    .chunks_exact(CHANNELS)
                    .any(|pair| pair[0].abs_diff(pair[1]) > 1000));
            }
        }
        let evidence = impaired.take_decode_evidence();
        let frames = (codec::FRAME_SAMPLES / CHANNELS) as u64;
        assert_eq!(
            evidence.fec_frames,
            if early_successor { frames } else { 0 }
        );
        assert_eq!(
            evidence.plc_frames,
            if early_successor { 0 } else { frames }
        );
        assert_eq!(evidence.original_frames, (successor as u64 + 1) * frames);
    }
}

#[test]
fn a_funded_repeat_depends_on_the_worker_waking_before_expiry() {
    for (wake_ms, expected_ms) in [(0, Some(3)), (7, Some(7)), (8, None)] {
        let wait = Duration::from_millis(wake_ms);
        let (sources, expired) = generated_with_worker_delay(SOURCE_FRAMES, 1, Reports::None, wait);
        let mut repeats = sources.iter().flatten().filter(|p| p.kind == Kind::Lc3Repeat).peekable();
        assert_eq!(repeats.peek().is_some(), expected_ms.is_some());
        if let Some(ms) = expected_ms {
            assert!(repeats.all(|p| p.since_capture == Duration::from_millis(ms)));
            assert_eq!(expired, 0);
        } else {
            assert!(expired > 0);
        }
    }
}

#[test]
fn proactively_repeated_lc3_survives_a_steady_cadence_primary_omission() {
    let sources = generated_transmissions(SOURCE_FRAMES, 1, Reports::None);
    let missing = (1..sources.len() - 1)
        .find(|&i| sources[i].len() == 2)
        .expect("normal sender must actually emit a repeat before the next capture");

    verify_steady_repeat(&sources, missing, 1);
}

#[test]
fn full_quality_stereo_recovers_from_the_actual_two_hundred_byte_repeat() {
    let sources = generated_transmissions(155, 1, Reports::Clean);
    let missing = (1..sources.len() - 1)
        .find(|&i| {
            let packets = &sources[i];
            packets.len() == 2
                && packets[0].body.len() == codec::HEADER + 200
                && !packets[0].has_history
        })
        .expect("160 kb/s primary must use whole, separately budgeted repair");
    assert_eq!(sources[missing][0].body, sources[missing][1].body);
    verify_steady_repeat(&sources, missing, 1);
}

#[test]
fn two_lc3_units_in_one_capture_callback_fund_the_second_units_repeat() {
    let sources = generated_transmissions(84, 2, Reports::None);
    let missing = (1..sources.len() - 1)
        .step_by(2)
        .find(|&i| sources[i].len() == 2)
        .expect("paired 20ms capture must still fund a repeat before the next callback");
    verify_steady_repeat(&sources, missing, 2);
}

#[test]
fn mono_repair_stays_inside_the_floor_budget_after_a_spike_report() {
    let sources = generated_transmissions(85, 1, Reports::LossSpike);
    let missing = (SPIKE_SLOT + 2..sources.len() - 1)
        .find(|&i| {
            let packets = &sources[i];
            packets.len() == 2
                && packets[0].body.len() == codec::HEADER + 26
                && !packets[0].has_history
        })
        .expect("constrained 24 kb/s codec budget must fund an entire 26-byte mono repeat");
    assert_eq!(sources[missing][0].body, sources[missing][1].body);
    verify_steady_repeat(&sources, missing, 1);
}

fn verify_steady_repeat(sources: &[Vec<Packet>], missing: usize, capture_slots: usize) {
    for repeat_delivered in [true, false] {
        let start = Instant::now();
        let mut direct = playback(start);
        let mut impaired = playback(start);
        let finish = missing + 2;
        for (callback, records) in sources[..finish].chunks(capture_slots).enumerate() {
            let first = callback * capture_slots;
            let capture_time = start + SOURCE_INTERVAL * first as u32;
            for (offset, packets) in records.iter().enumerate() {
                assert_eq!(packets[0].kind, Kind::Lc3Audio);
                direct.ingest(&packets[0].body, capture_time);
                if first + offset != missing {
                    impaired.ingest(&packets[0].body, capture_time);
                } else if repeat_delivered {
                    // Deliver the whole emitted repeat before either the normal playback
                    // deadline or the next capture callback. Sender expiry is tested separately.
                    assert_eq!(packets[1].kind, Kind::Lc3Repeat);
                    assert_eq!(
                        impaired.ingest_repeat(
                            &packets[1].body,
                            capture_time + packets[1].since_capture,
                            None
                        ),
                        codec::Arrival::Repeat,
                    );
                }
            }
            for offset in 0..records.len() {
                let slot = first + offset;
                let due = start
                    + SOURCE_INTERVAL * slot as u32
                    + Duration::from_millis(if slot == missing { 8 } else { 9 });
                let expected = render(&mut direct, due);
                let heard = render(&mut impaired, due);
                if slot == missing {
                    assert!(expected.iter().any(|sample| sample.unsigned_abs() > 1000));
                }
                if repeat_delivered || slot < missing {
                    assert_eq!(heard, expected, "source slot {slot}");
                }
            }
        }
        let frames = (codec::FRAME_SAMPLES / CHANNELS) as u64;
        let evidence = impaired.take_decode_evidence();
        assert_eq!(evidence.deadline_misses.slots, 1);
        assert_eq!(
            evidence.fec_frames,
            if repeat_delivered { frames } else { 0 }
        );
        assert_eq!(
            evidence.plc_frames,
            if repeat_delivered { 0 } else { frames }
        );
        assert_eq!(evidence.original_frames, (missing as u64 + 1) * frames);
    }
}

#[test]
fn a_short_or_definitively_failed_write_never_retries() {
    let never = || unreachable!("the original result must stand");
    assert!(complete_datagram(Ok(123), 123, never));
    assert!(!complete_datagram(Ok(122), 123, never));
    assert!(!complete_datagram(
        Err(io::ErrorKind::NetworkUnreachable.into()),
        123,
        never,
    ));
    for error in [
        io::ErrorKind::Interrupted,
        io::ErrorKind::WouldBlock,
        io::ErrorKind::TimedOut,
    ] {
        for accepted in [true, false] {
            let mut attempts = 0;
            assert_eq!(
                complete_datagram(Err(error.into()), 123, || {
                    attempts += 1;
                    accepted
                }),
                accepted
            );
            assert_eq!(attempts, 1);
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
#[test]
fn local_refusal_can_deliver_the_last_note_or_its_quiet_lc3_tail_once() {
    #[derive(Clone, Copy)]
    enum Change {
        None,
        Source,
        Peer,
    }
    for (refused, change) in [
        (0, Change::None),
        (1, Change::None),
        (1, Change::Source),
        (1, Change::Peer),
    ] {
        let session = paused_capture_sender();
        let s = &session.inner;
        let remote = UdpSocket::bind(bind()).unwrap();
        remote.set_nonblocking(true).unwrap();
        let peer = Peer {
            addr: remote.local_addr().unwrap(),
            epoch: [1; 16],
        };
        s.set_peer(Some(peer));
        s.stopped.store(false, Ordering::Release);
        // Reauthentication on the quiet tail must preserve the next queued frame.
        let slots = if matches!(change, Change::Peer) { 3 } else { 2 };
        let mut pcm = vec![0; slots * codec::FRAME_SAMPLES];
        if slots == 3 {
            pcm[2 * codec::FRAME_SAMPLES..].copy_from_slice(&tone(2));
        }
        pcm[..codec::FRAME_SAMPLES].copy_from_slice(&tone(0));
        assert_eq!(session.push_capture(&pcm), pcm.len());
        let plan =
            codec::Rate::default().primary_encoding(s.preferences.policy().protection.strength());
        let mut reference = codec::PrimaryEncoder::new().unwrap();
        let expected: Vec<_> = pcm
            .chunks_exact(codec::FRAME_SAMPLES)
            .enumerate()
            .map(|(i, block)| {
                let mut bytes = [0; codec::MAX_PACKET];
                let len = reference.encode(block, plan, &mut bytes).unwrap();
                let mut plain = [0; codec::MAX_PACKET];
                let len = codec::write_plain(plan.format, i != 1, &bytes[..len], &mut plain);
                if i == 1 {
                    assert!(
                        len > 1,
                        "the first zero-input block must preserve actual LC3 overlap"
                    );
                }
                [
                    codec::typed_header(i as u64, i != 1, 1, plan.format, false).as_slice(),
                    &plain[..len],
                ]
                .concat()
            })
            .collect();
        let mut seen = 0;
        let mut delivered = Vec::new();
        transmit(
            s,
            codec::PrimaryEncoder::new().unwrap(),
            |addr, kind, body, current| {
                if kind == Kind::Ping {
                    s.stopped.store(true, Ordering::Release);
                    thread::current().unpark();
                }
                if kind != Kind::Lc3Audio {
                    assert!(current.is_none());
                    return true;
                }
                assert!(current.is_some());
                assert_eq!(body, expected[seen]);
                let mut attempted = Vec::new();
                let accepted = s.send_with_retry(addr, kind, body, current, |packet| {
                    attempted.extend_from_slice(packet);
                    if seen != refused {
                        return s.socket.send_to(packet, addr);
                    }
                    match change {
                        Change::Source => session.retire_capture_source(),
                        Change::Peer => s.set_peer(Some(peer)),
                        Change::None => {}
                    }
                    Err(io::ErrorKind::WouldBlock.into())
                });
                if accepted {
                    delivered.push(attempted);
                }
                seen += 1;
                accepted
            },
            |_, _, _| false,
        );
        assert_eq!(seen, slots);
        assert_eq!(
            delivered.len(),
            slots - usize::from(!matches!(change, Change::None))
        );
        let mut buffer = [0; MAX_FRAME];
        for intended in &delivered {
            let n = remote.recv(&mut buffer).unwrap();
            assert_eq!(&buffer[..n], intended);
        }
        assert_eq!(
            remote.recv(&mut buffer).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        assert_eq!(session.stats().sent_packets, delivered.len() as u64);
        assert_eq!(session.stats().sent_signal_packets, (slots - 1) as u64);
        let wire_bytes: usize = delivered.iter().map(|frame| 28 + frame.len()).sum();
        assert_eq!(
            s.audio_evidence.primary_wire_bytes.load(Ordering::Relaxed),
            wire_bytes as u64
        );
        assert_eq!(s.audio_evidence.repeat_packets.load(Ordering::Relaxed), 0);
    }
}
