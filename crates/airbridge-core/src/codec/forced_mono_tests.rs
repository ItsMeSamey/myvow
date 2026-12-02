use super::*;
use crate::codec::{PrimaryDecoder, PrimaryEncoder, PrimaryEncoding, PrimaryFormat};
use crate::SendCodec;

fn plan(target: i32, ceiling_kbps: u16, channels: SendChannels) -> PrimaryEncoding {
    let rate = Rate {
        bitrate: target,
        loss_percent: 0,
    };
    PrimaryEncoding::selected(
        rate,
        100,
        SendCodec::Opus,
        ceiling_kbps,
        channels,
        OpusSignal::Music,
    )
}

fn tone(frame: usize, amplitude: i16) -> i16 {
    let phase = std::f64::consts::TAU * (frame % 48) as f64 / 48.0;
    (f64::from(amplitude) * phase.sin()).round() as i16
}

// Drive a second native Opus encoder directly. Its input is the expected PCM
// at the encoder API, independent of VOW's mix and channel-selection branch.
fn reference_packet(
    native: &mut Encoder,
    channels: SendChannels,
    bitrate: usize,
    pcm: &[i16],
) -> Vec<u8> {
    native.configure_input(channels, OpusSignal::Music).unwrap();
    native
        .setting(opus::OPUS_SET_BITRATE_REQUEST, bitrate as i32)
        .unwrap();
    let frames = pcm.len() / CHANNELS;
    let nominal = bitrate * frames / (SAMPLE_RATE as usize * 8);
    let mut output = vec![0; nominal + nominal / 5 + 1];
    // SAFETY: both buffers cover their declared counts on this exclusive stereo encoder.
    let count = checked(unsafe {
        opus::opus_encode(
            native.handle.as_ptr(),
            pcm.as_ptr(),
            frames as i32,
            output.as_mut_ptr(),
            output.len() as i32,
        )
    })
    .unwrap();
    output.truncate(count);
    output
}

#[test]
fn forced_mono_twenty_ms_keeps_both_halves_and_the_next_ten_ms_phase() {
    let mut sender = Encoder::new().unwrap();
    sender
        .configure_input(SendChannels::Mono, OpusSignal::Music)
        .unwrap();
    let mut native = Encoder::new().unwrap();
    let mut decoder = PrimaryDecoder::new().unwrap();
    let rate = Rate {
        bitrate: 64_000,
        loss_percent: 0,
    };
    for samples in [MAX_SAMPLES, FRAME_SAMPLES] {
        let mut input = vec![0; samples];
        let mut expected = vec![0; samples];
        for (i, (src, api)) in input
            .chunks_exact_mut(CHANNELS)
            .zip(expected.chunks_exact_mut(CHANNELS))
            .enumerate()
        {
            if samples == MAX_SAMPLES && i < FRAME_SAMPLES / CHANNELS {
                let active = tone(i, 5000);
                src.copy_from_slice(&[0, active]);
                api.fill(active);
            } else {
                // Both the second half and the next packet retain the right reference.
                let left = tone(i * 2, 8000);
                src.copy_from_slice(&[left, -left]);
                api.fill(-left);
            }
        }
        let mut packet = [0; MAX_PACKET];
        let len = sender.encode(&input, rate, &mut packet).unwrap();
        let baseline = reference_packet(
            &mut native,
            SendChannels::Mono,
            rate.bitrate as usize,
            &expected,
        );
        assert_eq!(&packet[..len], &baseline);
        let slots = samples / FRAME_SAMPLES;
        let mut decoded = vec![0; samples];
        assert_eq!(
            decoder.decode_original(PrimaryFormat::Opus, &packet[..len], &mut decoded),
            (1 << slots) - 1
        );
    }
}

#[test]
fn selected_forced_mono_preserves_opposed_panned_and_quiet_programs() {
    for (target, preference) in [(80_000, SendChannels::Mono), (32_000, SendChannels::Stereo)] {
        let plan = plan(target, 0, preference);
        for (left, right, amplitude) in [
            (1, 1, 8000),
            (1, -1, 8000),
            (1, 0, 8000),
            (0, 1, 8000),
            (1, -1, 192),
        ] {
            let mut sender = PrimaryEncoder::new().unwrap();
            let mut reference = Encoder::new().unwrap();
            let mut decoder = PrimaryDecoder::new().unwrap();
            let expected: [i16; FRAME_SAMPLES] =
                std::array::from_fn(|i| tone(i / CHANNELS, amplitude));
            let pcm: [i16; FRAME_SAMPLES] =
                std::array::from_fn(|i| expected[i] * [left, right][i % CHANNELS]);
            let mut energy = 0_i64;
            for slot in 0..24 {
                let mut packet = [0; MAX_PACKET];
                let len = sender.encode(&pcm, plan, &mut packet).unwrap();
                let baseline = reference_packet(
                    &mut reference,
                    SendChannels::Mono,
                    plan.bitrate(),
                    &expected,
                );
                assert_eq!(
                    &packet[..len],
                    &baseline,
                    "slot {slot}, {preference:?}, {left}/{right}"
                );
                assert_eq!(1 + ((packet[0] >> 2) & 1), 1);
                let mut out = [0; FRAME_SAMPLES];
                assert_eq!(
                    decoder.decode_original(PrimaryFormat::Opus, &packet[..len], &mut out),
                    1
                );
                if slot >= 16 {
                    energy += out
                        .chunks_exact(CHANNELS)
                        .map(|f| i64::from(f[0]).pow(2))
                        .sum::<i64>();
                }
            }
            let frames = (8 * FRAME_SAMPLES / CHANNELS) as i64;
            assert!(
                energy > frames * i64::from(amplitude).pow(2) / 8,
                "decoded level at {target}, {left}/{right}, amplitude {amplitude}"
            );
        }
    }
}

#[test]
fn mono_to_stereo_or_auto_keeps_native_packets_and_scopes_phase_to_the_mono_run() {
    for (middle_target, ceiling, middle_channels) in [
        (80_000, 0, SendChannels::Stereo),
        (80_000, 32, SendChannels::Stereo),
        (32_000, 0, SendChannels::Auto),
    ] {
        let mono = plan(80_000, 0, SendChannels::Mono);
        let middle = plan(middle_target, ceiling, middle_channels);
        let mut sender = PrimaryEncoder::new().unwrap();
        let mut reference = Encoder::new().unwrap();
        let mut decoder = PrimaryDecoder::new().unwrap();
        for slot in 0..27 {
            if slot == 25 {
                sender.reset();
                reference.reset();
                decoder.reset();
            }
            let in_middle = (5..13).contains(&slot);
            let selected = if in_middle { middle } else { mono };
            let channels = if in_middle {
                middle_channels
            } else {
                SendChannels::Mono
            };
            let mut pcm = [0; FRAME_SAMPLES];
            let mut expected = [0; FRAME_SAMPLES];
            for (i, (input, api)) in pcm
                .chunks_exact_mut(CHANNELS)
                .zip(expected.chunks_exact_mut(CHANNELS))
                .enumerate()
            {
                let sample = tone(i, 8000);
                let (source, native) = match slot {
                    0 => ([0, sample], [sample; 2]),
                    // The hard right establishes right as the phase reference.
                    1..=4 => ([sample, -sample], [-sample; 2]),
                    5..=12 => {
                        let stereo = [sample, tone(i * 3, 5000)];
                        (stereo, stereo)
                    }
                    19 => ([0; 2], [0; 2]),
                    20 => ([0, sample], [sample; 2]),
                    21..=24 => ([sample, -sample], [-sample; 2]),
                    // A new mono run or a source reset starts left on an even-energy tie.
                    _ => ([sample, -sample], [sample; 2]),
                };
                input.copy_from_slice(&source);
                api.copy_from_slice(&native);
            }
            let mut packet = [0; MAX_PACKET];
            let len = sender.encode(&pcm, selected, &mut packet).unwrap();
            let baseline =
                reference_packet(&mut reference, channels, selected.bitrate(), &expected);
            assert_eq!(
                &packet[..len],
                &baseline,
                "slot {slot} with {middle_channels:?} at {ceiling}"
            );
            assert_eq!(
                decoder.decode_original(
                    PrimaryFormat::Opus,
                    &packet[..len],
                    &mut [0; FRAME_SAMPLES]
                ),
                1
            );
        }
    }
}
