use super::{
    typed_header, write_plain, Arrival, AudioTag, Playback, PrimaryDecoder, PrimaryEncoder,
    PrimaryEncoding, FRAME_SAMPLES, FRAME_TIME, JITTER_HOLD, MAX_PACKET, MIN_LC3_UNIT_BYTES,
};
use crate::{CHANNELS, SAMPLE_RATE};
use std::time::Instant;

fn render(playback: &mut Playback, deadline: Instant) -> (Vec<i16>, Vec<Option<AudioTag>>) {
    let mut rendered = Vec::new();
    let mut markers = Vec::new();
    playback.drain_tagged(
        deadline,
        || (),
        |(), pcm, concealed, _, marker| {
            assert!(!concealed);
            markers.push(marker);
            rendered.extend_from_slice(pcm);
        },
    );
    (rendered, markers)
}

#[test]
fn compact_lc3_silence_preserves_tails_resumption_channels_and_timestamps() {
    for (bitrate, slots) in [(24_000, 1u8), (24_000, 2), (64_000, 1), (64_000, 2)] {
        let start = Instant::now();
        let mut reference = Playback::new(PrimaryDecoder::new().unwrap(), start);
        let mut actual = Playback::new(PrimaryDecoder::new().unwrap(), start);
        let mut encoder = PrimaryEncoder::new().unwrap();
        let plan = PrimaryEncoding::new(bitrate, slots);
        let channels = plan.format.channels().unwrap();
        let raw_minimum = channels * usize::from(slots) * MIN_LC3_UNIT_BYTES;
        let mut compact_packets = 0;
        let mut steady_compacted = false;

        for packet in 0..25 {
            // Start in silence, sustain a stereo tone, go quiet, then resume.
            let signal = matches!(packet, 2..=4 | 23..=24);
            let sequence = packet * u64::from(slots);
            let mut input = vec![0; FRAME_SAMPLES * usize::from(slots)];
            if signal {
                for (i, sample) in input.iter_mut().enumerate() {
                    let frame = sequence as usize * (FRAME_SAMPLES / CHANNELS) + i / CHANNELS;
                    let hz = [515.0, 1217.0][i % CHANNELS];
                    let phase = std::f64::consts::TAU * hz * frame as f64 / f64::from(SAMPLE_RATE);
                    *sample = (10_000.0 * phase.sin()) as i16;
                }
            }
            let mut native = [0; MAX_PACKET];
            let size = encoder.encode(&input, plan, &mut native).unwrap();
            let original = &native[..size];
            let mut payload = [0; MAX_PACKET];
            let length = write_plain(plan.format, signal, original, &mut payload);
            let payload = &payload[..length];
            let at = start + FRAME_TIME * (sequence as u32);
            if length < size {
                assert!(!signal && length < raw_minimum);
                if compact_packets == 0 {
                    for (has_signal, has_repair) in [(true, false), (false, true)] {
                        let header =
                            typed_header(sequence, has_signal, slots, plan.format, has_repair);
                        let invalid = [&header[..], payload].concat();
                        assert_eq!(actual.ingest(&invalid, at), Arrival::Ignored);
                    }
                }
                compact_packets += 1;
                steady_compacted |= (12..=22).contains(&packet);
            } else {
                assert_eq!(payload, original);
            }

            let header = typed_header(sequence, signal, slots, plan.format, false);
            #[cfg(feature = "audio-latency")]
            let tag = Some(AudioTag {
                commitment: Some(crate::latency::PresentationCommitment::for_test()),
                frame: 28,
                timing: crate::latency::CaptureTiming {
                    time_ns: 10_000_000 * (sequence + 1),
                    uncertainty_ns: 20_000,
                },
            });
            #[cfg(not(feature = "audio-latency"))]
            let tag = None;
            for (playback, bytes) in [(&mut reference, original), (&mut actual, payload)] {
                let body = [&header[..], bytes].concat();
                assert_eq!(
                    playback.ingest_tagged(&body, at, tag),
                    Arrival::Accepted { signal }
                );
            }
            let (expected, reference_markers) = render(&mut reference, at + JITTER_HOLD);
            let (pcm, markers) = render(&mut actual, at + JITTER_HOLD);
            assert_eq!(markers, reference_markers);
            // The first block is faded in. Its timing witness is intentionally suppressed.
            assert_eq!(markers.as_slice(), &[if packet == 0 { None } else { tag }]);
            assert_eq!(pcm.len(), input.len());
            assert!(
                pcm == expected,
                "PCM differs at {bitrate} bit/s, {slots} slots, packet {packet}"
            );
            if packet == 5 || packet == 23 {
                assert!(pcm.iter().any(|&sample| sample.unsigned_abs() > 64));
            }
            if packet == 23 && channels == 2 {
                assert!(pcm.chunks_exact(2).any(|p| p[0] != p[1]));
            }
        }
        assert!(
            steady_compacted,
            "steady silence did not compact at {bitrate} bit/s, {slots} slots"
        );
        let evidence = actual.take_decode_evidence();
        assert_eq!(
            evidence.original_frames,
            25 * u64::from(slots) * (FRAME_SAMPLES / CHANNELS) as u64
        );
        assert_eq!((evidence.plc_frames, evidence.fec_frames), (0, 0));
    }
}
