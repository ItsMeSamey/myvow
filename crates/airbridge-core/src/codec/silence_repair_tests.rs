use super::repair::{primary_bitrate, split, AudioRepair, Carrier, FrameIdentity};
use super::{typed_header, Arrival, Playback, PrimaryDecoder, PrimaryEncoder, PrimaryEncoding};
use super::{FRAME_SAMPLES, FRAME_TIME, HEADER, MAX_PACKET};
use crate::latency::{AudioTag, CaptureTiming, TAG_BYTES};
use crate::wire::{Kind, Wire, MAX_FRAME, OVERHEAD};
use crate::{PairingKey, CHANNELS};
use std::time::{Duration, Instant};

fn render(playback: &mut Playback) -> (Vec<i16>, bool, Option<AudioTag>) {
    let mut result = None;
    playback.drain_tagged(
        playback.deadline.unwrap(),
        || (),
        |(), pcm, missed, _, tag| {
            let tag = tag.map(|tag| AudioTag { frame: tag.frame, timing: tag.timing });
            assert!(result.replace((pcm.to_vec(), missed, tag)).is_none());
        },
    );
    result.unwrap()
}

fn received(tag: AudioTag) -> super::AudioTag {
    super::AudioTag::new(tag, Some(crate::latency::PresentationCommitment::for_test()))
}

fn capture_tag(sequence: u32) -> AudioTag {
    AudioTag {
        // The LC3 output at this frame corresponds to the first captured frame.
        frame: crate::lc3::DELAY_FRAMES,
        timing: CaptureTiming {
            time_ns: 10_000_000 * (u64::from(sequence) + 1),
            uncertainty_ns: 80_000,
        },
    }
}

#[test]
fn first_silent_carrier_preserves_the_last_note_and_steady_silence_pays_only_its_wire_size() {
    const LAST_NOTE: u32 = 12;
    const QUIET: u32 = LAST_NOTE + 1;
    const RESUME: u32 = QUIET + 8;
    for (terminal_rate, repair_last_note) in [(160_000, false), (96_000, true)] {
        let start = Instant::now();
        let mut encoder = PrimaryEncoder::new().unwrap();
        let mut tx = AudioRepair::default();
        let key = PairingKey([31; 32]);
        let tx_wire = Wire::new(&key, true).unwrap();
        let rx_wire = Wire::new(&key, false).unwrap();
        let mut direct = Playback::new(PrimaryDecoder::new().unwrap(), start);
        let mut observed = Playback::new(PrimaryDecoder::new().unwrap(), start);
        let mut last_note = Vec::new();
        for sequence in 0..=RESUME {
            let signal = sequence <= LAST_NOTE || sequence == RESUME;
            let rate = if sequence < LAST_NOTE {
                160_000
            } else {
                terminal_rate
            };
            let plan = PrimaryEncoding::with_budget(rate, primary_bitrate(rate, 100), 1);
            assert_eq!(plan.format.channels(), Some(2));
            let mut input = [0i16; FRAME_SAMPLES];
            if signal {
                for (i, sample) in input.iter_mut().enumerate() {
                    let n = sequence as usize * (FRAME_SAMPLES / CHANNELS) + i / CHANNELS;
                    *sample = ((n as f32 * [0.13, 0.23][i % CHANNELS]).sin() * 9_000.0) as i16;
                }
            }
            let mut native = [0; MAX_PACKET];
            let size = encoder.encode(&input, plan, &mut native).unwrap();
            let native = &native[..size];
            let id = FrameIdentity {
                sequence: u64::from(sequence),
                slots: 1,
                format: plan.format,
                source: 3,
            };
            let captured = capture_tag(sequence);
            let stamp = captured.encode().unwrap();
            let header = |protected| typed_header(id.sequence, signal, 1, id.format, protected);
            let at = start + FRAME_TIME * sequence;
            let ipv4_udp = 28;
            let overhead = ipv4_udp + OVERHEAD + HEADER + TAG_BYTES;
            let carrier = Carrier {
                id,
                now: at.into(),
                signal,
                current_source: true,
                overhead,
                nominal_codec_bytes: rate as usize / 800,
            };
            let mut opened = Vec::new();
            let mut wire_tag = None;
            assert!(tx.send(carrier, native, |protected, payload| {
                if sequence == QUIET {
                    assert_eq!(protected, repair_last_note);
                    if protected {
                        let units = split(payload, true).unwrap();
                        assert_eq!(units.primary(), native);
                        assert_eq!(units.repair(1), Some(last_note.as_slice()));
                        assert_eq!(units.repair(2), None);
                    }
                }
                if (QUIET + 4..RESUME).contains(&sequence) {
                    assert!(!protected);
                    assert!(
                        payload.len() < 40,
                        "steady LC3 silence at {terminal_rate} still used {} bytes",
                        payload.len()
                    );
                }
                if sequence == RESUME {
                    assert!(!protected, "silence must not fund a source-history burst");
                    assert_eq!(payload, native);
                }
                let body = [&stamp[..], &header(protected)[..], payload].concat();
                let mut datagram = [0; MAX_FRAME];
                let len = tx_wire
                    .seal(Kind::TaggedLc3, &body, &mut datagram)
                    .unwrap()
                    .len();
                assert_eq!(len + ipv4_udp, overhead + payload.len());
                let frame = rx_wire.open(&mut datagram[..len]).unwrap();
                assert_eq!(frame.kind, Kind::TaggedLc3);
                wire_tag = AudioTag::decode(&frame.payload[..TAG_BYTES]);
                opened.extend_from_slice(&frame.payload[TAG_BYTES..]);
                true
            }));
            assert_eq!(wire_tag, Some(captured));
            if sequence == LAST_NOTE {
                last_note = native.to_vec();
            }
            // The final note is lost on the 96 kb/s path. Deliver its successor
            // before the note's deadline to exercise real decode from the carrier.
            let arrival = if sequence == QUIET && repair_last_note {
                observed.deadline.unwrap() - Duration::from_millis(1)
            } else {
                at
            };
            let plain = [&header(false)[..], native].concat();
            assert_eq!(
                direct.ingest_tagged(&plain, arrival, Some(received(captured))),
                Arrival::Accepted { signal }
            );
            if sequence == LAST_NOTE && repair_last_note {
                continue;
            }
            assert_eq!(
                observed.ingest_tagged(&opened, arrival, wire_tag.map(received)),
                Arrival::Accepted { signal }
            );
            if sequence == QUIET && repair_last_note {
                let (expected, direct_missed, witness) = render(&mut direct);
                let (got, missed, repaired_witness) = render(&mut observed);
                assert_eq!(
                    (direct_missed, witness),
                    (false, Some(capture_tag(LAST_NOTE)))
                );
                assert_eq!((missed, repaired_witness), (true, None));
                assert!(got == expected);
                for channel in 0..CHANNELS {
                    assert!(got[channel..]
                        .iter()
                        .step_by(CHANNELS)
                        .any(|v| v.unsigned_abs() > 64));
                }
            }
            let expected = render(&mut direct);
            let actual = render(&mut observed);
            assert!(
                actual == expected,
                "playback differs at {terminal_rate} bit/s, slot {sequence}"
            );
            // The startup tag is beyond the gain ramp. The first quiet primary
            // has its own tag even when the same carrier also repaired the note.
            assert_eq!(actual.2, Some(captured));
            if sequence == QUIET || sequence == RESUME {
                assert!(actual.0.iter().any(|v| v.unsigned_abs() > 64));
            }
        }
        let evidence = observed.take_decode_evidence();
        let repaired_frames = if repair_last_note { 480 } else { 0 };
        assert_eq!(evidence.history_frames, repaired_frames);
        assert_eq!(evidence.fec_frames, repaired_frames);
        assert_eq!(evidence.plc_frames, 0);
    }
}
