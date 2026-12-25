use std::io;

use super::{PrimaryFormat, FRAME_SAMPLES, MAX_PACKET};
use crate::{lc3, OpusSignal, SendChannels, SendCodec};

// Each 10 ms frame carries 1/800 of the target bits per second in bytes.
const BITS_PER_SECOND_PER_FRAME_BYTE: usize = 800;
const STEREO_BYTES_PER_CHANNEL: usize = 30;

#[derive(Clone, Copy)]
pub(crate) struct PrimaryEncoding {
    pub(crate) format: PrimaryFormat,
    channels: usize,
    slots: usize,
    bytes_per_slot: usize,
    opus: Option<(super::Rate, SendChannels, OpusSignal)>,
}

impl PrimaryEncoding {
    #[cfg(test)]
    pub(crate) fn new(bitrate: i32, slots: u8) -> Self {
        Self::with_budget(bitrate, bitrate, slots)
    }

    pub(crate) fn with_budget(target_bitrate: i32, primary_bitrate: i32, slots: u8) -> Self {
        let format_slots = usize::from(slots);
        debug_assert!(matches!(format_slots, 1 | 2));
        let bytes =
            |rate| usize::try_from(rate).unwrap_or_default() / BITS_PER_SECOND_PER_FRAME_BYTE;
        let target = bytes(target_bitrate).min(MAX_PACKET / format_slots);
        let channels = if target >= 2 * STEREO_BYTES_PER_CHANNEL {
            2
        } else {
            1
        };
        let format = PrimaryFormat::lc3(channels, slots).expect("one or two 10 ms LC3 slots");
        // Protect normal stereo quality. Under severe pressure a narrower mono unit
        // can leave part of the existing budget for recovering an earlier frame.
        let floor = if channels == 2 {
            2 * STEREO_BYTES_PER_CHANNEL
        } else {
            20
        }
        .min(target);
        let bytes_per_slot = bytes(primary_bitrate).clamp(floor, target) / channels * channels;
        Self {
            format,
            channels,
            slots: format_slots,
            bytes_per_slot,
            opus: None,
        }
    }

    pub(crate) fn selected(
        rate: super::Rate,
        protection: u8,
        codec: SendCodec,
        kbps: u16,
        preference: SendChannels,
        signal: OpusSignal,
    ) -> Self {
        if matches!(codec, SendCodec::Pcm16 | SendCodec::Flac | crate::SendCodec::Ldac) {
            let pcm = codec == SendCodec::Pcm16;
            return Self {
                format: if pcm { PrimaryFormat::Pcm16 } else { PrimaryFormat::Flac },
                channels: 2,
                slots: 1,
                bytes_per_slot: if codec == SendCodec::Ldac {1321} else {super::linear::MAX_SOURCE},
                opus: None,
            };
        }
        if codec == SendCodec::Lc3 && kbps == 0 && preference == SendChannels::Auto {
            return rate.primary_encoding(protection);
        }
        let primary = super::repair::primary_bitrate(rate.bitrate, protection);
        let primary = if kbps == 0 {
            primary
        } else {
            if codec == SendCodec::Opus && kbps > 160 {i32::from(kbps)*1000} else {primary.min(i32::from(kbps) * 1000)}
        };
        let mut plan = Self::with_budget(rate.bitrate, primary, 1);
        if codec == SendCodec::Opus {
            plan.format = PrimaryFormat::Opus;
            let channels = if primary < 32_000 && preference == SendChannels::Stereo {
                SendChannels::Mono
            } else {
                preference
            };
            plan.opus = Some((
                super::Rate {
                    bitrate: primary,
                    ..rate
                },
                channels,
                signal,
            ));
        } else {
            let bytes = (primary / 800) as usize;
            let channels = match preference {
                SendChannels::Mono => 1,
                SendChannels::Stereo if bytes >= 40 => 2,
                _ => plan.channels,
            };
            // LC3 needs at least 20 bytes per coded channel in each 10 ms unit.
            plan.channels = if bytes < 20 * channels { 1 } else { channels };
            plan.format = PrimaryFormat::lc3(plan.channels, 1).unwrap();
            plan.bytes_per_slot = bytes / plan.channels * plan.channels;
        }
        plan
    }

    fn ldac(self) -> bool { self.format == PrimaryFormat::Flac && self.bytes_per_slot == 1321 }
    pub(crate) fn bitrate(self) -> usize {
        if self.ldac() {return 990_000;}
        self.opus.map_or(
            self.bytes_per_slot * BITS_PER_SECOND_PER_FRAME_BYTE,
            |(rate, _, _)| rate.bitrate as usize,
        )
    }
}

pub(crate) struct PrimaryEncoder {
    native: lc3::Encoder,
    ldac: Option<super::ldac::Encoder>,
    opus: Option<super::Encoder>,
}

impl PrimaryEncoder {
    #[cfg(target_os = "linux")]
    pub(crate) fn configured_opus_loss_pct(&self) -> Option<u8> {
        self.opus.as_ref()?.configured_loss_pct()
    }

    pub(crate) fn new() -> io::Result<Self> {
        Ok(Self {
            native: lc3::Encoder::new()?,
            ldac: None,
            opus: None,
        })
    }

    pub(crate) fn reset(&mut self) {
        self.native.reset();
        self.ldac = None;
        if let Some(opus) = &mut self.opus {
            opus.reset();
        }
    }

    pub(crate) fn release_opus(&mut self) {
        self.opus = None;
    }

    pub(crate) fn prepare(&mut self, plan: PrimaryEncoding) -> io::Result<()> {
        if plan.opus.is_some() {
            if self.opus.is_none() {
                self.opus = Some(super::Encoder::new()?);
            }
        } else {
            self.release_opus();
        }
        Ok(())
    }

    pub(crate) fn delay_frames(&self, plan: PrimaryEncoding) -> usize {
        if plan.ldac() {return 224;}
        if plan.format.is_linear() { return 0; }
        if plan.opus.is_some() {
            self.opus.as_ref().expect("prepared Opus encoder").lookahead
        } else {
            lc3::DELAY_FRAMES
        }
    }

    pub(crate) fn drain_units(&self, plan: PrimaryEncoding) -> usize {
        if plan.ldac() {return 1;}
        if plan.format.is_linear() { return 0; }
        // Carry the delayed input through the encoder, then release synthesis overlap.
        self.delay_frames(plan).div_ceil(FRAME_SAMPLES / crate::CHANNELS) + 1
    }

    /// Returns the dictionary unit for an exact fixed point at this byte budget.
    /// Repeating the same zero input then leaves the next audible frame unchanged.
    pub(crate) fn fixed_zero_unit(&self, plan: PrimaryEncoding) -> Option<u8> {
        if plan.slots != 1 || !plan.format.is_lc3() {
            return None;
        }
        let mut bytes = [0; MAX_PACKET];
        let encoded = &mut bytes[..plan.bytes_per_slot];
        if !self.native.fixed_zero_step(plan.channels, encoded) {
            return None;
        }
        super::canonical_unit(plan.format, encoded)
    }

    pub(crate) fn encode(
        &mut self,
        samples: &[i16],
        plan: PrimaryEncoding,
        output: &mut [u8],
    ) -> io::Result<usize> {
        self.prepare(plan)?;
        if plan.format.is_linear() {
            if samples.len() != FRAME_SAMPLES || output.len() < plan.bytes_per_slot {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "Invalid stereo frame size"));
            }
            if plan.ldac() {return self.ldac.get_or_insert_with(Default::default).encode(samples,output).ok_or_else(||io::Error::other("LDAC encoding failed"));}
            return Ok(super::linear::encode(plan.format, samples, &mut output[..plan.bytes_per_slot]));
        }
        if output.len() < MAX_PACKET {return Err(io::Error::new(io::ErrorKind::InvalidInput,"Short encoder buffer"));}
        if let Some((rate, channels, signal)) = plan.opus {
            let opus = self.opus.as_mut().expect("prepared Opus encoder");
            opus.configure_input(channels, signal)?;
            let limit = if rate.bitrate > 160_000 {super::MAX_OPUS} else {MAX_PACKET};
            let end = limit.min(output.len());
            return opus.encode(samples, rate, &mut output[..end]);
        }
        let length = plan.bytes_per_slot * plan.slots;
        if samples.len() != plan.slots * FRAME_SAMPLES || plan.bytes_per_slot < 20 * plan.channels {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Invalid LC3 frame budget or PCM length",
            ));
        }
        for (source, encoded) in samples
            .chunks_exact(FRAME_SAMPLES)
            .zip(output[..length].chunks_exact_mut(plan.bytes_per_slot))
        {
            if !self.native.encode(plan.channels, source, encoded) {
                self.reset();
                return Err(io::Error::other("LC3 could not encode the audio frame"));
            }
        }
        Ok(length)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_zero_probe_preserves_native_history_on_rejection_and_on_resumption() {
        const ZERO: [i16; FRAME_SAMPLES] = [0; FRAME_SAMPLES];
        let mut changing_canonical = false;
        for rate in [20_000, 24_000, 40_000, 48_000, 64_000, 184_000] {
            let plan = PrimaryEncoding::new(rate, 1);
            let mut checked = PrimaryEncoder::new().unwrap();
            let mut continuous = PrimaryEncoder::new().unwrap();
            let mut left = [0; MAX_PACKET];
            let mut right = [0; MAX_PACKET];
            let signal = |slot: usize| {
                std::array::from_fn::<_, FRAME_SAMPLES, _>(|i| {
                    let position = (slot * FRAME_SAMPLES + i) / 2;
                    if i % 2 == 0 {
                        0
                    } else {
                        ((position as f64 * 0.023).sin() * 28000.0) as i16
                    }
                })
            };
            assert!(checked.fixed_zero_unit(plan).is_none());
            for slot in 0..20 {
                let pcm = signal(slot);
                let n = checked.encode(&pcm, plan, &mut left).unwrap();
                continuous.encode(&pcm, plan, &mut right).unwrap();
                assert_eq!(left[..n], right[..n]);
            }
            // Rejected probes must never advance the live lane, including
            // when the encoder has emitted dictionary bytes but is still settling.
            let mut fixed = false;
            for _ in 0..100 {
                let n = checked.encode(&ZERO, plan, &mut left).unwrap();
                continuous.encode(&ZERO, plan, &mut right).unwrap();
                assert_eq!(left[..n], right[..n]);
                let canonical = super::super::canonical_unit(plan.format, &left[..n]);
                if let Some(unit) = checked.fixed_zero_unit(plan) {
                    assert_eq!(canonical, Some(unit));
                    fixed = true;
                    break;
                }
                changing_canonical |= canonical.is_some();
            }
            assert!(fixed, "no fixed point at {rate} bits/s");
            for _ in 0..75 {
                let n = continuous.encode(&ZERO, plan, &mut right).unwrap();
                assert_eq!(right[..n], left[..n]);
            }
            for slot in 0..12 {
                let pcm = signal(slot);
                let n = checked.encode(&pcm, plan, &mut left).unwrap();
                continuous.encode(&pcm, plan, &mut right).unwrap();
                assert_eq!(left[..n], right[..n], "changed onset at {rate} bits/s");
            }
            checked.reset();
            assert!(checked.fixed_zero_unit(plan).is_none());
        }
        assert!(
            changing_canonical,
            "expected at least one changing native history with canonical bytes"
        );
    }

    #[test]
    fn first_audible_frame_after_skipped_silence_matches_a_continuous_encoder_across_profiles() {
        use crate::codec::{silence, PrimaryDecoder};

        const SKIP_START: usize = 108;
        const RESUME: usize = SKIP_START + 100;
        for (old_rate, new_rate) in [(20_000, 64_000), (64_000, 20_000), (64_000, 80_000)] {
            let old = PrimaryEncoding::new(old_rate, 1);
            let new = PrimaryEncoding::new(new_rate, 1);
            let mut sparse = PrimaryEncoder::new().unwrap();
            let mut continuous = PrimaryEncoder::new().unwrap();
            let mut sparse_decoder = PrimaryDecoder::new().unwrap();
            let mut continuous_decoder = PrimaryDecoder::new().unwrap();
            let mut sparse_packet = [0; MAX_PACKET];
            let mut continuous_packet = [0; MAX_PACKET];
            let mut canonical = None;

            for slot in 0..RESUME + 4 {
                let plan = if slot < RESUME { old } else { new };
                let mut source = [0; FRAME_SAMPLES];
                if slot < 8 || slot >= RESUME {
                    for (i, frame) in source.chunks_exact_mut(2).enumerate() {
                        let time = (slot * (FRAME_SAMPLES / 2) + i) as f64 * std::f64::consts::TAU
                            / f64::from(crate::SAMPLE_RATE);
                        frame[0] = ((time * 733.0).sin() * 12_000.0) as i16;
                        frame[1] = ((time * 2117.0).sin() * 9000.0) as i16;
                    }
                }

                let n = continuous
                    .encode(&source, plan, &mut continuous_packet)
                    .unwrap();
                if slot == SKIP_START {
                    let unit = sparse
                        .fixed_zero_unit(old)
                        .expect("settled digital silence");
                    canonical = silence::expand(
                        &[unit],
                        old.format.minimum_lc3_bytes().unwrap(),
                        &mut sparse_packet,
                    );
                }
                let m = if (SKIP_START..RESUME).contains(&slot) {
                    canonical.expect("expanded dictionary packet")
                } else {
                    sparse.encode(&source, plan, &mut sparse_packet).unwrap()
                };
                assert_eq!(
                    &sparse_packet[..m],
                    &continuous_packet[..n],
                    "encoded slot {slot}, {old_rate} to {new_rate}"
                );

                let mut played = [0; FRAME_SAMPLES];
                let mut reference = [0; FRAME_SAMPLES];
                assert_eq!(
                    sparse_decoder.decode_source(plan.format, &sparse_packet[..m], &mut played),
                    (1, false)
                );
                assert_eq!(
                    continuous_decoder.decode_source(
                        plan.format,
                        &continuous_packet[..n],
                        &mut reference
                    ),
                    (1, false)
                );
                assert_eq!(
                    played, reference,
                    "decoded slot {slot}, {old_rate} to {new_rate}"
                );
                if slot >= RESUME {
                    // Past the codec overlap and the stereo-to-mono transition.
                    let tail = &played[FRAME_SAMPLES / 2..];
                    for lane in 0..2 {
                        let energy: i64 = tail[lane..]
                            .iter()
                            .step_by(2)
                            .map(|&s| i64::from(s) * i64::from(s))
                            .sum();
                        assert!(
                            energy > (tail.len() / 2) as i64 * 128 * 128,
                            "silent lane {lane} at slot {slot}, {old_rate} to {new_rate}"
                        );
                    }
                    let distinct = tail.chunks_exact(2).any(|frame| frame[0] != frame[1]);
                    assert_eq!(
                        distinct,
                        new.channels == 2,
                        "channel layout at slot {slot}, {old_rate} to {new_rate}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_zero_fixed_point_is_scoped_to_a_single_slot_and_native_profile() {
        let stereo = PrimaryEncoding::new(64_000, 1);
        let mut encoder = PrimaryEncoder::new().unwrap();
        let mut encoded = [0; MAX_PACKET];
        for _ in 0..100 {
            encoder
                .encode(&[0; FRAME_SAMPLES], stereo, &mut encoded)
                .unwrap();
        }
        assert_eq!(encoder.fixed_zero_unit(stereo), Some(40));
        assert!(encoder
            .fixed_zero_unit(PrimaryEncoding::new(24_000, 1))
            .is_none());
        assert!(encoder
            .fixed_zero_unit(PrimaryEncoding::new(64_000, 2))
            .is_none());
    }

    #[test]
    fn primary_bitrate_keeps_short_frames_and_stereo_as_the_budget_allows() {
        let normal = PrimaryEncoding::new(64_000, 1);
        assert_eq!(normal.format, PrimaryFormat::Lc3Stereo10);
        assert_eq!(normal.bytes_per_slot, 80);
        assert_eq!(
            PrimaryEncoding::new(48_000, 1).format,
            PrimaryFormat::Lc3Stereo10
        );
        let low = PrimaryEncoding::new(24_000, 2);
        assert_eq!(low.format, PrimaryFormat::Lc3Mono20);
        assert_eq!(low.bytes_per_slot, 30);
        assert_eq!(
            PrimaryEncoding::with_budget(64_000, 56_000, 1).bytes_per_slot,
            70
        );
        assert_eq!(
            PrimaryEncoding::with_budget(48_000, 42_000, 2).bytes_per_slot,
            60
        );
        assert_eq!(
            PrimaryEncoding::with_budget(24_000, 21_000, 2).bytes_per_slot,
            26
        );
        for slots in [1, 2] {
            for bitrate in (24_000..=super::super::MAX_RATE).step_by(1_000) {
                let plan = PrimaryEncoding::new(bitrate, slots);
                assert!(plan.bitrate() <= bitrate as usize);
                assert!(plan.bytes_per_slot * usize::from(slots) <= MAX_PACKET);
            }
        }
    }
}

#[cfg(test)]
mod opus_fec_policy_tests {
    use super::*;
    use crate::codec::Rate;

    #[cfg(target_os = "linux")]
    #[test]
    fn zero_loss_rtt_diagnostics_preserve_native_opus_decisions() {
        use crate::codec::RateControl;
        use crate::diagnostics::{RttDecisionCounts, ZeroLossRttDecisions};
        use crate::evidence_time::Time;
        use crate::rtt_evidence::Evidence;
        use std::time::{Duration, Instant};

        // Fixed oracle for the incumbent rate and maximum protection allocation.
        // The final loss report crosses the RTT clear limit too, but cuts for
        // a nonzero report do not belong to this diagnostic.
        let reports = [
            (10_000, 0, 64_000, 56_000),
            (80_000, 0, 51_000, 44_625),
            (10_000, 0, 51_000, 44_625),
            (80_000, 0, 40_000, 35_000),
            (10_000, 0, 40_000, 35_000),
            (80_000, 0, 32_000, 28_000),
            (10_000, 0, 32_000, 28_000),
            (80_000, 0, 25_000, 21_875),
            (10_000, 0, 25_000, 21_875),
            (80_000, 0, 24_000, 21_000),
            (10_000, 0, 24_000, 21_000),
            (80_000, 0, 24_000, 21_000),
            (10_000, 0, 24_000, 21_000),
            (80_000, 40, 24_000, 21_000),
        ];
        let start = Instant::now();
        let mut pcm = [0; FRAME_SAMPLES];
        pcm[..crate::CHANNELS].fill(1024);

        // Change only the ingress comparison while holding the received-at
        // timestamps, handled RTT and loss reports fixed across runs.
        for (peak_ingress, comparable, ingress_clear) in [
            (10_000, true, true),
            (25_000, true, true), // exactly at the incumbent clear limit
            (80_000, true, false),
            (0, false, false),
            (80_001, false, false),
        ] {
            let evidence = Evidence::default();
            let mut incumbent = RateControl::default();
            let mut observed = RateControl::default();
            let mut decisions = ZeroLossRttDecisions::default();
            let mut encoder = PrimaryEncoder::new().unwrap();
            let mut packet = [0; MAX_PACKET];
            for (i, (handled_us, loss, gross, primary)) in reports.into_iter().enumerate() {
                let ingress = start + Duration::from_millis(350 * (i as u64 + 1));
                let ingress_us = if handled_us == 10_000 { 10_000 } else { peak_ingress };
                let sent_at = ingress - Duration::from_micros(ingress_us);
                let cookie = sent_at.duration_since(start).as_micros() as u64;
                let token = evidence.begin(1, cookie, Time::model(sent_at));
                evidence.complete(token, true);
                evidence.pong(1, cookie, Time::model(ingress), handled_us);
                let sampled_now = Time::model(ingress + Duration::from_millis(100));
                let sample = evidence.fresh(1, sampled_now).unwrap();
                assert_eq!(sample.received_at, Time::model(ingress).age.unwrap());
                assert_eq!(sample.rtt_us, handled_us);
                assert_eq!(
                    sample.ingress_rtt_us.map(|time| u64::from(time.get())),
                    (handled_us == 10_000 || comparable).then_some(ingress_us),
                );
                let sample_rtt = Some((sample.received_at.ns() / 1_000_000, sample.rtt_us));
                incumbent.observe(loss, sample_rtt);
                observed.observe_with_rtt_diagnostics(
                    loss, sample_rtt, sample.ingress_rtt_us, &mut decisions,
                );
                if i == 0 {
                    assert_eq!(decisions, ZeroLossRttDecisions::default());
                }
                assert_eq!(incumbent.rate.bitrate, gross);
                assert_eq!(observed.rate, incumbent.rate);

                let plan = PrimaryEncoding::selected(
                    observed.rate, 100, SendCodec::Opus, 0, SendChannels::Auto, OpusSignal::Music,
                );
                encoder.encode(&pcm, plan, &mut packet).unwrap();
                let opus = encoder.opus.as_ref().unwrap();
                assert_eq!(opus.fec_and_bitrate_for_test(), (i32::from(loss != 0), primary));
                assert_eq!(opus.packet_loss_for_test(), if loss == 40 { 4 } else { 0 });
            }
            let expected = |total| RttDecisionCounts {
                total,
                comparable: if comparable { total } else { 0 },
                ingress_clear: if ingress_clear { total } else { 0 },
            };
            assert_eq!(decisions.cuts, expected(5));
            assert_eq!(decisions.floor_clamps, expected(1));
        }
    }

    #[test]
    fn opus_fec_uses_reported_loss_across_protection_bitrates() {
        let mut encoder = PrimaryEncoder::new().unwrap();
        let mut pcm = [0; FRAME_SAMPLES];
        pcm[..crate::CHANNELS].fill(1024);
        let mut packet = [0; MAX_PACKET];

        for (gross, protection, cap, primary) in [
            (35_000, 0, 0, 32_813),
            (35_000, 50, 0, 31_719),
            (35_000, 100, 0, 30_625),
            (24_000, 100, 0, 21_000),
            (64_000, 100, 32, 32_000),
            // Exercise the planner's cap below the smallest current UI preset.
            (64_000, 100, 24, 24_000),
        ] {
            let plan = PrimaryEncoding::selected(
                Rate { bitrate: gross, loss_percent: 4 },
                protection,
                SendCodec::Opus,
                cap,
                SendChannels::Auto,
                OpusSignal::Music,
            );
            assert_eq!(plan.bitrate(), primary as usize);
            encoder.encode(&pcm, plan, &mut packet).unwrap();
            assert_eq!(
                encoder.opus.as_ref().unwrap().fec_and_bitrate_for_test(),
                (1, primary),
                "gross {gross}, protection {protection}, cap {cap}",
            );
        }
    }

    #[test]
    fn opus_fec_reconfigures_at_the_loss_threshold_without_a_bitrate_change() {
        let mut encoder = PrimaryEncoder::new().unwrap();
        let mut pcm = [0; FRAME_SAMPLES];
        pcm[..crate::CHANNELS].fill(1024);
        let mut packet = [0; MAX_PACKET];

        for (loss_percent, expected_fec) in [(1, 0), (2, 1), (2, 1), (1, 0)] {
            let plan = PrimaryEncoding::selected(
                Rate { bitrate: 35_000, loss_percent },
                100,
                SendCodec::Opus,
                0,
                SendChannels::Auto,
                OpusSignal::Music,
            );
            assert_eq!(plan.bitrate(), 30_625);
            encoder.encode(&pcm, plan, &mut packet).unwrap();
            assert_eq!(
                encoder.opus.as_ref().unwrap().fec_and_bitrate_for_test(),
                (expected_fec, 30_625),
                "loss {loss_percent}%",
            );
        }
    }
}

#[cfg(test)]
mod timing_tests {
    use super::*;
    use crate::codec::{PrimaryDecoder, Rate};

    #[test]
    fn quiet_final_impulse_returns_at_reported_delay_after_each_switch() {
        let mut encoder = PrimaryEncoder::new().unwrap();
        let mut decoder = PrimaryDecoder::new().unwrap();
        let frames = FRAME_SAMPLES / crate::CHANNELS;
        assert!(encoder.opus.is_none());
        for codec in [SendCodec::Lc3, SendCodec::Opus, SendCodec::Lc3] {
            encoder.reset();
            let plan = PrimaryEncoding::selected(
                Rate::default(), 0, codec, 0, SendChannels::Stereo, OpusSignal::Music,
            );
            encoder.prepare(plan).unwrap();
            assert_eq!(encoder.opus.is_some(), codec == SendCodec::Opus);
            let mut source = [0; FRAME_SAMPLES];
            source[FRAME_SAMPLES - 2..].fill(1024);
            let mut decoded = Vec::new();
            for _ in 0..=encoder.drain_units(plan) {
                let mut bytes = [0; MAX_PACKET];
                let n = encoder.encode(&source, plan, &mut bytes).unwrap();
                let mut pcm = [0; FRAME_SAMPLES];
                assert_eq!(decoder.decode_original(plan.format, &bytes[..n], &mut pcm), 1);
                decoded.extend(pcm.chunks_exact(2).map(|pair| pair[0]));
                source.fill(0);
            }
            let (index, peak) = decoded.iter().enumerate()
                .max_by_key(|(_, sample)| sample.unsigned_abs()).unwrap();
            assert!(peak.unsigned_abs() > 10);
            let marked = frames - 1 + encoder.delay_frames(plan);
            assert!(index.abs_diff(marked) <= 2, "decoded peak {index} vs mark {marked}");
        }
    }
}
