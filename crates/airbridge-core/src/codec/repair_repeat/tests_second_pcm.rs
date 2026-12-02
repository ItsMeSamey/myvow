use super::Scope;
use crate::codec::{
    self, repair, Arrival, Playback, PrimaryDecoder, PrimaryEncoder, PrimaryEncoding,
};
use crate::{wire, Peer};
use std::time::{Duration, Instant};

#[test]
fn a_funded_third_carrier_restores_two_lost_copies_before_playout() {
    let start = Instant::now();
    let ms = Duration::from_millis;
    let link = Scope {
        peer: Peer {
            addr: "127.0.0.1:49760".parse().unwrap(),
            epoch: [1; 16],
        },
        source: 9,
        generation: 1,
    };
    let overhead = 28 + wire::OVERHEAD + codec::HEADER;
    let mut encoder = PrimaryEncoder::new().unwrap();
    let mut sender = repair::AudioRepair::default();
    let mut reference = Playback::new(PrimaryDecoder::new().unwrap(), start);
    let mut receiver = Playback::new(PrimaryDecoder::new().unwrap(), start);
    let mut sequence = 0;
    let mut healthy_windows = [0usize; 3];
    let mut low_wire = 0;
    let mut first_repeats = 0;
    let mut second_repeats = 0;
    let mut history_carriers = 0;
    let mut omitted = None;
    let mut history_bytes = 0;
    const HEALTHY: usize = 75;
    const LOW: usize = 50;
    for i in 0..HEALTHY + LOW {
        let healthy = i < HEALTHY;
        let slots: u8 = if healthy { 1 } else { 2 };
        let target = if healthy { 160_000 } else { 24_000 };
        let plan =
            PrimaryEncoding::with_budget(target, repair::primary_bitrate(target, 100), slots);
        let now = start + ms((sequence + u64::from(slots)) * 10);
        let pcm: Vec<i16> = (0..codec::FRAME_SAMPLES * usize::from(slots))
            .map(|j| {
                let t = (sequence * 480 + (j / 2) as u64) as f32;
                let frequency = if j % 2 == 0 { 0.033 } else { 0.051 };
                ((t * frequency).sin() * 6500.0) as i16
            })
            .collect();
        let mut coded = [0; codec::MAX_PACKET];
        let len = encoder.encode(&pcm, plan, &mut coded).unwrap();
        assert_eq!(len, if healthy { 174 } else { 52 });
        let id = repair::FrameIdentity {
            sequence,
            slots,
            source: link.source,
            format: plan.format,
        };
        let gross = overhead + len;
        let mut primary = Vec::new();
        assert!(sender.send(
            repair::Carrier {
                id,
                now: now.into(),
                signal: true,
                current_source: true,
                overhead,
                nominal_codec_bytes: target as usize * usize::from(slots) / 800
            },
            &coded[..len],
            |protected, encoded| {
                primary.extend_from_slice(&codec::typed_header(
                    sequence,
                    true,
                    slots,
                    plan.format,
                    protected,
                ));
                primary.extend_from_slice(encoded);
                true
            }
        ));
        let mut plain = codec::typed_header(sequence, true, slots, plan.format, false).to_vec();
        plain.extend_from_slice(&coded[..len]);
        sender.arm_repeat(link, now, wire::Kind::Lc3Audio, &plain, gross);
        let mut copies = [None, None];
        for (idx, delay) in [3, 5].into_iter().enumerate() {
            sender.repeat_due(now + ms(delay), link, false, |kind, body| {
                assert_eq!(kind, wire::Kind::Lc3Repeat);
                assert_eq!(body, plain);
                copies[idx] = Some(body.to_vec());
                true
            });
        }
        let extra = primary.len() - plain.len();
        let total = gross + extra + copies.iter().flatten().count() * gross;
        if healthy {
            healthy_windows[i / 25] += total;
            if i == 0 || (i + 1) % 25 == 0 {
                sender.feedback(now, if i + 1 == HEALTHY { 750 } else { 0 }, Some(ms(8)));
            }
        } else {
            let n = i - HEALTHY;
            low_wire += total;
            first_repeats += usize::from(copies[0].is_some());
            second_repeats += usize::from(copies[1].is_some());
            history_carriers += usize::from(extra != 0);
            history_bytes += extra;
            // Seed the playback clock with an intact 20ms frame. Omit the first
            // two carriers of one subsequent frame where a third is funded.
            let drop_two = n != 0 && copies[1].is_some() && omitted.is_none();
            let arrival = if drop_two { now + ms(5) } else { now };
            reference.ingest(&primary, arrival);
            if drop_two {
                omitted = Some(n);
                assert!(copies[0].is_some());
                let deadline = receiver.deadline.expect("steady playback deadline");
                assert!(arrival <= deadline && deadline <= now + ms(8));
            } else {
                receiver.ingest(&primary, now);
            }
            for (idx, body) in copies.iter().enumerate() {
                if let Some(body) = body {
                    if !drop_two || idx == 1 {
                        let accepted = receiver.ingest_repeat(
                            body,
                            now + ms(if idx == 0 { 3 } else { 5 }),
                            None,
                        );
                        assert_eq!(matches!(accepted, Arrival::Repeat), drop_two && idx == 1);
                    }
                }
            }
            let mut expected = Vec::new();
            let mut actual = Vec::new();
            reference.drain(now + ms(8), |pcm, plc| {
                assert!(!plc);
                expected.extend_from_slice(pcm);
            });
            receiver.drain(now + ms(8), |pcm, plc| {
                assert!(!plc);
                actual.extend_from_slice(pcm);
            });
            if drop_two {
                assert!(actual.iter().any(|v: &i16| v.unsigned_abs() > 100));
            }
            assert!(
                expected == actual,
                "reconstructed output differed at source packet {n}"
            );
            if (n + 1) % 12 == 0 {
                sender.feedback(now, 750, Some(ms(8)));
            }
        }
        sequence += u64::from(slots);
    }
    if !receiver.blocks.is_empty() {
        let deadline = receiver.deadline.unwrap();
        receiver.drain(deadline, |_, plc| assert!(!plc));
    }
    let evidence = receiver.take_decode_evidence();
    assert_eq!(evidence.original_frames, ((LOW - 1) * 2 * 480) as u64);
    assert_eq!(evidence.fec_frames, 2 * 480);
    assert_eq!(evidence.plc_frames, 0);
    assert!(
        omitted.is_some(),
        "no timely second repeat was ever funded after the first low-rate packet"
    );
    assert!(history_carriers > 0 && history_bytes > 0);
    // Measurement starts after the first healthy primary. Use the lower
    // gross rate over the two complete clean observations and retain 10%.
    let early_rate = (healthy_windows[0] - (overhead + 174)) * 1000 / 240;
    let next_rate = healthy_windows[1] * 1000 / 250;
    let measured_bytes_per_second = early_rate.min(next_rate) * 9 / 10;
    let budget_per_20ms = measured_bytes_per_second * 20 / 1000;
    assert!(low_wire <= LOW * budget_per_20ms);
    assert_eq!(
        low_wire,
        (LOW + first_repeats + second_repeats) * (overhead + 52) + history_bytes
    );
    eprintln!("clean IPv4 bytes/250ms {healthy_windows:?}; {LOW} low carriers: {first_repeats} first repeats, {second_repeats} second repeats, {history_carriers} history carriers ({history_bytes} B), {low_wire} gross bytes; omitted first two at low packet {omitted:?}");
}
