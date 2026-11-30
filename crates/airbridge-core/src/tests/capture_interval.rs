#![cfg(feature = "audio-latency")]

use super::*;

const UNIT: usize = codec::FRAME_SAMPLES;
type Pcm = [i16; UNIT];

fn interval_sender() -> Session {
    let session = paused_capture_sender();
    let shared = &session.inner;
    shared.set_peer(Some(Peer {
        addr: bind(),
        epoch: [9; 16],
    }));
    shared.stopped.store(false, Ordering::Release);
    shared.latency.peer_support.store(true, Ordering::Release);
    session
}

fn tone(frames: usize, lane: usize) -> Vec<i16> {
    let mut pcm = vec![0; frames * CHANNELS];
    for (n, frame) in pcm.chunks_exact_mut(CHANNELS).enumerate() {
        let phase = std::f64::consts::TAU * 620.0 * n as f64 / f64::from(SAMPLE_RATE);
        frame[lane] = (16_000.0 * phase.cos()) as i16;
    }
    pcm
}

fn padded_units(source: &[i16]) -> Vec<Pcm> {
    let mut units = Vec::new();
    for chunk in source.chunks(UNIT) {
        let mut unit = [0; UNIT];
        unit[..chunk.len()].copy_from_slice(chunk);
        units.push(unit);
    }
    // The encoding window and decoding window each retain part of the note.
    units.extend([[0; UNIT]; 2]);
    units
}

fn submit(session: &Session, pcm: &[i16], timing: Option<CaptureTiming>) -> CaptureInterval {
    let (accepted, receipt) = session.push_capture_interval(pcm, timing);
    assert_eq!(accepted, pcm.len());
    receipt.unwrap()
}

// Let the sender service a verified end after its bounded tail is due.
fn finish_overdue(session: &Session, receipt: CaptureInterval) {
    session.finish_capture_interval_at(receipt, Instant::now() - Duration::from_millis(45));
}

fn sender_turn(
    session: &Session,
    mut after_primary: impl FnMut(usize),
) -> Vec<(Vec<u8>, Option<latency::AudioTag>)> {
    let shared = &session.inner;
    let mut sent = Vec::new();
    transmit(
        shared,
        codec::PrimaryEncoder::new().unwrap(),
        |_, kind, body, _| {
            match kind {
                Kind::Lc3Audio => sent.push((body.to_vec(), None)),
                Kind::TaggedLc3 => {
                    let (stamp, audio) = body.split_at(latency::TAG_BYTES);
                    let mut tag = latency::AudioTag::decode(stamp).unwrap();
                    tag.timing.time_ns += shared.timing_origin;
                    sent.push((audio.to_vec(), Some(tag)));
                }
                Kind::AfterSilence | Kind::SilenceSpan => {
                    panic!("scratch padding was published as observed silence");
                }
                Kind::Ping => {
                    shared.stopped.store(true, Ordering::Release);
                    thread::current().unpark();
                }
                _ => {}
            }
            if matches!(kind, Kind::Lc3Audio | Kind::TaggedLc3) {
                after_primary(sent.len());
            }
            true
        },
        |_, _, _| false,
    );
    sent
}

// Decode each actual wire primary through the receiver, including its reversible
// silence packing and optional history. An independently encoded, uncompressed
// primary using the specified PCM is the reference at the same playout deadline.
fn check_interval_audio(
    session: &Session,
    units: &[Pcm],
    tags: &[(usize, latency::AudioTag)],
    after_primary: impl FnMut(usize),
) -> Vec<Vec<i16>> {
    let sent = sender_turn(session, after_primary);
    assert_eq!(sent.len(), units.len());
    let observed_tags: Vec<_> = sent
        .iter()
        .enumerate()
        .filter_map(|(i, (_, tag))| tag.map(|tag| (i, tag)))
        .collect();
    assert_eq!(observed_tags, tags);
    let plan = codec::Rate::default()
        .primary_encoding(session.inner.preferences.policy().protection.strength());
    let mut encoder = codec::PrimaryEncoder::new().unwrap();
    let start = Instant::now();
    let mut reference = codec::Playback::new(codec::PrimaryDecoder::new().unwrap(), start);
    let mut received = codec::Playback::new(codec::PrimaryDecoder::new().unwrap(), start);
    let mut rendered = Vec::new();
    for (i, (unit, (body, _))) in units.iter().zip(sent).enumerate() {
        let mut encoded = [0; codec::MAX_PACKET];
        let len = encoder.encode(unit, plan, &mut encoded).unwrap();
        let signal = unit.iter().any(|&v| v != 0);
        let header = |protected| codec::typed_header(i as u64, signal, 1, plan.format, protected);
        let (actual_header, payload) = body.split_at(codec::HEADER);
        if actual_header == header(true) {
            assert_eq!(&payload[1..1 + len], &encoded[..len]);
        } else {
            assert_eq!(actual_header, header(false));
            let mut plain = [0; codec::MAX_PACKET];
            let n = codec::write_plain(plan.format, signal, &encoded[..len], &mut plain);
            assert_eq!(payload, &plain[..n]);
        }
        let when = start + Duration::from_millis(i as u64 * 10);
        let expected = [header(false).as_slice(), &encoded[..len]].concat();
        let render = |player: &mut codec::Playback, body: &[u8]| {
            assert_eq!(
                player.ingest(body, when),
                codec::Arrival::Accepted { signal }
            );
            let mut pcm = Vec::new();
            player.drain(when + Duration::from_millis(9), |samples, concealed| {
                assert!(!concealed);
                pcm.extend_from_slice(samples);
            });
            assert_eq!(pcm.len(), UNIT);
            pcm
        };
        let actual = render(&mut received, &body);
        assert_eq!(actual, render(&mut reference, &expected));
        rendered.push(actual);
    }
    assert_eq!(session.stats().dropped_capture_frames, 0);
    rendered
}

#[test]
fn interval_end_delivers_every_partial_or_aligned_native_unit_and_both_overlap_steps() {
    for frames in [1, 360, 479, 480, 481, 959] {
        let session = interval_sender();
        let input = tone(frames, 1);
        let last = (frames - 1) * CHANNELS;
        assert_eq!(session.push_capture(&input[..last]), last);
        let timing = CaptureTiming {
            time_ns: monotonic_ns(),
            uncertainty_ns: 0,
        };
        let receipt = submit(&session, &input[last..], Some(timing));
        finish_overdue(&session, receipt);
        session.finish_capture_interval(receipt);
        let decoded_at = frames - 1 + lc3::DELAY_FRAMES;
        let tags = [(
            decoded_at / (UNIT / CHANNELS),
            latency::AudioTag {
                frame: decoded_at % (UNIT / CHANNELS),
                timing,
            },
        )];
        let rendered = check_interval_audio(&session, &padded_units(&input), &tags, |_| {});
        assert_eq!(session.inner.capture.read_cursor(), input.len());
        if frames == 480 {
            assert!(
                rendered[2]
                    .chunks_exact(CHANNELS)
                    .any(|frame| frame[1] != 0),
                "the second zero-input successor still has decoded right-channel PCM"
            );
        }
    }
}

#[test]
fn successive_intervals_share_the_native_overlap_as_soon_as_pcm_is_available() {
    for before_send in [true, false] {
        let session = interval_sender();
        let first = tone(33, 0);
        let end = submit(&session, &first, None);
        if before_send {
            session.finish_capture_interval(end);
        } else {
            finish_overdue(&session, end);
        }
        let next = tone(114, 1);
        let timing = CaptureTiming {
            time_ns: monotonic_ns(),
            uncertainty_ns: 0,
        };
        let resume = || {
            let end = submit(&session, &next, Some(timing));
            finish_overdue(&session, end);
        };
        let mut source = first.clone();
        let next_slot = if before_send {
            // Queued before the sender takes anything. Both sources fit in one unit.
            resume();
            0
        } else {
            // The sender has already committed a padded first unit at this point.
            source.resize(UNIT, 0);
            1
        };
        let tag = latency::AudioTag {
            frame: lc3::DELAY_FRAMES
                + if before_send {
                    first.len() / CHANNELS
                } else {
                    0
                },
            timing,
        };
        source.extend_from_slice(&next);
        check_interval_audio(
            &session,
            &padded_units(&source),
            &[(next_slot, tag)],
            |sent| {
                if !before_send && sent == 1 {
                    resume();
                }
            },
        );
        assert_eq!(
            session.inner.capture.read_cursor(),
            first.len() + next.len()
        );
    }
}

#[test]
fn a_callback_stall_keeps_the_unfinished_pcm_and_emits_no_overlap() {
    let session = interval_sender();
    let input = tone(501, 1);
    submit(&session, &input, None);
    check_interval_audio(&session, &[input[..UNIT].try_into().unwrap()], &[], |_| {});
    assert_eq!(session.inner.capture.read_cursor(), UNIT);
    assert_eq!(session.inner.capture.len(), input.len() - UNIT);
}

#[test]
fn a_silent_final_sample_can_carry_its_capture_time_into_one_successor() {
    let session = interval_sender();
    let silence = [0; UNIT];
    let last = (479 - 1) * CHANNELS;
    assert_eq!(session.push_capture(&silence[..last]), last);
    let timing = CaptureTiming {
        time_ns: monotonic_ns(),
        uncertainty_ns: 0,
    };
    let end = submit(&session, &silence[last..last + CHANNELS], Some(timing));
    finish_overdue(&session, end);
    let frame = last / CHANNELS + lc3::DELAY_FRAMES - UNIT / CHANNELS;
    let rendered = check_interval_audio(
        &session,
        &[silence, silence],
        &[(1, latency::AudioTag { frame, timing })],
        |_| {},
    );
    assert!(rendered.iter().flatten().all(|&sample| sample == 0));
    assert_eq!(session.stats().sent_signal_packets, 0);
}

#[test]
fn captured_silent_successors_already_carry_the_overlapping_end_of_a_note() {
    let session = interval_sender();
    let mut captured = tone(480, 1);
    captured.resize(3 * UNIT, 0);
    let end = submit(&session, &captured, None);
    finish_overdue(&session, end);
    let expected: Vec<Pcm> = captured
        .chunks_exact(UNIT)
        .map(|unit| unit.try_into().unwrap())
        .collect();
    check_interval_audio(&session, &expected, &[], |_| {});
    assert_eq!(session.stats().sent_signal_packets, 1);
}

#[test]
fn timestamps_on_both_sides_restore_short_gaps_in_stereo_pcm() {
    for gap_ms in [2, 5, 9] {
        let session = interval_sender();
        let first = tone(48, 0);
        let latest = tone(120, 1);
        let timing = CaptureTiming {
            time_ns: monotonic_ns(),
            uncertainty_ns: 0,
        };
        let end = submit(&session, &first, Some(timing));
        session.finish_capture_interval(end);
        // The sender stays paused and both stamps refer to past input. Exact
        // gap length comes from the stamps even if the callback arrives late.
        thread::sleep(Duration::from_millis(12));
        let resumed = CaptureTiming {
            time_ns: timing.time_ns + (gap_ms + 1) * 1_000_000,
            uncertainty_ns: 0,
        };
        let end = submit(&session, &latest, Some(resumed));
        finish_overdue(&session, end);
        let mut source = first;
        source.resize(source.len() + (48 * gap_ms as usize * CHANNELS), 0);
        source.extend_from_slice(&latest);
        let first_stamp = latency::AudioTag {
            frame: lc3::DELAY_FRAMES,
            timing,
        };
        check_interval_audio(
            &session,
            &padded_units(&source),
            &[(0, first_stamp)],
            |_| {},
        );
        assert_eq!(session.inner.capture.read_cursor(), (48 + 120) * CHANNELS);
    }
}

#[test]
fn a_resumed_capture_mark_follows_only_the_proven_gap_between_error_bars() {
    let session = interval_sender();
    let first = tone(48, 0);
    let second = tone(60, 1);
    let at = monotonic_ns();
    let shared = &session.inner;
    // The first stamp establishes source position before the peer accepts
    // measurement marks. Only the resumed sample is tagged on the wire.
    shared.latency.peer_support.store(false, Ordering::Release);
    let first_timing = CaptureTiming {
        time_ns: at,
        uncertainty_ns: 250_000,
    };
    let end = submit(&session, &first, Some(first_timing));
    session.finish_capture_interval(end);
    shared.latency.peer_support.store(true, Ordering::Release);
    let timing = CaptureTiming {
        time_ns: at + 6_000_000,
        uncertainty_ns: 750_000,
    };
    let end = submit(&session, &second, Some(timing));
    finish_overdue(&session, end);
    // The centers leave five ms after the first 48 frames. The two error
    // bounds leave four ms of guaranteed silence.
    let mut source = first;
    source.resize((48 + 192) * CHANNELS, 0);
    source.extend_from_slice(&second);
    let tag = latency::AudioTag {
        frame: 48 + 192 + lc3::DELAY_FRAMES,
        timing,
    };
    check_interval_audio(&session, &padded_units(&source), &[(0, tag)], |_| {});
}

#[test]
fn ending_a_full_fifo_drains_its_exact_accepted_prefix() {
    let session = interval_sender();
    let input: Vec<i16> = (0..4096 + 18).map(|n| n as i16 - 2_000).collect();
    let (accepted, end) = session.push_capture_interval(&input, None);
    assert_eq!(accepted, 4096);
    finish_overdue(&session, end.unwrap());
    let shared = &session.inner;
    let mut packet = [0; UNIT];
    let mut chunks = input[..accepted].chunks_exact(UNIT);
    for chunk in &mut chunks {
        assert_eq!(
            shared.read_capture_packet(&mut packet),
            CapturePacket::Ready
        );
        assert_eq!(packet.as_slice(), chunk);
    }
    let tail = chunks.remainder();
    assert!(matches!(shared.read_capture_packet(&mut packet),
        CapturePacket::Padded(layout) if layout.captured == tail.len()));
    assert_eq!(&packet[..tail.len()], tail);
    assert!(packet[tail.len()..].iter().all(|&sample| sample == 0));
    assert_eq!(shared.capture.read_cursor(), accepted);
    assert_eq!(shared.capture.len(), 0);
    assert_eq!(session.stats().dropped_capture_frames, 9);
}

#[test]
fn finishing_an_older_receipt_waits_for_an_inflight_write_and_preserves_the_new_pcm() {
    let session = interval_sender();
    let shared = &session.inner;
    let old = submit(&session, &[11, -12], None);
    thread::scope(|scope| {
        let (entered, writing) = std::sync::mpsc::channel();
        let (release, resume) = std::sync::mpsc::channel();
        let writer = scope.spawn(|| {
            session.push_capture_with::<CHANNELS>(&[21, -22], Instant::now, move |_, _| {
                entered.send(()).unwrap();
                resume.recv().unwrap();
            })
        });
        writing.recv().unwrap();
        let finish = scope.spawn(|| finish_overdue(&session, old));
        let waiting = wait_until(Duration::from_secs(1), || {
            shared.capture_reader.try_lock().is_err()
        });
        release.send(()).unwrap();
        assert_eq!(writer.join().unwrap(), CHANNELS);
        finish.join().unwrap();
        assert!(waiting);
    });
    let mut packet = [0; UNIT];
    assert_eq!(
        shared.read_capture_packet(&mut packet),
        CapturePacket::Pending
    );
    assert_eq!(session.push_capture(&[1; UNIT - 4]), UNIT - 4);
    assert_eq!(
        shared.read_capture_packet(&mut packet),
        CapturePacket::Ready
    );
    assert_eq!(&packet[..4], &[11, -12, 21, -22]);
    assert!(packet[4..].iter().all(|&v| v == 1));
}

#[test]
fn changing_the_source_or_binding_cancels_armed_ends_and_rejects_late_receipts() {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Change {
        Source,
        SamePeer,
        NewPeer,
    }
    for change in [Change::Source, Change::SamePeer, Change::NewPeer] {
        for armed in [false, true] {
            let session = interval_sender();
            let shared = &session.inner;
            let end = submit(&session, &[13, -14], None);
            if armed {
                finish_overdue(&session, end);
            }
            let peer = shared.peer.lock().unwrap().current.unwrap();
            match change {
                Change::Source => session.retire_capture_source(),
                Change::SamePeer => shared.set_peer(Some(peer)),
                Change::NewPeer => shared.set_peer(Some(Peer {
                    epoch: [83; 16],
                    ..peer
                })),
            }
            // A same-peer rebind retains admitted PCM, including an unfinished unit.
            let retained = if change == Change::SamePeer {
                CHANNELS
            } else {
                0
            };
            assert_eq!(shared.capture.len(), retained);
            let generation = shared.capture.idle_generation();
            finish_overdue(&session, end);
            assert_eq!(shared.capture.idle_generation(), generation);
            let mut packet = [0; UNIT];
            assert_eq!(
                shared.read_capture_packet(&mut packet),
                CapturePacket::Pending
            );
            assert_eq!(session.push_capture(&packet[retained..]), UNIT - retained);
            assert_eq!(
                shared.read_capture_packet(&mut packet),
                CapturePacket::Ready
            );
            if retained != 0 {
                assert_eq!(&packet[..retained], &[13, -14]);
            }
        }
    }
}

#[test]
fn expired_capture_cannot_be_resurrected_by_a_verified_interval_end() {
    let session = interval_sender();
    let shared = &session.inner;
    let end = submit(&session, &[1; 4096], None);
    finish_overdue(&session, end);
    // Only sustained rejection of competing source expires the admitted tail.
    let first_rejection = Instant::now() - CAPTURE_STALE_TIME;
    for step in 0..=CAPTURE_STALE_TIME.as_millis().div_ceil(10) as u64 {
        let at = first_rejection + Duration::from_millis(step * 10);
        assert_eq!(session.push_capture_with::<CHANNELS>(&[2; UNIT], || at, |_, _| {}), 0);
    }
    let (accepted, receipt) = session.push_capture_interval(&[2; UNIT], None);
    assert_eq!(accepted, 0);
    assert!(receipt.is_none());
    let mut packet = [0; UNIT];
    assert_eq!(
        shared.read_capture_packet(&mut packet),
        CapturePacket::Expired
    );
    finish_overdue(&session, end);
    let source = shared.capture_source.load(Ordering::Acquire);
    let generation = shared
        .audio_evidence
        .link_generation
        .load(Ordering::Acquire);
    assert_eq!(
        shared.next_capture_unit(&mut packet, source, generation, true),
        CapturePacket::Pending
    );
    assert_eq!(shared.capture.len(), 0);
    assert_eq!(session.push_capture(&[7, -7]), CHANNELS);
    assert_eq!(
        shared.read_capture_packet(&mut packet),
        CapturePacket::Pending
    );
}

#[test]
fn stopped_and_foreign_sessions_reject_otherwise_matching_receipts() {
    let session = interval_sender();
    let foreign = interval_sender();
    let end = submit(&session, &[3, -3], None);
    submit(&foreign, &[5, -5], None);
    session.inner.stopped.store(true, Ordering::Release);
    for candidate in [&session, &foreign] {
        let shared = &candidate.inner;
        let before = shared.capture.idle_generation();
        finish_overdue(candidate, end);
        assert_eq!(shared.capture.idle_generation(), before);
        assert_eq!(
            shared.read_capture_packet(&mut [0; UNIT]),
            CapturePacket::Pending
        );
        assert_eq!(shared.capture.len(), CHANNELS);
    }
}

#[path = "capture_mix_position.rs"]
mod capture_mix_position;

#[test]
fn live_opus_to_lc3_switch_drains_marked_quiet_tail_before_reading_returned_audio() {
    let session = interval_sender();
    let shared = &session.inner;
    shared.peer_opus_generation.store(
        shared.audio_evidence.link_generation.load(Ordering::Acquire),
        Ordering::Release,
    );
    session
        .set_send_codec_preference(SendCodecPreference {
            codec: SendCodec::Opus,
            ..Default::default()
        })
        .expect("select Opus for the timing fixture");
    let timing = CaptureTiming { time_ns: monotonic_ns(), uncertainty_ns: 0 };
    assert_eq!(session.push_capture(&[0; UNIT - CHANNELS]), UNIT - CHANNELS);
    submit(&session, &[1024; CHANNELS], Some(timing));
    let mut resumed = [0; UNIT];
    resumed[..CHANNELS].fill(2048);
    let sent = sender_turn(&session, |count| {
        if count == 1 {
            session
                .set_send_codec_preference(SendCodecPreference::default())
                .expect("return to LC3 for the timing fixture");
            assert_eq!(session.push_capture(&resumed), UNIT);
        }
    });
    assert_eq!(sent.len(), 4);
    let mut pcm = Vec::new();
    let now = Instant::now();
    let mut player = codec::Playback::new(codec::PrimaryDecoder::new().unwrap(), now);
    for (i, (body, _)) in sent.iter().enumerate() {
        let when = now + Duration::from_millis(i as u64 * 10);
        assert!(matches!(player.ingest(body, when), codec::Arrival::Accepted { .. }));
        player.drain(when + Duration::from_millis(9), |samples, concealed| {
            assert!(!concealed);
            pcm.extend(samples.chunks_exact(CHANNELS).map(|frame| frame[0]));
        });
    }
    let frames = UNIT / CHANNELS;
    let tail = sent[1].1.expect("delayed Opus capture mark");
    assert_eq!(tail.timing, timing);
    for (slot, marked) in [(1, tail.frame), (3, lc3::DELAY_FRAMES)] {
        let (index, peak) = pcm[slot * frames..(slot + 1) * frames].iter().enumerate()
            .max_by_key(|(_, value)| value.unsigned_abs()).unwrap();
        assert!(peak.unsigned_abs() > 10 && index.abs_diff(marked) <= 2,
            "slot {slot}: returned peak {peak} at {index}, mark at {marked}");
    }
    assert_eq!(shared.capture.read_cursor(), 2 * UNIT);
}
