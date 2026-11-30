use super::*;

fn stereo_input(first: usize, slots: u8) -> Vec<i16> {
    (first..first + FRAME_SAMPLES / CHANNELS * usize::from(slots))
        .flat_map(|frame| {
            let phase = std::f64::consts::TAU * frame as f64 / f64::from(SAMPLE_RATE);
            [500.0, 1_300.0].map(|hz| (8_000.0 * (phase * hz).sin()) as i16)
        })
        .collect()
}

// Whole cycles in 10 ms make the two channels distinguishable without assuming
// a codec-specific phase or gain.
fn tone_energy(pcm: &[i16], channel: usize, hz: f64) -> f64 {
    let mut real = 0.0;
    let mut imaginary = 0.0;
    for (frame, pair) in pcm.chunks_exact(CHANNELS).enumerate() {
        let phase = std::f64::consts::TAU * hz * frame as f64 / f64::from(SAMPLE_RATE);
        let sample = f64::from(pair[channel]);
        real += sample * phase.cos();
        imaginary += sample * phase.sin();
    }
    real.hypot(imaginary)
}

fn through_playback(plan: PrimaryEncoding, slots: u8, expected: PrimaryFormat) -> Vec<i16> {
    let now = Instant::now();
    let mut encoder = PrimaryEncoder::new().unwrap();
    let mut playback = Playback::new(PrimaryDecoder::new().unwrap(), now);
    assert_eq!(plan.format, expected);
    let mut output = Vec::new();
    for packet in 0..8 {
        let sequence = packet * u64::from(slots);
        let input = stereo_input(sequence as usize * (FRAME_SAMPLES / CHANNELS), slots);
        let mut bytes = [0; MAX_PACKET];
        let size = encoder.encode(&input, plan, &mut bytes).unwrap();
        assert_eq!(size, plan.bitrate() * usize::from(slots) / 800);
        let header = typed_header(sequence, true, slots, plan.format, false);
        let body = [&header[..], &bytes[..size]].concat();
        let arrival = now + Duration::from_millis(sequence * 10);
        if packet == 0 {
            // Reject a partial channel or partial aggregate without advancing
            // the slot. A complete record can still supply that same audio.
            assert_eq!(
                playback.ingest(&body[..body.len() - 1], arrival),
                Arrival::Ignored
            );
        }
        assert_eq!(
            playback.ingest(&body, arrival),
            Arrival::Accepted { signal: true }
        );
        let before = output.len();
        playback.drain(arrival + JITTER_HOLD, |pcm, concealed| {
            assert!(!concealed);
            output.extend_from_slice(pcm);
        });
        assert_eq!(output.len() - before, input.len());
    }
    let evidence = playback.take_decode_evidence();
    assert_eq!(evidence.original_frames, (output.len() / CHANNELS) as u64);
    assert_eq!((evidence.fec_frames, evidence.plc_frames), (0, 0));

    let first_missing = now + Duration::from_millis(8 * u64::from(slots) * 10) + JITTER_HOLD;
    let mut concealed_samples = 0;
    playback.drain(first_missing, |pcm, concealed| {
        assert!(concealed);
        concealed_samples += pcm.len();
    });
    assert_eq!(concealed_samples, FRAME_SAMPLES * usize::from(slots));
    let loss = playback.take_decode_evidence();
    assert_eq!((loss.original_frames, loss.fec_frames), (0, 0));
    assert_eq!(loss.plc_frames, (concealed_samples / CHANNELS) as u64);
    output
}

#[test]
fn normal_live_profile_preserves_two_distinct_stereo_lc3_lanes() {
    for (rate, expected_primary) in [(START_RATE, 56_000), (MAX_RATE, 160_000)] {
        let plan = PrimaryEncoding::with_budget(rate, rate - rate / 8, 1);
        assert_eq!(plan.bitrate(), expected_primary);
        let decoded = through_playback(plan, 1, PrimaryFormat::Lc3Stereo10);
        let settled = &decoded[2 * FRAME_SAMPLES..];
        for (channel, wanted, other) in [(0, 500.0, 1_300.0), (1, 1_300.0, 500.0)] {
            let signal = tone_energy(settled, channel, wanted);
            assert!(signal > 0.0 && signal > 3.0 * tone_energy(settled, channel, other));
        }
    }
}

#[test]
fn constrained_mono_lc3_preserves_time_and_audio_from_both_input_lanes() {
    let decoded = through_playback(
        PrimaryEncoding::new(MIN_RATE, 2),
        2,
        PrimaryFormat::Lc3Mono20,
    );
    let settled = &decoded[2 * FRAME_SAMPLES..];
    assert!(settled
        .chunks_exact(CHANNELS)
        .all(|pair| pair[0] == pair[1]));
    let floor = tone_energy(settled, 0, 2_100.0);
    for wanted in [500.0, 1_300.0] {
        let signal = tone_energy(settled, 0, wanted);
        assert!(signal > 0.0 && signal > 3.0 * floor);
    }
}

fn burst_arrival(now: Instant, seq: u64) -> Instant {
    match seq {
        0 => now,
        1..=15 => now + JITTER_HOLD + Duration::from_micros(250 * seq),
        _ => now + JITTER_HOLD + Duration::from_micros(3750) + FRAME_TIME * (seq - 15) as u32,
    }
}

#[test]
fn reanchor_decodes_the_bounded_contiguous_lc3_suffix_in_source_order() {
    let now = Instant::now();
    let base = SEQUENCE_MODULUS - 6;
    let mut playback = Playback::new(PrimaryDecoder::new().unwrap(), now);
    let mut encoder = PrimaryEncoder::new().unwrap();
    let plan = PrimaryEncoding::new(START_RATE, 1);
    let mut sources = Vec::new();
    for offset in 0..16 {
        let mut input = stereo_input(offset * FRAME_SAMPLES / CHANNELS, 1);
        for sample in &mut input {
            *sample = (*sample / 16) * (offset as i16 + 1);
        }
        let mut bytes = [0; MAX_PACKET];
        let n = encoder.encode(&input, plan, &mut bytes).unwrap();
        accept_source(
            &mut playback,
            base + offset as u64,
            plan.format,
            &bytes[..n],
            burst_arrival(now, offset as u64),
        );
        sources.push(bytes[..n].to_vec());
        if offset == 0 {
            playback.drain(now + JITTER_HOLD, |_, concealed| assert!(!concealed));
            assert_eq!(playback.take_decode_evidence().original_frames, 480);
        }
    }

    // All fifteen follow-on sources arrived intact before the next decode.
    // Preserve the newest twelve within the normal reorder window.
    let mut reference = PrimaryDecoder::new().unwrap();
    let mut expected = Vec::new();
    for (i, bytes) in sources[4..].iter().enumerate() {
        let mut pcm = [0; FRAME_SAMPLES];
        assert_eq!(reference.decode_original(plan.format, bytes, &mut pcm), 1);
        if i == 0 {
            ramp(&mut pcm, true);
        }
        expected.extend_from_slice(&pcm);
    }
    let mut decoded = Vec::new();
    while !playback.blocks.is_empty() {
        playback.drain(playback.deadline.unwrap(), |pcm, concealed| {
            assert!(!concealed);
            decoded.extend_from_slice(pcm);
        });
    }
    let evidence = playback.take_decode_evidence();
    assert_eq!(
        (decoded.len() / CHANNELS, evidence.reorder_discarded_slots),
        (12 * FRAME_SAMPLES / CHANNELS, 3)
    );
    assert!(
        decoded == expected,
        "retained frames must decode once in source order"
    );
    assert_eq!(evidence.original_frames, (decoded.len() / CHANNELS) as u64);
    assert_eq!(
        (
            evidence.fec_frames,
            evidence.plc_frames,
            playback.take_lost_packets()
        ),
        (0, 0, 0)
    );
    assert_eq!(playback.next, Some(base + 16));
}

fn fixed_lc3_source() -> (PrimaryFormat, Vec<u8>) {
    let mut encoder = PrimaryEncoder::new().unwrap();
    let plan = PrimaryEncoding::new(START_RATE, 1);
    let mut bytes = [0; MAX_PACKET];
    let n = encoder
        .encode(&stereo_input(0, 1), plan, &mut bytes)
        .unwrap();
    (plan.format, bytes[..n].to_vec())
}

fn accept_source(
    playback: &mut Playback,
    seq: u64,
    format: PrimaryFormat,
    bytes: &[u8],
    at: Instant,
) {
    let header = typed_header(seq, true, 1, format, false);
    let body = [&header[..], bytes].concat();
    assert_eq!(
        playback.ingest(&body, at),
        Arrival::Accepted { signal: true }
    );
}

#[test]
fn reanchor_expires_stale_lc3_and_does_not_reprime_mature_retained_audio() {
    let now = Instant::now();
    let (format, bytes) = fixed_lc3_source();
    let later = now + Duration::from_secs(1);
    for (first_fresh, later, expected_first) in [
        (9, later, 9),
        (12, later, 12),
        (12, now + Duration::from_millis(115), 11),
    ] {
        let mut playback = Playback::new(PrimaryDecoder::new().unwrap(), now);
        for seq in 0..=12 {
            let t = if seq < first_fresh { now } else { later };
            accept_source(&mut playback, seq, format, &bytes, t);
        }
        let retained_predecessors = expected_first < 12;
        let due = if retained_predecessors {
            later
        } else {
            later + JITTER_HOLD
        };
        assert_eq!(playback.next, Some(expected_first));
        assert_eq!(playback.deadline, Some(due));
        playback.drain(due - Duration::from_nanos(1), |_, _| panic!("early decode"));
        for expected in expected_first..=12 {
            assert_eq!(playback.next, Some(expected));
            let mut produced = 0;
            playback.drain(playback.deadline.unwrap(), |pcm, concealed| {
                assert!(!concealed);
                produced += pcm.len() / CHANNELS;
            });
            assert_eq!(produced, FRAME_SAMPLES / CHANNELS);
        }
        let evidence = playback.take_decode_evidence();
        assert_eq!(evidence.reorder_discarded_slots, expected_first);
        assert_eq!(evidence.original_frames, (13 - expected_first) * 480);
        assert_eq!(playback.take_lost_packets(), 0);
    }
}

#[test]
fn reanchor_returns_to_ordinary_lc3_deadlines_during_continued_input() {
    let now = Instant::now();
    let mut playback = Playback::new(PrimaryDecoder::new().unwrap(), now);
    let (format, bytes) = fixed_lc3_source();
    let mut renders = Vec::new();
    let mut drain_one = |playback: &mut Playback| {
        let deadline = playback.deadline.unwrap();
        let seq = playback.next.unwrap();
        playback.drain(deadline, |pcm, concealed| {
            assert!(!concealed);
            assert_eq!(pcm.len(), FRAME_SAMPLES);
            renders.push((seq, deadline - burst_arrival(now, seq)));
        });
    };
    for seq in 0..=450 {
        while playback
            .deadline
            .is_some_and(|due| due < burst_arrival(now, seq))
        {
            drain_one(&mut playback);
        }
        accept_source(&mut playback, seq, format, &bytes, burst_arrival(now, seq));
    }
    while !playback.blocks.is_empty() {
        drain_one(&mut playback);
    }
    let (first, first_age) = renders[1];
    let (_, last_burst_age) = renders.iter().copied().find(|&(seq, _)| seq == 15).unwrap();
    let steady = renders[renders
        .iter()
        .rposition(|&(_, age)| age != JITTER_HOLD)
        .unwrap()
        + 1]
    .0;
    eprintln!("first source {first} age {first_age:?}, final burst source age {last_burst_age:?}, ordinary hold resumes at source {steady}");
    assert!(renders
        .iter()
        .map(|&(seq, _)| seq)
        .eq([0].into_iter().chain(4..=450)));
    assert!(first_age <= FRAME_TIME);
    assert!(last_burst_age <= FRAME_TIME * MAX_REORDER as u32);
    assert!(
        steady <= 415,
        "ordinary 8 ms hold must return within four seconds of source 15"
    );
    let evidence = playback.take_decode_evidence();
    assert_eq!(evidence.reorder_discarded_slots, 3);
    assert_eq!(evidence.original_frames, renders.len() as u64 * 480);
    assert_eq!(
        (
            evidence.fec_frames,
            evidence.plc_frames,
            playback.take_lost_packets()
        ),
        (0, 0, 0)
    );
}

#[test]
fn consecutive_ready_sources_have_a_bounded_lifetime_and_storage_separate_from_disorder() {
    let start = Instant::now();
    let mut playback = Playback::new(PrimaryDecoder::new().unwrap(), start);
    let (format, bytes) = fixed_lc3_source();
    let room = Some(OutputCapacity {
        staging_advance: 0,
        writable_frames: 4096,
        route_frames: 0,
        playing_route: None,
        callback_frames: 0,
        stable_callback: None,
    });
    let body = |seq| {
        [
            typed_header(seq, true, 1, format, false).as_slice(),
            &bytes[..],
        ]
        .concat()
    };
    for seq in 0..30 {
        assert_eq!(
            playback.ingest_record(&body(seq), start, None, false, room),
            Arrival::Accepted { signal: true }
        );
    }
    let kept = MAX_READY_SLOTS;
    assert_eq!(kept, 28);
    assert_eq!(playback.blocks.len(), kept);
    assert_eq!(playback.next, Some(2));
    assert_eq!(playback.take_decode_evidence().reorder_discarded_slots, 2);
    let expires = playback
        .blocks
        .iter()
        .find(|b| b.sequence == 16)
        .unwrap()
        .expires;
    assert_eq!(expires, start + FRAME_TIME * MAX_READY_SLOTS as u32);
    assert_eq!(
        playback.ingest_record(&body(16), expires - FRAME_TIME, None, false, room),
        Arrival::Ignored
    );
    assert_eq!(
        playback
            .blocks
            .iter()
            .find(|b| b.sequence == 16)
            .unwrap()
            .expires,
        expires
    );

    playback.reset(start);
    for seq in (0..=17).filter(|&seq| seq != 11) {
        assert_eq!(
            playback.ingest_record(&body(seq), start, None, false, room),
            Arrival::Accepted { signal: true }
        );
    }
    assert!(playback.blocks.len() <= MAX_REORDER as usize);
    assert_eq!(playback.next, Some(12));
    assert_eq!(playback.take_decode_evidence().reorder_discarded_slots, 11);
}

fn check_startup_reorder(order: &[usize], last: usize, repeat: Option<usize>, prefill: usize) {
    let start = Instant::now();
    let plan = PrimaryEncoding::new(START_RATE, 1);
    let mut encoder = PrimaryEncoder::new().unwrap();
    let mut reference = PrimaryDecoder::new().unwrap();
    let mut records = Vec::new();
    let mut expected = Vec::new();
    for source in 0..=last {
        let mut input = stereo_input(source * FRAME_SAMPLES / CHANNELS, 1);
        for sample in &mut input {
            *sample = (*sample / 16) * (source as i16 + 1);
        }
        let mut bytes = [0; MAX_PACKET];
        let count = encoder.encode(&input, plan, &mut bytes).unwrap();
        let mut pcm = [0; FRAME_SAMPLES];
        let missing = !order.contains(&source);
        if missing {
            reference.decode_plc(&mut pcm);
        } else {
            assert_eq!(
                reference.decode_original(plan.format, &bytes[..count], &mut pcm),
                1
            );
        }
        if source == 0 {
            ramp(&mut pcm, true);
        }
        expected.push((pcm, missing));
        let header = typed_header(source as u64, true, 1, plan.format, false);
        records.push([header.as_slice(), &bytes[..count]].concat());
    }
    let mut playback = Playback::new(PrimaryDecoder::new().unwrap(), start);
    let queue = crate::ring::SampleRing::new(crate::playout::BUFFER_SAMPLES);
    let reference_queue = crate::ring::SampleRing::new(crate::playout::BUFFER_SAMPLES);
    let renderer = crate::playout::Playout::new();
    let reference_renderer = crate::playout::Playout::new();
    let lead = vec![0; prefill * CHANNELS];
    assert_eq!(queue.push(&lead), lead.len());
    assert_eq!(reference_queue.push(&lead), lead.len());
    let target = crate::PLAYOUT_TARGET_FRAMES;
    let capacity = || crate::output_capacity(&queue, 0);
    let mut emitted = 0;
    let mut next_callback = start + Duration::from_millis(4);
    let mut furnished = 0;
    let mut first_furnished = None;
    let mut short_callbacks = Vec::new();
    #[cfg(feature = "audio-latency")]
    let mut rendered_center = vec![None; expected.len()];
    let mut render_through = |time: Instant| {
        while next_callback <= time {
            let mut actual = [0; 4 * FRAMES_PER_MS * CHANNELS];
            let mut wanted = [0; 4 * FRAMES_PER_MS * CHANNELS];
            let played = renderer.render(&queue, &mut actual, target);
            let reference = reference_renderer.render(&reference_queue, &mut wanted, target);
            assert_eq!((played.dropped_frames, reference.dropped_frames), (0, 0));
            assert_eq!(played.samples, reference.samples);
            assert!(
                actual == wanted,
                "callback PCM differs at {:?}",
                next_callback - start
            );
            #[cfg(feature = "audio-latency")]
            if let Some(mapping) = played.source {
                for (i, seen) in rendered_center.iter_mut().enumerate() {
                    let cursor =
                        lead.len() + i * FRAME_SAMPLES + (FRAME_SAMPLES / CHANNELS / 2) * CHANNELS;
                    if let Some((frame, _)) = mapping.output_for(cursor) {
                        assert!(frame < played.samples / CHANNELS);
                        seen.get_or_insert(next_callback - start + frame_duration(frame));
                    }
                }
            }
            if played.samples > 0 {
                first_furnished.get_or_insert(next_callback - start);
            }
            if first_furnished.is_some()
                && played.samples < actual.len()
                && queue.read_cursor() < lead.len() + expected.len() * FRAME_SAMPLES
            {
                short_callbacks.push(next_callback - start);
            }
            furnished += played.samples;
            next_callback += Duration::from_millis(4);
        }
    };
    let mut poll = |p: &mut Playback, at: Instant| {
        render_through(at);
        p.drain_to_output(
            at,
            || (renderer.recovery_epoch(), capacity()),
            |_, _, _| 0,
            |epoch, pcm, concealed, recovery, _, buffered| {
                let (wanted, missing) = &expected[emitted];
                assert_eq!(concealed, *missing, "concealment at source {emitted}");
                assert!(pcm == wanted, "decoder PCM differs at source {emitted}");
                assert_eq!(recovery, 0);
                renderer.set_buffered_source(epoch, buffered);
                reference_renderer
                    .set_buffered_source(reference_renderer.recovery_epoch(), buffered);
                assert_eq!(queue.push(pcm), pcm.len());
                assert_eq!(reference_queue.push(wanted), wanted.len());
                assert!(queue.len() / CHANNELS <= OUTPUT_CEILING);
                emitted += 1;
            },
        );
    };
    for (arrival, &source) in order.iter().enumerate() {
        let at = start + Duration::from_micros(250 * arrival as u64);
        let cursor = playback.next;
        let deadline = playback.deadline;
        assert_eq!(
            playback.ingest_record(
                &records[source],
                at,
                None,
                repeat == Some(source),
                Some(capacity())
            ),
            if repeat == Some(source) {
                Arrival::Repeat
            } else {
                Arrival::Accepted { signal: true }
            }
        );
        if cursor.is_some() {
            assert_eq!(
                playback.decode_evidence.reorder_discarded_slots, 0,
                "source {source} discarded accepted originals"
            );
            assert_eq!(playback.next, cursor);
            assert_eq!(playback.deadline, deadline);
        }
        poll(&mut playback, at);
    }
    for _ in 0..100 {
        if playback.blocks.is_empty() {
            break;
        }
        let at = playback.next_wake().unwrap();
        poll(&mut playback, at);
    }
    assert!(playback.blocks.is_empty());
    assert_eq!(emitted, expected.len());
    // Finish the finite sound with ordinary callbacks and no extra decoder writes.
    render_through(start + Duration::from_millis(500));
    assert_eq!((queue.len(), reference_queue.len()), (0, 0));
    assert_eq!(
        queue.read_cursor(),
        lead.len() + expected.len() * FRAME_SAMPLES
    );
    assert!(furnished > 0);
    assert!(
        short_callbacks.is_empty(),
        "short playback callbacks before the final source {short_callbacks:?}"
    );
    eprintln!("first furnished callback {first_furnished:?}");
    #[cfg(feature = "audio-latency")]
    {
        assert!(
            rendered_center.iter().all(Option::is_some),
            "unmapped source centers: {rendered_center:?}"
        );
        eprintln!(
            "source centers first {:?}, last {:?}",
            rendered_center[0], rendered_center[last]
        );
    }
    let evidence = playback.take_decode_evidence();
    let repeat_frames = u64::from(repeat.is_some()) * (FRAME_SAMPLES / CHANNELS) as u64;
    assert_eq!(
        (evidence.fec_frames, evidence.repeat_frames),
        (repeat_frames, repeat_frames)
    );
    assert_eq!(
        evidence.original_frames,
        (order.len() * FRAME_SAMPLES / CHANNELS) as u64 - repeat_frames
    );
    assert_eq!(
        evidence.plc_frames,
        ((last + 1 - order.len()) * FRAME_SAMPLES / CHANNELS) as u64
    );
    assert_eq!(evidence.reorder_discarded_slots, 0);
}

#[test]
fn startup_reorder_preserves_accepted_lc3_pcm_and_deadline() {
    check_startup_reorder(&[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 12, 11], 12, None, 0);
}

#[test]
fn two_startup_holes_can_fill_before_their_source_deadlines() {
    check_startup_reorder(&[0, 1, 2, 3, 4, 5, 7, 8, 9, 11, 12, 13, 10, 6], 13, None, 0);
}

#[test]
fn unfilled_startup_holes_conceal_only_the_missing_sources() {
    check_startup_reorder(&[0, 1, 2, 3, 4, 5, 7, 8, 9, 11, 12, 13], 13, None, 0);
}

#[test]
fn temporarily_full_pcm_preserves_sparse_sources_and_their_deadlines() {
    check_startup_reorder(
        &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 13, 12, 11],
        13,
        None,
        OUTPUT_CEILING,
    );
}

#[test]
fn sparse_repeat_preserves_original_prefix_and_repeat_provenance() {
    check_startup_reorder(&[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 12, 11], 12, Some(12), 0);
}

#[test]
fn sparse_admission_respects_capacity_expiry_and_whole_aggregates() {
    let start = Instant::now();
    let (format, bytes) = fixed_lc3_source();
    let plan = PrimaryEncoding::new(MIN_RATE, 2);
    let mut encoder = PrimaryEncoder::new().unwrap();
    let mut aggregate = [0; MAX_PACKET];
    let count = encoder
        .encode(&stereo_input(0, 2), plan, &mut aggregate)
        .unwrap();
    let room = OutputCapacity {
        staging_advance: 0,
        writable_frames: 4096,
        route_frames: 0,
        playing_route: None,
        callback_frames: 0,
        stable_callback: None,
    };
    let narrow = OutputCapacity {
        writable_frames: FRAME_SAMPLES / CHANNELS - 1,
        ..room
    };
    let full = OutputCapacity {
        route_frames: OUTPUT_CEILING,
        ..room
    };
    let base = SEQUENCE_MODULUS - 4;
    for (offset, announced, at, capacity, kept) in [
        (12, 1, start, Some(room), true),
        (13, 1, start, Some(room), false),
        (12, 2, start, Some(room), false),
        (12, 1, start, Some(narrow), true),
        (12, 1, start, Some(full), true),
        (
            12,
            1,
            start,
            Some(OutputCapacity {
                route_frames: OUTPUT_CEILING + 1,
                ..room
            }),
            false,
        ),
        (12, 1, start, None, false),
        (12, 1, start + Duration::from_secs(1), Some(room), false),
    ] {
        let mut playback = Playback::new(PrimaryDecoder::new().unwrap(), start);
        for i in 0..=10 {
            let next_width = if i == 10 { announced } else { 1 };
            let header = typed_header(base + i, true, next_width, format, false);
            let body = [header.as_slice(), &bytes].concat();
            playback.ingest_record(&body, start, None, false, Some(room));
        }
        let expiries: Vec<_> = playback.blocks.iter().map(|b| b.expires).collect();
        let header = typed_header(base + offset, true, 1, plan.format, false);
        let body = [header.as_slice(), &aggregate[..count]].concat();
        assert_eq!(
            playback.ingest_record(&body, at, None, false, capacity),
            Arrival::Accepted { signal: true }
        );
        if kept {
            assert_eq!(playback.next, Some(base));
            assert_eq!(playback.deadline, Some(start + JITTER_HOLD));
            assert!(playback
                .blocks
                .iter()
                .take(11)
                .map(|b| b.expires)
                .eq(expiries));
            assert_eq!(playback.blocks.len(), 12);
        } else {
            assert_eq!(playback.next, Some(base + offset));
            assert_eq!(playback.blocks.len(), 1);
        }
    }
}
