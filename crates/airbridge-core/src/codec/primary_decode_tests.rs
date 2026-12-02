use crate::codec::{PrimaryDecoder, PrimaryFormat, FRAME_SAMPLES};
use crate::lc3::{DecodeResult, Decoder, Encoder};

#[test]
fn opus_state_exists_only_for_an_active_or_copied_opus_timeline() {
    use crate::codec::{PrimaryEncoder, PrimaryEncoding, Rate, MAX_PACKET};
    use crate::{OpusSignal, SendChannels, SendCodec};

    let mut decoder = PrimaryDecoder::new().unwrap();
    let mut shadow = PrimaryDecoder::new().unwrap();
    let mut encoder = PrimaryEncoder::new().unwrap();
    let mut pcm = [0; FRAME_SAMPLES];
    let mut bytes = [0; MAX_PACKET];
    let source = [240; FRAME_SAMPLES];
    let lc3 = PrimaryEncoding::new(64_000, 1);
    let opus = PrimaryEncoding::selected(
        Rate::default(),
        0,
        SendCodec::Opus,
        0,
        SendChannels::Stereo,
        OpusSignal::Music,
    );

    assert!(decoder.opus.is_none());
    let len = encoder.encode(&source, lc3, &mut bytes).unwrap();
    assert_eq!(decoder.decode_original(lc3.format, &bytes[..len], &mut pcm), 1);
    assert!(decoder.copy_quiet_state_to(&mut shadow));
    assert!(decoder.opus.is_none());
    assert!(shadow.opus.is_none());

    let len = encoder.encode(&source, opus, &mut bytes).unwrap();
    assert_eq!(decoder.decode_original(opus.format, &bytes[..len], &mut pcm), 1);
    assert!(shadow.opus.is_none());
    assert!(decoder.copy_quiet_state_to(&mut shadow));
    assert!(shadow.opus.is_some());
    let len = encoder.encode(&source, opus, &mut bytes).unwrap();
    let mut shadow_pcm = [0; FRAME_SAMPLES];
    assert_eq!(decoder.decode_original(opus.format, &bytes[..len], &mut pcm), 1);
    assert_eq!(shadow.decode_original(opus.format, &bytes[..len], &mut shadow_pcm), 1);
    assert_eq!(pcm, shadow_pcm);

    let len = encoder.encode(&source, lc3, &mut bytes).unwrap();
    assert_eq!(decoder.decode_original(lc3.format, &bytes[..len], &mut pcm), 1);
    assert!(decoder.copy_quiet_state_to(&mut shadow));
    assert!(decoder.opus.is_none());
    assert!(shadow.opus.is_none());
}

fn stereo_packets() -> [[u8; 80]; 4] {
    let mut encoder = Encoder::new().unwrap();
    std::array::from_fn(|slot| {
        let stereo: [i16; FRAME_SAMPLES] = std::array::from_fn(|sample| {
            let frame = slot * (FRAME_SAMPLES / 2) + sample / 2;
            let hz = if sample % 2 == 0 { 437.0 } else { 997.0 };
            let phase = std::f64::consts::TAU * hz * frame as f64 / 48_000.0;
            (phase.sin() * 8_000.0) as i16
        });
        let mut encoded = [0; 80];
        assert!(encoder.encode(2, &stereo, &mut encoded));
        encoded
    })
}

#[test]
fn uninitialized_and_opus_decoders_cannot_supply_a_native_checkpoint() {
    let mut source = PrimaryDecoder::new().unwrap();
    let mut target = PrimaryDecoder::new().unwrap();
    assert!(!source.copy_lc3_state_to(&mut target));
    assert!(source.select_opus().is_some());
    assert!(!source.copy_lc3_state_to(&mut target));
}

#[test]
fn native_checkpoint_keeps_both_choices_and_the_next_good_source_bit_exact() {
    let packets = stereo_packets();
    let mut mono_encoder = Encoder::new().unwrap();
    let mut mono = [0; 26];
    let signal: [i16; FRAME_SAMPLES] =
        std::array::from_fn(|i| if i / 2 % 11 < 5 { 6_000 } else { -3_000 });
    assert!(mono_encoder.encode(1, &signal, &mut mono));
    let stereo_format = PrimaryFormat::Lc3Stereo10;
    let mono_format = PrimaryFormat::Lc3Mono10;

    for (old_format, primer, next_format, original) in [
        (stereo_format, &packets[0][..], mono_format, &mono[..]),
        (mono_format, &mono[..], stereo_format, &packets[1][..]),
    ] {
        for choose_original in [false, true] {
            let mut live = PrimaryDecoder::new().unwrap();
            let mut shadow = PrimaryDecoder::new().unwrap();
            let mut reference = PrimaryDecoder::new().unwrap();
            let mut fallback = [0; FRAME_SAMPLES];
            let mut real = [0; FRAME_SAMPLES];
            let mut expected = [0; FRAME_SAMPLES];
            assert_eq!(live.decode_original(old_format, primer, &mut real), 1);
            assert_eq!(
                reference.decode_original(old_format, primer, &mut expected),
                1
            );

            assert!(live.copy_lc3_state_to(&mut shadow));
            shadow.decode_plc(&mut fallback);
            assert_eq!(live.decode_original(next_format, original, &mut real), 1);
            if choose_original {
                assert_eq!(
                    reference.decode_original(next_format, original, &mut expected),
                    1
                );
                assert_eq!(real, expected);
            } else {
                reference.decode_plc(&mut expected);
                assert_eq!(fallback, expected);
                assert!(shadow.copy_lc3_state_to(&mut live));
            }
            assert_eq!(
                live.decode_original(stereo_format, &packets[2], &mut real),
                1
            );
            assert_eq!(
                reference.decode_original(stereo_format, &packets[2], &mut expected),
                1
            );
            assert_eq!(real, expected);
        }
    }
}

#[test]
fn rejecting_a_partial_stereo_candidate_preserves_the_standalone_plc_history() {
    let packets = stereo_packets();
    let format = PrimaryFormat::Lc3Stereo10;
    let mut live = PrimaryDecoder::new().unwrap();
    let mut fallback = PrimaryDecoder::new().unwrap();
    let mut reference = PrimaryDecoder::new().unwrap();
    let mut partial = packets[1];
    partial[40..].fill(0xff);
    let mut actual = [0; FRAME_SAMPLES];
    let mut expected = [0; FRAME_SAMPLES];
    assert_eq!(live.decode_original(format, &packets[0], &mut actual), 1);
    assert_eq!(
        reference.decode_original(format, &packets[0], &mut expected),
        1
    );
    assert!(live.copy_lc3_state_to(&mut fallback));
    fallback.decode_plc(&mut actual);
    reference.decode_plc(&mut expected);
    assert_eq!(actual, expected);
    assert_eq!(live.decode_source(format, &partial, &mut actual), (0, true));
    assert!(fallback.copy_lc3_state_to(&mut live));
    assert_eq!(live.decode_original(format, &packets[2], &mut actual), 1);
    assert_eq!(
        reference.decode_original(format, &packets[2], &mut expected),
        1
    );
    assert_eq!(actual, expected);
}

#[test]
fn a_damaged_lc3_half_counts_only_its_good_sibling_and_advances_once() {
    let packets = stereo_packets();
    for damaged in [0, 1] {
        let mut primary = PrimaryDecoder::new().unwrap();
        let mut reference = Decoder::new().unwrap();
        let mut actual = [0; FRAME_SAMPLES];
        let mut expected = [0; FRAME_SAMPLES];
        assert_eq!(
            primary.decode_original(PrimaryFormat::Lc3Stereo10, &packets[0], &mut actual),
            1
        );
        assert_eq!(
            reference.decode(2, Some(&packets[0]), &mut expected),
            DecodeResult::Original
        );
        assert_eq!(actual, expected);

        let mut aggregate = [0; 160];
        let mut expected_aggregate = [0; 2 * FRAME_SAMPLES];
        for slot in 0..2 {
            let bytes = &mut aggregate[slot * 80..(slot + 1) * 80];
            let output = &mut expected_aggregate[slot * FRAME_SAMPLES..(slot + 1) * FRAME_SAMPLES];
            let disposition = if slot == damaged {
                // Valid frame lengths for both channels, with invalid LC3 side information.
                bytes.fill(0xff);
                DecodeResult::Concealed
            } else {
                bytes.copy_from_slice(&packets[slot + 1]);
                DecodeResult::Original
            };
            assert_eq!(reference.decode(2, Some(bytes), output), disposition);
        }
        let mut actual_aggregate = [0; 2 * FRAME_SAMPLES];
        let mask = primary.decode_original(
            PrimaryFormat::Lc3Stereo20,
            &aggregate,
            &mut actual_aggregate,
        );
        assert_eq!(mask, if damaged == 0 { 0b10 } else { 0b01 });
        assert_eq!(actual_aggregate, expected_aggregate);
        let good = 1 - damaged;
        let good_pcm = &actual_aggregate[good * FRAME_SAMPLES..(good + 1) * FRAME_SAMPLES];
        assert!(good_pcm
            .chunks_exact(2)
            .any(|lr| lr[0] != 0 && lr[1] != 0 && lr[0] != lr[1]));

        // A second PLC advance on the damaged slot changes the next synthesis overlap.
        assert_eq!(
            primary.decode_original(PrimaryFormat::Lc3Stereo10, &packets[3], &mut actual),
            1
        );
        assert_eq!(
            reference.decode(2, Some(&packets[3]), &mut expected),
            DecodeResult::Original
        );
        assert_eq!(actual, expected);
    }
}

#[cfg(feature = "audio-latency")]
#[test]
fn partial_lc3_packet_keeps_only_the_timestamp_of_a_decoded_slot() {
    use crate::codec::{typed_header, Arrival, Playback, FRAME_TIME, JITTER_HOLD};
    use crate::codec::AudioTag;
    use crate::latency::CaptureTiming;
    use std::time::Instant;

    let packets = stereo_packets();
    let start = Instant::now();
    let primer = [
        typed_header(0, true, 2, PrimaryFormat::Lc3Stereo10, false).as_slice(),
        &packets[0],
    ]
    .concat();
    let advance = FRAME_SAMPLES / crate::CHANNELS;

    for damaged in [0, 1] {
        let mut aggregate = [packets[1], packets[2]];
        aggregate[damaged].fill(0xff);
        let body = [
            typed_header(1, true, 2, PrimaryFormat::Lc3Stereo20, false).as_slice(),
            &aggregate[0],
            &aggregate[1],
        ]
        .concat();
        for marked in [0, 1] {
            let mut playback = Playback::new(PrimaryDecoder::new().unwrap(), start);
            assert_eq!(
                playback.ingest(&primer, start),
                Arrival::Accepted { signal: true }
            );
            playback.drain(start + JITTER_HOLD, |_, concealed| assert!(!concealed));
            assert_eq!(
                playback.take_decode_evidence().original_frames,
                advance as u64
            );

            let tag = AudioTag {
                commitment: Some(crate::latency::PresentationCommitment::for_test()),
                frame: marked * advance + 17,
                timing: CaptureTiming {
                    time_ns: 99_000_000,
                    uncertainty_ns: 100_000,
                },
            };
            assert_eq!(
                playback.ingest_tagged(&body, start + FRAME_TIME, Some(tag)),
                Arrival::Accepted { signal: true }
            );
            let mut delivered = Vec::new();
            playback.drain_tagged(
                playback.deadline.unwrap(),
                || (),
                |(), pcm, concealed, _, marker| {
                    assert!(concealed);
                    assert_eq!(pcm.len(), 2 * FRAME_SAMPLES);
                    delivered.push(marker);
                },
            );
            assert_eq!(delivered, [(marked != damaged).then_some(tag)]);
            let evidence = playback.take_decode_evidence();
            assert_eq!(evidence.original_frames, advance as u64);
            assert_eq!(evidence.plc_frames, advance as u64);
            assert_eq!(evidence.fec_frames, 0);
        }
    }
}

#[cfg(feature = "audio-latency")]
#[test]
fn restarted_lc3_keeps_tags_on_unchanged_original_frames_from_this_timeline() {
    let encoded = stereo_packets();
    let format = PrimaryFormat::Lc3Stereo20;
    for (damaged, expected_mask) in [(None, 3), (Some(0), 2), (Some(1), 1)] {
        let mut aggregate = [encoded[0], encoded[1]];
        if let Some(slot) = damaged {
            aggregate[slot].fill(0xff);
        }
        let mut decoded = [0; 2 * FRAME_SAMPLES];
        let originals = PrimaryDecoder::new().unwrap().decode_original(
            format,
            &aggregate.concat(),
            &mut decoded,
        );
        assert_eq!(originals, expected_mask);
        let unmodified = decoded;
        crate::codec::ramp(&mut decoded, true);
        for frame in [0, 95, 96, 119, 120, 240, 479, 480, 599, 600, 959] {
            let eligible = frame >= 120
                && match damaged {
                    None => true,
                    Some(0) => frame >= 600,
                    Some(1) => frame < 480,
                    _ => unreachable!(),
                };
            assert_eq!(
                crate::codec::identifiable_decoded_frame(frame, originals, format, true),
                eligible
            );
            if eligible {
                assert_eq!(
                    decoded[frame * 2..frame * 2 + 2],
                    unmodified[frame * 2..frame * 2 + 2]
                );
            }
        }
    }
}

#[test]
fn codec_changes_decode_the_first_packet_with_fresh_history() {
    use crate::codec::{write_plain, Encoder as OpusEncoder, Rate, MAX_PACKET};

    let mut opus = OpusEncoder::new().unwrap();
    let signal = std::array::from_fn::<_, FRAME_SAMPLES, _>(|i| (i as i16 % 61 - 30) * 200);
    let mut packet = [0; MAX_PACKET];
    let size = opus.encode(&signal, Rate::default(), &mut packet).unwrap();
    let mut plain = [0; MAX_PACKET];
    assert_eq!(write_plain(PrimaryFormat::Opus, false, &packet[..size], &mut plain), size);
    assert_eq!(plain[..size], packet[..size]);
    let stereo = stereo_packets();
    let mut switched = PrimaryDecoder::new().unwrap();
    for (format, bytes) in [
        (PrimaryFormat::Lc3Stereo10, &stereo[0][..]),
        (PrimaryFormat::Opus, &plain[..size]),
        (PrimaryFormat::Lc3Stereo10, &stereo[1][..]),
        (PrimaryFormat::Opus, &plain[..size]),
    ] {
        let mut fresh = PrimaryDecoder::new().unwrap();
        let mut actual = [0; FRAME_SAMPLES];
        let mut expected = [0; FRAME_SAMPLES];
        assert_eq!(switched.decode_original(format, bytes, &mut actual), 1);
        assert_eq!(fresh.decode_original(format, bytes, &mut expected), 1);
        assert_eq!(actual, expected);
    }
}
