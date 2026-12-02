use super::*;
use crate::codec::repair::{AudioRepair, Carrier, FrameIdentity};

#[test]
fn actual_audio_handoffs_count_history_and_compact_silence_but_not_failed_writes() {
    for ip_udp in [28, 48] {
        let counters = AudioEvidenceCounters::default();
        let mut sender = AudioRepair::default();
        let mut encoder = codec::PrimaryEncoder::new().unwrap();
        let encoding = codec::PrimaryEncoding::with_budget(64_000, 56_000, 1);
        let overhead = ip_udp + wire::OVERHEAD + codec::HEADER;
        let start = Instant::now();
        let mut submitted = Vec::new();
        let mut history_seen = false;
        let mut compact_seen = false;
        for sequence in 0..45 {
            let signal = sequence < 40;
            let pcm = [if signal { 500 } else { 0 }; codec::FRAME_SAMPLES];
            let mut encoded = [0; codec::MAX_PACKET];
            let len = encoder.encode(&pcm, encoding, &mut encoded).unwrap();
            let accepted = sequence != 35;
            let sent = sender.send(
                Carrier {
                    id: FrameIdentity {
                        sequence,
                        slots: 1,
                        format: encoding.format,
                        source: 0,
                    },
                    now: (start + Duration::from_millis(sequence * 10)).into(),
                    signal,
                    current_source: true,
                    overhead,
                    nominal_codec_bytes: 80,
                },
                &encoded[..len],
                |protected, payload| {
                    let history = if protected { payload.len() - len } else { 0 };
                    if accepted {
                        submitted.push((overhead + payload.len(), history));
                        history_seen |= protected;
                        compact_seen |= !signal && !protected && payload.len() < len;
                    }
                    counters.record_audio_handoff(accepted, overhead + payload.len(), Some(history))
                },
            );
            assert_eq!(sent, accepted);
        }
        assert!(history_seen && compact_seen);
        assert_eq!(submitted.len(), 44);
        assert_eq!(
            counters.primary_wire_bytes.load(Ordering::Relaxed),
            submitted.iter().map(|(wire, _)| *wire as u64).sum::<u64>()
        );
        assert_eq!(
            counters.history_payload_bytes.load(Ordering::Relaxed),
            submitted
                .iter()
                .map(|(_, extra)| *extra as u64)
                .sum::<u64>()
        );
        assert!(counters.record_audio_handoff(true, overhead + 70, None));
        assert!(!counters.record_audio_handoff(false, overhead + 70, None));
        assert_eq!(counters.repeat_packets.load(Ordering::Relaxed), 1);
        assert_eq!(
            counters.repeat_wire_bytes.load(Ordering::Relaxed),
            (overhead + 70) as u64
        );
    }
}

#[test]
fn accepted_capture_burst_preserves_the_quiet_onset_and_every_following_primary() {
    let session = paused_capture_sender();
    let shared = &session.inner;
    shared.set_peer(Some(Peer {
        addr: bind(),
        epoch: [1; 16],
    }));
    shared.stopped.store(false, Ordering::Release);

    // All four blocks fit into one 4096-sample capture ring. The first sound
    // after silence is a one-LSB impulse exclusively on the right channel.
    let mut capture = [0; 4 * codec::FRAME_SAMPLES];
    capture[codec::FRAME_SAMPLES - 1] = -1;
    for (i, sample) in capture[codec::FRAME_SAMPLES..].iter_mut().enumerate() {
        *sample = ((i * 107 % 2001) as i16 - 1000) * 9;
    }
    assert_eq!(session.push_capture(&capture), capture.len());
    let plan =
        codec::Rate::default().primary_encoding(shared.preferences.policy().protection.strength());
    let mut reference = codec::PrimaryEncoder::new().unwrap();
    let expected: Vec<_> = capture
        .chunks_exact(codec::FRAME_SAMPLES)
        .map(|pcm| {
            let mut native = [0; codec::MAX_PACKET];
            let len = reference.encode(pcm, plan, &mut native).unwrap();
            native[..len].to_vec()
        })
        .collect();
    let mut seen = 0;
    transmit(
        shared,
        codec::PrimaryEncoder::new().unwrap(),
        |_, kind, body, _| {
            if kind == Kind::Lc3Audio {
                let header = &body[..codec::HEADER];
                let sequence = seen as u64;
                let history = header == codec::typed_header(sequence, true, 1, plan.format, true);
                assert_eq!(
                    header,
                    codec::typed_header(sequence, true, 1, plan.format, history)
                );
                // In this fixed profile, protected units prefix the primary with a history mask.
                let start = codec::HEADER + usize::from(history);
                assert_eq!(&body[start..start + expected[seen].len()], expected[seen]);
                seen += 1;
            }
            if kind == Kind::Ping {
                shared.stopped.store(true, Ordering::Release);
                thread::current().unpark();
            }
            true
        },
        |_, _, _| false,
    );
    assert_eq!(seen, expected.len());
    assert_eq!(session.stats().sent_signal_packets, seen as u64);
    assert_eq!(session.stats().dropped_capture_frames, 0);
}

#[cfg(feature = "audio-latency")]
#[test]
fn captured_idle_burst_reserves_the_onset_and_its_original_timing() {
    let session = paused_capture_sender();
    let shared = &session.inner;
    shared.set_peer(Some(Peer {
        addr: bind(),
        epoch: [1; 16],
    }));
    shared.stopped.store(false, Ordering::Release);
    shared.latency.peer_support.store(true, Ordering::Release);

    const FRAME: usize = codec::FRAME_SAMPLES;
    const ONSET_SLOT: usize = 138;
    const GAP_END: usize = ONSET_SLOT * FRAME + 254;
    const MARK_SLOT: usize = 39;
    let mut source = vec![0; (ONSET_SLOT + 2) * FRAME];
    source[GAP_END + 1] = -1;
    // A later right-channel transient can escape through LC3's overlap on
    // the next carrier. Compare both complete encoded primaries.
    for (i, sample) in source[(ONSET_SLOT + 1) * FRAME - 34..]
        .iter_mut()
        .enumerate()
    {
        *sample = if i % 2 == 0 {
            0
        } else {
            (i as i16 % 87 - 43) * 523
        };
    }

    let plan =
        codec::Rate::default().primary_encoding(shared.preferences.policy().protection.strength());
    let mut reference = codec::PrimaryEncoder::new().unwrap();
    let expected: Vec<_> = source
        .chunks_exact(FRAME)
        .enumerate()
        .filter_map(|(slot, pcm)| {
            let mut native = [0; codec::MAX_PACKET];
            let n = reference.encode(pcm, plan, &mut native).unwrap();
            (slot >= ONSET_SLOT).then(|| native[..n].to_vec())
        })
        .collect();

    assert_eq!(session.push_capture(&source[..2 * FRAME]), 2 * FRAME);
    let mut injected = false;
    let mut marked = Vec::new();
    let mut audible = 0;
    let mut probes = 0;
    transmit(
        shared,
        codec::PrimaryEncoder::new().unwrap(),
        |_, kind, body, _| {
            if kind == Kind::SilenceSpan && !injected {
                injected = true;
                let before = &source[2 * FRAME..MARK_SLOT * FRAME];
                let marker = &source[MARK_SLOT * FRAME..(MARK_SLOT + 1) * FRAME];
                let after = &source[(MARK_SLOT + 1) * FRAME..GAP_END];
                assert_eq!(session.push_capture(before), before.len());
                assert_eq!(
                    session.push_capture_timed(
                        marker,
                        CaptureTiming {
                            time_ns: monotonic_ns(),
                            uncertainty_ns: 0,
                        }
                    ),
                    marker.len()
                );
                assert_eq!(session.push_capture(after), after.len());
                assert_eq!(shared.capture.stored_len(), 0);
                let onset = &source[GAP_END..];
                assert_eq!(session.push_capture(onset), onset.len());
            }
            let primary = match kind {
                Kind::AfterSilence => {
                    let next = silence_run::FollowingAudio::read(body).unwrap();
                    Some((next.tag, next.audio))
                }
                Kind::Lc3Audio => Some((None, body)),
                Kind::TaggedLc3 => {
                    let (tag, audio) = body.split_at(latency::TAG_BYTES);
                    Some((latency::AudioTag::decode(tag), audio))
                }
                _ => None,
            };
            if let Some((tag, audio)) = primary {
                let header = &audio[..codec::HEADER];
                let word = u32::from_le_bytes(header.try_into().unwrap());
                let slot = (word & codec::SEQUENCE_MASK) as usize;
                if let Some(tag) = tag {
                    marked.push((slot, tag.frame));
                }
                if slot >= ONSET_SLOT {
                    assert_eq!(slot, ONSET_SLOT + audible);
                    let history =
                        header == codec::typed_header(slot as u64, true, 1, plan.format, true);
                    assert_eq!(
                        header,
                        codec::typed_header(slot as u64, true, 1, plan.format, history)
                    );
                    let start = codec::HEADER + usize::from(history);
                    assert_eq!(
                        &audio[start..start + expected[audible].len()],
                        expected[audible]
                    );
                    audible += 1;
                    if audible == expected.len() {
                        shared.stopped.store(true, Ordering::Release);
                    }
                }
            }
            if kind == Kind::Ping {
                probes += 1;
                assert!(injected && probes < 4, "missing capture or onset");
            }
            true
        },
        |_, _, _| false,
    );
    assert_eq!(marked, [(MARK_SLOT, lc3::DELAY_FRAMES)]);
    assert_eq!(audible, expected.len());
    assert_eq!(session.stats().dropped_capture_frames, 0);
}

#[test]
fn reauthenticating_between_zero_frames_requires_new_capture_idle_proof() {
    let session = paused_capture_sender();
    let shared = &session.inner;
    let peer = Peer {
        addr: bind(),
        epoch: [1; 16],
    };
    shared.set_peer(Some(peer));
    shared.stopped.store(false, Ordering::Release);
    let initial = [0; 2 * codec::FRAME_SAMPLES];
    assert_eq!(session.push_capture(&initial), initial.len());
    let mut rebound = false;
    let mut checked = false;
    transmit(
        shared,
        codec::PrimaryEncoder::new().unwrap(),
        |_, kind, _, _| {
            match kind {
                Kind::Lc3Audio if !rebound => {
                    // Same-address reauthentication invalidates the preceding peer
                    // snapshot even though the current batch still contains PCM.
                    shared.set_peer(Some(peer));
                    rebound = true;
                }
                Kind::Ping => {
                    assert!(rebound);
                    let zeros = [0; 5 * codec::FRAME_SAMPLES];
                    assert_eq!(session.push_capture(&zeros), 4096);
                    checked = true;
                    shared.stopped.store(true, Ordering::Release);
                    thread::current().unpark();
                }
                _ => {}
            }
            true
        },
        |_, _, _| false,
    );
    assert!(checked);
}

#[test]
fn capture_at_establishment_survives_a_stale_reader_and_stays_with_its_peer() {
    for (old_bound, same_peer) in [(false, false), (true, false), (true, true)] {
        let session = paused_capture_sender();
        let s = &session.inner;
        let peer = Peer {
            addr: bind(),
            epoch: [12; 16],
        };
        let old = if same_peer {
            peer
        } else {
            Peer {
                epoch: [11; 16],
                ..peer
            }
        };
        s.set_peer(old_bound.then_some(old));
        let earlier = [900; codec::FRAME_SAMPLES];
        let fresh = [-3200; codec::FRAME_SAMPLES];
        if old_bound {
            assert_eq!(session.push_capture(&earlier), earlier.len());
        }
        let source = s.capture_source.load(Ordering::Acquire);
        let generation = s.audio_evidence.link_generation.load(Ordering::Acquire);
        s.publish_peer(Some(peer), TransitionAges::default(), || {
            assert_ne!(
                generation,
                s.audio_evidence.link_generation.load(Ordering::Acquire)
            );
            assert!(s.capture_reader.try_lock().is_err());
            assert_eq!(session.push_capture(&fresh), fresh.len());
        });
        let mut block = [0; codec::FRAME_SAMPLES];
        assert_eq!(
            s.read_capture_source(&mut block, source, generation),
            CapturePacket::Expired
        );
        if same_peer {
            assert_eq!(s.read_capture_packet(&mut block), CapturePacket::Ready);
            assert_eq!(block, earlier);
        }
        assert_eq!(s.read_capture_packet(&mut block), CapturePacket::Ready);
        assert_eq!(block, fresh);
        assert_eq!(s.read_capture_packet(&mut block), CapturePacket::Pending);
        assert_eq!(
            s.dropped_capture.load(Ordering::Relaxed),
            if old_bound && !same_peer {
                (earlier.len() / CHANNELS) as u64
            } else {
                0
            }
        );
    }
}

#[test]
fn a_new_peers_first_capture_is_not_flushed_when_the_sender_resamples_its_route() {
    let session = paused_capture_sender();
    let s = &session.inner;
    let old = Peer {
        addr: "127.0.0.1:34561".parse().unwrap(),
        epoch: [1; 16],
    };
    let new = Peer {
        addr: "127.0.0.1:34562".parse().unwrap(),
        epoch: [2; 16],
    };
    s.set_peer(Some(old));
    s.stopped.store(false, Ordering::Release);
    assert_eq!(
        session.push_capture(&[900; 2 * codec::FRAME_SAMPLES]),
        2 * codec::FRAME_SAMPLES
    );
    let fresh = [-2800; codec::FRAME_SAMPLES];
    let plan =
        codec::Rate::default().primary_encoding(s.preferences.policy().protection.strength());
    let mut native = [0; codec::MAX_PACKET];
    let len = codec::PrimaryEncoder::new()
        .unwrap()
        .encode(&fresh, plan, &mut native)
        .unwrap();
    let mut seen = Vec::new();
    transmit(
        s,
        codec::PrimaryEncoder::new().unwrap(),
        |addr, kind, body, current| {
            if kind == Kind::Lc3Audio {
                seen.push(addr);
                if addr == old.addr {
                    s.set_peer(Some(new));
                    assert_eq!(session.push_capture(&fresh), fresh.len());
                    let submitted = s.send_with_retry(addr, kind, body, current, |_| {
                        panic!("superseded audio reached the write callback")
                    });
                    assert!(!submitted);
                    return false;
                } else {
                    assert_eq!(
                        body[..codec::HEADER],
                        codec::typed_header(0, true, 1, plan.format, false)
                    );
                    assert_eq!(body[codec::HEADER..], native[..len]);
                }
            }
            if addr == new.addr && kind == Kind::Ping {
                s.stopped.store(true, Ordering::Release);
                thread::current().unpark();
            }
            true
        },
        |_, _, _| false,
    );
    assert_eq!(seen, [old.addr, new.addr]);
    assert_eq!(
        s.dropped_capture.load(Ordering::Relaxed),
        (2 * codec::FRAME_SAMPLES / CHANNELS) as u64
    );
}

#[test]
fn unfinished_old_capture_publication_cannot_follow_the_replacement_binding() {
    let session = paused_capture_sender();
    let s = &session.inner;
    let old = Peer {
        addr: bind(),
        epoch: [21; 16],
    };
    let new = Peer {
        epoch: [22; 16],
        ..old
    };
    s.set_peer(Some(old));
    let earlier = [41; codec::FRAME_SAMPLES];
    let fresh = [72; codec::FRAME_SAMPLES];
    thread::scope(|scope| {
        let (entered, copying) = std::sync::mpsc::channel();
        let (release, resume) = std::sync::mpsc::channel();
        let producer = scope.spawn(|| {
            session.push_capture_with::<CHANNELS>(&earlier, Instant::now, move |_, _| {
                entered.send(()).unwrap();
                resume.recv().unwrap();
            })
        });
        copying.recv().unwrap();
        let bind = scope.spawn(|| {
            s.publish_peer(Some(new), TransitionAges::default(), || {
                assert_eq!(session.push_capture(&fresh), fresh.len());
            });
        });
        let transition_waiting = wait_until(Duration::from_secs(1), || s.peer.try_lock().is_err());
        release.send(()).unwrap();
        assert_eq!(producer.join().unwrap(), earlier.len());
        bind.join().unwrap();
        assert!(
            transition_waiting,
            "old publication must finish before the binding changes"
        );
    });
    let mut block = [0; codec::FRAME_SAMPLES];
    assert_eq!(s.read_capture_packet(&mut block), CapturePacket::Ready);
    assert_eq!(block, fresh);
    assert_eq!(s.read_capture_packet(&mut block), CapturePacket::Pending);
    assert_eq!(
        s.dropped_capture.load(Ordering::Relaxed),
        (earlier.len() / CHANNELS) as u64
    );
}
