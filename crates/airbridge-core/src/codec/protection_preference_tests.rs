use super::*;

fn source(sequence: u64) -> [i16; FRAME_SAMPLES] {
    std::array::from_fn(|sample| {
        let frame = sequence as f64 * 480.0 + (sample / CHANNELS) as f64;
        let phase = frame * if sample % CHANNELS == 0 { 0.033 } else { 0.051 };
        (phase.sin() * 6_000.0) as i16
    })
}

fn plan(target: i32, strength: u8) -> PrimaryEncoding {
    PrimaryEncoding::with_budget(target, repair::primary_bitrate(target, strength), 1)
}

fn packet(encoder: &mut PrimaryEncoder, sequence: u64) -> Vec<u8> {
    let encoding = plan(START_RATE, 0);
    let mut encoded = [0; MAX_PACKET];
    let len = encoder
        .encode(&source(sequence), encoding, &mut encoded)
        .unwrap();
    let mut body = typed_header(sequence, true, 1, encoding.format, false).to_vec();
    body.extend_from_slice(&encoded[..len]);
    body
}

#[test]
fn sender_reserve_preserves_default_and_is_monotone_at_every_strength() {
    for target in [24_000, 25_600, 46_400, 48_000, 64_000, 184_000] {
        assert_eq!(repair::primary_bitrate(target, 100), target - target / 8);
        let mut previous = target;
        for strength in 0..=100 {
            let allocation = repair::primary_bitrate(target, strength);
            assert!(allocation <= previous && allocation >= target - target / 8);
            assert!(plan(target, strength).bitrate() <= target as usize);
            previous = allocation;
        }
        assert!(repair::primary_bitrate(target, 0) > repair::primary_bitrate(target, 50));
        assert!(repair::primary_bitrate(target, 50) > repair::primary_bitrate(target, 100));
    }
}

#[test]
fn earned_reserve_is_monotone_and_clean_floor_is_unchanged() {
    let now = Instant::now();
    let mut playback = Playback::new(PrimaryDecoder::new().unwrap(), now);
    for strength in 0..=100 {
        playback.set_protection_preference(strength);
        assert_eq!(playback.effective_target_extra(), 0);
    }
    for milliseconds in [2, 6, 16, 40] {
        playback.target_extra = milliseconds * FRAMES_PER_MS;
        for strength in 0..=100 {
            playback.set_protection_preference(strength);
            let expected = (playback.target_extra * (100 + strength as usize))
                .div_ceil(200)
                .max(playback.target_extra.min(LATE_HOLD_STEP));
            assert_eq!(playback.effective_target_extra(), expected);
        }
        playback.set_protection_preference(100);
        assert_eq!(playback.effective_target_extra(), playback.target_extra);
    }
    playback.target_extra = 16 * FRAMES_PER_MS;
    for (strength, milliseconds) in [(0, 8), (50, 12), (100, 16)] {
        playback.set_protection_preference(strength);
        assert_eq!(
            playback.effective_target_extra(),
            milliseconds * FRAMES_PER_MS
        );
    }
}

#[test]
fn live_changes_preserve_owned_source_deadlines_and_earned_evidence() {
    let now = Instant::now();
    let mut playback = Playback::new(PrimaryDecoder::new().unwrap(), now);
    let mut encoder = PrimaryEncoder::new().unwrap();
    playback.ingest(&packet(&mut encoder, 0), now);
    playback.target_extra = 8 * FRAMES_PER_MS;
    let deadline = playback.deadline;
    let expiry = playback.blocks[0].expires;
    let bytes = playback.blocks[0].data;
    let decay = playback.decay_at;
    for strength in [0, 50, 100, 25, 75, 0] {
        playback.set_protection_preference(strength);
        assert_eq!(playback.deadline, deadline);
        assert_eq!(playback.blocks[0].expires, expiry);
        assert_eq!(playback.blocks[0].data, bytes);
        assert_eq!(playback.decay_at, decay);
        assert_eq!(playback.target_extra, 384);
        assert_eq!(playback.applied_extra, 0);
    }
}

#[test]
fn live_changes_slew_real_pcm_and_clean_evidence_releases_all_reserve() {
    let start = Instant::now();
    let mut playback = Playback::new(PrimaryDecoder::new().unwrap(), start);
    let mut encoder = PrimaryEncoder::new().unwrap();
    let mut supplied = 0;
    for ms in 0..6_000 {
        let now = start + Duration::from_millis(ms);
        if ms == 100 {
            playback.target_extra = 8 * FRAMES_PER_MS;
        }
        match ms {
            100 | 1_500 => playback.set_protection_preference(100),
            800 => playback.set_protection_preference(50),
            1_200 => playback.set_protection_preference(0),
            _ => {}
        }
        if ms % 10 == 0 {
            playback.ingest(&packet(&mut encoder, ms / 10), now);
        }
        let before = playback.applied_extra;
        playback.drain_with_recovery(now, |pcm, concealed, recovery| {
            assert!(!concealed);
            supplied += pcm.len() / CHANNELS - recovery;
        });
        assert!(before.abs_diff(playback.applied_extra) <= SLEW_FRAMES);
        assert_eq!(
            supplied,
            playback.next.unwrap() as usize * 480 + playback.applied_extra
        );
        if ms == 750 {
            assert_eq!(playback.applied_extra, 384);
        }
        if ms == 1_150 {
            assert_eq!(playback.applied_extra, 288);
        }
        if ms == 1_450 {
            assert_eq!(playback.applied_extra, 192);
        }
        playback.feedback(now);
    }
    assert_eq!((playback.target_extra, playback.applied_extra), (0, 0));
    assert_eq!(playback.take_decode_evidence().plc_frames, 0);
}

#[test]
fn peers_keep_independent_risk_and_reset_discards_only_earned_reserve() {
    let now = Instant::now();
    let mut a = Playback::new(PrimaryDecoder::new().unwrap(), now);
    let mut b = Playback::new(PrimaryDecoder::new().unwrap(), now);
    a.target_extra = 384;
    b.target_extra = 384;
    a.set_protection_preference(0);
    assert_eq!(a.effective_target_extra(), 192);
    assert_eq!(b.effective_target_extra(), 384);
    a.reset(now);
    assert_eq!(a.protection_preference, 0);
    assert_eq!(a.effective_target_extra(), 0);
    assert_eq!(b.effective_target_extra(), 384);
}

#[test]
fn real_late_originals_earn_distinct_reserves_then_all_preferences_decay_clean() {
    let start = Instant::now();
    let mut encoder = PrimaryEncoder::new().unwrap();
    let packets: Vec<_> = (0..1_200).map(|seq| packet(&mut encoder, seq)).collect();
    let mut peaks = Vec::new();
    for strength in [0, 50, 100] {
        let mut playback = Playback::new(PrimaryDecoder::new().unwrap(), start);
        playback.set_protection_preference(strength);
        let mut arrivals: Vec<_> = packets
            .iter()
            .enumerate()
            .map(|(seq, bytes)| {
                let delay = if [20, 50, 80, 110, 140, 170].contains(&seq) {
                    17
                } else {
                    0
                };
                (seq as u64 * 10 + delay, bytes)
            })
            .collect();
        arrivals.sort_by_key(|entry| entry.0);
        let mut cursor = 0;
        let mut published = 0;
        let mut peak = 0;
        for ms in 0..12_000 {
            let now = start + Duration::from_millis(ms);
            while cursor < arrivals.len() && arrivals[cursor].0 <= ms {
                playback.ingest(arrivals[cursor].1, now);
                cursor += 1;
            }
            playback.drain(now, |_, _| published += 1);
            playback.feedback(now);
            peak = peak.max(playback.applied_extra);
        }
        assert_eq!(published, packets.len());
        assert_eq!((playback.target_extra, playback.applied_extra), (0, 0));
        let evidence = playback.take_decode_evidence();
        eprintln!(
            "strength={strength} peak_extra_frames={peak} plc_frames={}",
            evidence.plc_frames
        );
        peaks.push(peak);
    }
    assert!(
        peaks[0] > 0 && peaks[0] < peaks[1] && peaks[1] < peaks[2],
        "{peaks:?}"
    );
}
