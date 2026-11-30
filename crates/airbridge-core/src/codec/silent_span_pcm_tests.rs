use super::{
    canonical_unit, typed_header, write_plain, Arrival, Playback, PrimaryDecoder, PrimaryEncoder,
    PrimaryEncoding, FRAME_SAMPLES, FRAME_TIME, JITTER_HOLD, MAX_PACKET,
};
use crate::silence_run::{Sender, Transmission};
use crate::{CHANNELS, SAMPLE_RATE};
use std::time::Instant;

fn program(sequence: u32) -> [i16; FRAME_SAMPLES] {
    let mut input = [0; FRAME_SAMPLES];
    for (start, end) in [(0, 9), (11, 15), (22, 26), (82, 88), (182, 188)] {
        if (start..end).contains(&sequence) {
            for (frame, stereo) in input.chunks_exact_mut(CHANNELS).enumerate() {
                let time = (sequence as usize * (FRAME_SAMPLES / CHANNELS) + frame) as f64
                    / f64::from(SAMPLE_RATE);
                for (lane, sample) in stereo.iter_mut().enumerate() {
                    let frequency = f64::from([473, 1607][lane] + start);
                    let amplitude = if start == 82 { 12.0 } else { 12_000.0 };
                    *sample = ((std::f64::consts::TAU * frequency * time).sin() * amplitude) as i16;
                }
            }
        }
        if sequence == end - 1 {
            input[FRAME_SAMPLES - CHANNELS] = 32_000;
            input[FRAME_SAMPLES - 1] = -31_000;
        }
    }
    if sequence == 69 {
        input[1] = -1;
    }
    if sequence == 159 {
        input[FRAME_SAMPLES - CHANNELS] = 1;
    }
    input
}

#[test]
fn certified_silence_preserves_every_decoded_sample_in_capture_tails_and_resumption() {
    for (bitrate, quiet_bitrate) in [(24_000, 24_000), (64_000, 64_000), (64_000, 24_000)] {
        for drop_standalone_notices in [false, true] {
            let start = Instant::now();
            let mut encoder = PrimaryEncoder::new().unwrap();
            let mut continuous = Playback::new(PrimaryDecoder::new().unwrap(), start);
            let mut sparse = Playback::new(PrimaryDecoder::new().unwrap(), start);
            let mut sender = Sender::default();
            let mut expected = Vec::new();
            let mut output = Vec::new();
            let mut withheld = 0;
            for sequence in 0..224 {
                let rate = if matches!(sequence, 35..=56 | 100..=120) {
                    quiet_bitrate
                } else {
                    bitrate
                };
                let plan = PrimaryEncoding::new(rate, 1);
                let capture = program(sequence);
                let signal = capture.iter().any(|&v| v != 0);
                let at = start + FRAME_TIME * sequence;
                let mut encoded = [0; MAX_PACKET];
                let n = encoder.encode(&capture, plan, &mut encoded).unwrap();
                let original = &encoded[..n];
                let profile = canonical_unit(plan.format, original)
                    .filter(|_| !signal)
                    .map(|unit| (plan.format, unit));
                let header = typed_header(u64::from(sequence), signal, 1, plan.format, false);
                let mut compact = [0; MAX_PACKET];
                let n = write_plain(plan.format, signal, original, &mut compact);
                let original = [&header[..], original].concat();
                let compact = [&header[..], &compact[..n]].concat();
                assert_eq!(
                    continuous.ingest(&original, at),
                    Arrival::Accepted { signal }
                );
                match sender.plan(u64::from(sequence), 1, profile, sequence % 21 == 17) {
                    Transmission::Primary(span) => {
                        if let Some(span) = span {
                            sparse.note_silence(span, at);
                        }
                        assert_eq!(
                            sparse.ingest(&compact, at),
                            Arrival::Accepted { signal },
                            "sequence {sequence}, dropped notices={drop_standalone_notices}"
                        );
                        sender.submitted(u64::from(sequence), profile, false);
                    }
                    Transmission::Silent(notice) => {
                        assert!(!signal);
                        withheld += 1;
                        if !drop_standalone_notices {
                            if let Some(notice) = notice {
                                if let Some(earlier) = notice.preceding {
                                    sparse.note_silence(earlier, at);
                                }
                                sparse.note_silence(notice.current, at);
                            }
                        }
                    }
                }
                if sequence % 35 == 34 {
                    if let Some(span) = sender.take_checkpoint() {
                        if !drop_standalone_notices {
                            sparse.note_silence(span, at);
                        }
                    }
                }
                // A parked device can omit completely silent output blocks. Every
                // sample of an audible block must survive, including zero crossings,
                // channel alignment, and a single +/-1 in the tail.
                for (playback, heard) in
                    [(&mut continuous, &mut expected), (&mut sparse, &mut output)]
                {
                    playback.drain(at + JITTER_HOLD, |pcm, _| {
                        if pcm.iter().any(|&sample| sample != 0) {
                            heard.extend_from_slice(pcm);
                        }
                    });
                }
            }
            assert!(withheld > 100);
            let different = expected.iter().zip(&output).position(|(a, b)| a != b);
            assert!(different.is_none() && expected.len() == output.len(), "{bitrate}/{quiet_bitrate} bits/s, lost standalones={drop_standalone_notices}, first differing sample in audible PCM={different:?}, continuous={}, sparse={}", expected.len(), output.len());
        }
    }
}
