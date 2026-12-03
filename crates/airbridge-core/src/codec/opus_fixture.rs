//! Stateful Opus encoder and decoder for the negotiated primary format.
use super::{Rate, CHANNELS, FRAME_SAMPLES, MAX_PACKET, MAX_SAMPLES, SAMPLE_RATE};
use crate::{lc3::MonoMix, OpusSignal, SendChannels};
use libopus_sys as opus;
use std::ffi::CStr;
use std::io;
use std::ptr::{self, NonNull};

fn checked(code: i32) -> io::Result<usize> {
    if code >= 0 {
        Ok(code as usize)
    } else {
        // SAFETY: libopus returns a static, NUL-terminated string for every error code.
        let message = unsafe { CStr::from_ptr(opus::opus_strerror(code)) };
        Err(io::Error::other(format!(
            "Opus: {}",
            message.to_string_lossy()
        )))
    }
}

fn allocated<T>(raw: *mut T, error: i32) -> io::Result<NonNull<T>> {
    NonNull::new(raw).ok_or_else(|| {
        checked(error)
            .err()
            .unwrap_or_else(|| io::Error::other("Opus could not allocate codec state"))
    })
}

pub(crate) struct Encoder {
    handle: NonNull<opus::OpusEncoder>,
    configured: Option<Rate>,
    input: Option<(SendChannels, OpusSignal)>,
    mono: MonoMix,
    pub(super) lookahead: usize,
    zero_slots: u8,
    silk: bool,
    dtx: bool,
}

// SAFETY: the state is exclusive. Opus permits independent states on different threads,
// and every stateful call requires a mutable reference.
unsafe impl Send for Encoder {}

impl Encoder {
    #[cfg(target_os = "linux")]
    pub(super) fn configured_loss_pct(&self) -> Option<u8> {
        self.configured.map(|rate| rate.loss_percent as u8)
    }

    pub(crate) fn new() -> io::Result<Self> {
        let mut error = 0;
        // SAFETY: valid Opus parameters and a writable error out parameter.
        let raw = unsafe {
            opus::opus_encoder_create(
                SAMPLE_RATE as i32,
                CHANNELS as i32,
                opus::OPUS_APPLICATION_AUDIO as i32,
                &mut error,
            )
        };
        let mut encoder = Self {
            handle: allocated(raw, error)?,
            configured: None,
            input: None,
            mono: MonoMix::default(),
            lookahead: 0,
            zero_slots: 0,
            silk: false,
            dtx: false,
        };
        {
            let mut frames = 0i32;
            // SAFETY: GET_LOOKAHEAD writes the delay at this encoder's 48 kHz input rate.
            checked(unsafe {
                opus::opus_encoder_ctl(
                    encoder.handle.as_ptr(),
                    opus::OPUS_GET_LOOKAHEAD_REQUEST as i32,
                    &raw mut frames,
                )
            })?;
            encoder.lookahead = frames as usize;
        }
        // At constrained rates, the default speech classifier can nearly collapse
        // distinct music channels even when the Opus packet is marked stereo.
        encoder.configure_input(SendChannels::Stereo, OpusSignal::Music)?;
        encoder.setting(opus::OPUS_SET_VBR_REQUEST, 1)?;
        encoder.setting(opus::OPUS_SET_VBR_CONSTRAINT_REQUEST, 1)?;
        Ok(encoder)
    }

    pub(super) fn configure_input(
        &mut self,
        channels: SendChannels,
        signal: OpusSignal,
    ) -> io::Result<()> {
        if self.input != Some((channels, signal)) {
            let force = match channels {
                SendChannels::Auto => opus::OPUS_AUTO,
                SendChannels::Mono => 1,
                SendChannels::Stereo => 2,
            };
            let hint = match signal {
                OpusSignal::Auto => opus::OPUS_AUTO,
                OpusSignal::Voice => opus::OPUS_SIGNAL_VOICE as i32,
                OpusSignal::Music => opus::OPUS_SIGNAL_MUSIC as i32,
            };
            self.setting(opus::OPUS_SET_FORCE_CHANNELS_REQUEST, force)?;
            self.setting(opus::OPUS_SET_SIGNAL_REQUEST, hint)?;
            if channels != SendChannels::Mono {
                self.mono = MonoMix::default();
            }
            self.input = Some((channels, signal));
        }
        Ok(())
    }

    pub(super) fn reset(&mut self) {
        self.mono = MonoMix::default();
        self.zero_slots = 0;
        self.silk = false;
        // SAFETY: RESET_STATE takes no argument and preserves configured CTLs.
        unsafe { opus::opus_encoder_ctl(self.handle.as_ptr(), opus::OPUS_RESET_STATE as i32) };
    }

    pub(super) fn setting(&mut self, request: u32, value: i32) -> io::Result<()> {
        // SAFETY: callers use integer value CTLs on a live encoder.
        checked(unsafe { opus::opus_encoder_ctl(self.handle.as_ptr(), request as i32, value) })
            .map(|_| ())
    }

    pub(crate) fn encode(
        &mut self,
        interleaved: &[i16],
        rate: Rate,
        output: &mut [u8; MAX_PACKET],
    ) -> io::Result<usize> {
        debug_assert!(matches!(interleaved.len(), FRAME_SAMPLES | MAX_SAMPLES));
        if self.configured != Some(rate) {
            self.setting(opus::OPUS_SET_BITRATE_REQUEST, rate.bitrate)?;
            self.setting(opus::OPUS_SET_PACKET_LOSS_PERC_REQUEST, rate.loss_percent)?;
            let fec = i32::from(rate.loss_percent >= 2);
            self.setting(opus::OPUS_SET_INBAND_FEC_REQUEST, fec)?;
            self.configured = Some(rate);
        }
        // Leave silence detection disabled through the overlap and on every
        // nonzero input, including a single LSB in either channel.
        self.zero_slots = if interleaved.iter().all(|&s| s == 0) {
            self.zero_slots.saturating_add(1)
        } else {
            0
        };
        let dtx = self.zero_slots >= 10 && self.silk;
        if dtx != self.dtx {
            self.setting(opus::OPUS_SET_DTX_REQUEST, i32::from(dtx))?;
            self.dtx = dtx;
        }
        let frames = interleaved.len() / CHANNELS;
        let nominal_bytes = rate.bitrate as usize * frames / (SAMPLE_RATE as usize * 8);
        let limit = (nominal_bytes + nominal_bytes / 5 + 1).min(output.len());
        // libopus averages its two input lanes when forced to mono. Supply the
        // same protected mix on both lanes while retaining native codec history.
        // Silence detection above always observes the original capture samples.
        let mut mixed;
        let interleaved = if self
            .input
            .is_some_and(|(channels, _)| channels == SendChannels::Mono)
        {
            mixed = [0; MAX_SAMPLES];
            let target = &mut mixed[..interleaved.len()];
            let mut mono = [0; FRAME_SAMPLES / CHANNELS];
            for (block, out) in interleaved
                .chunks_exact(FRAME_SAMPLES)
                .zip(target.chunks_exact_mut(FRAME_SAMPLES))
            {
                self.mono.mix(block, &mut mono);
                for (frame, &sample) in out.chunks_exact_mut(CHANNELS).zip(&mono) {
                    frame.fill(sample);
                }
            }
            &*target
        } else {
            interleaved
        };
        // SAFETY: buffers cover the declared lengths and the encoder is exclusive.
        let length = checked(unsafe {
            opus::opus_encode(
                self.handle.as_ptr(),
                interleaved.as_ptr(),
                frames as i32,
                output.as_mut_ptr(),
                limit as i32,
            )
        })?;
        self.silk = output[0] >> 3 < 16;
        Ok(length)
    }

    #[cfg(test)]
    pub(super) fn fec_and_bitrate_for_test(&self) -> (i32, i32) {
        let mut fec = 0;
        let mut bitrate = 0;
        // SAFETY: each GET request writes one i32 to its supplied pointer.
        unsafe {
            checked(opus::opus_encoder_ctl(
                self.handle.as_ptr(),
                opus::OPUS_GET_INBAND_FEC_REQUEST as i32,
                &raw mut fec,
            ))
            .unwrap();
            checked(opus::opus_encoder_ctl(
                self.handle.as_ptr(),
                opus::OPUS_GET_BITRATE_REQUEST as i32,
                &raw mut bitrate,
            ))
            .unwrap();
        }
        (fec, bitrate)
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn packet_loss_for_test(&self) -> i32 {
        let mut loss = 0;
        // SAFETY: the GET request writes one i32 to the supplied pointer.
        checked(unsafe {
            opus::opus_encoder_ctl(
                self.handle.as_ptr(),
                opus::OPUS_GET_PACKET_LOSS_PERC_REQUEST as i32,
                &raw mut loss,
            )
        })
        .unwrap();
        loss
    }
}

#[cfg(test)]
#[path = "forced_mono_tests.rs"]
mod forced_mono_tests;

impl Drop for Encoder {
    fn drop(&mut self) {
        // SAFETY: this is the sole owner of the state allocated by opus_encoder_create.
        unsafe { opus::opus_encoder_destroy(self.handle.as_ptr()) }
    }
}

pub(crate) struct Decoder(NonNull<opus::OpusDecoder>);

// SAFETY: like Encoder, this state has exclusive ownership and is never used concurrently.
unsafe impl Send for Decoder {}

impl Decoder {
    /// Packet framing can be verified without touching a decoder predictor.
    pub(super) fn valid_repeat_packet(packet: &[u8]) -> bool {
        if packet.is_empty() || packet.len() > MAX_PACKET {
            return false;
        }
        let mut sizes = [0i16; 48];
        // SAFETY: the two mandatory buffers are valid for their declared sizes.
        // The remaining output arguments are optional.
        let count = unsafe {
            opus::opus_packet_parse(
                packet.as_ptr(),
                packet.len() as i32,
                ptr::null_mut(),
                ptr::null_mut(),
                sizes.as_mut_ptr(),
                ptr::null_mut(),
            )
        };
        count > 0 && sizes.iter().any(|&size| size > 0)
    }

    pub(crate) fn new() -> io::Result<Self> {
        let mut error = 0;
        // SAFETY: valid Opus parameters and a writable error out parameter.
        let raw =
            unsafe { opus::opus_decoder_create(SAMPLE_RATE as i32, CHANNELS as i32, &mut error) };
        Ok(Self(allocated(raw, error)?))
    }

    pub(super) fn copy_state_to(&self, other: &mut Self) {
        // SAFETY: Opus documents decoder state as contiguous and shallow-copyable.
        // Both allocations use the same channel count and are distinct live decoders.
        unsafe {
            let size = opus::opus_decoder_get_size(CHANNELS as i32) as usize;
            ptr::copy_nonoverlapping(self.0.as_ptr().cast::<u8>(), other.0.as_ptr().cast(), size);
        }
    }

    pub(super) fn packet_lbrr(packet: &[u8]) -> i32 {
        // SAFETY: the packet is a validated, bounded readable slice.
        unsafe { opus::opus_packet_has_lbrr(packet.as_ptr(), packet.len() as i32) }
    }

    pub(super) fn decode_fec_frames(&mut self, packet: &[u8], pcm: &mut [i16]) -> Option<usize> {
        let has_fec = Self::packet_lbrr(packet) == 1;
        if !has_fec || !self.decode(Some(packet), pcm, true) {
            return None;
        }
        // A successful FEC decode call can still return pure PLC on a codec-mode transition.
        // Bundled Opus reports a zero final entropy range for PLC. For shorter Opus frames,
        // the decoder can also prepend PLC before decoding the final repairable frame.
        let mut final_range = 0u32;
        // SAFETY: the decoder is alive and this CTL writes one unsigned 32-bit result.
        let status = unsafe {
            opus::opus_decoder_ctl(
                self.0.as_ptr(),
                opus::OPUS_GET_FINAL_RANGE_REQUEST as i32,
                &raw mut final_range,
            )
        };
        if status != opus::OPUS_OK as i32 || final_range == 0 {
            return Some(0);
        }
        // SAFETY: a nonempty packet was successfully decoded immediately above.
        let frame_size =
            unsafe { opus::opus_packet_get_samples_per_frame(packet.as_ptr(), SAMPLE_RATE as i32) };
        Some((frame_size.max(0) as usize).min(pcm.len() / CHANNELS))
    }

    pub(super) fn decode(&mut self, packet: Option<&[u8]>, pcm: &mut [i16], fec: bool) -> bool {
        let (data, len) = packet.map_or((ptr::null(), 0), |bytes| {
            (bytes.as_ptr(), bytes.len() as i32)
        });
        // SAFETY: PCM covers the declared stereo frame count. Data is a packet slice or the
        // null/zero pair used by Opus for packet loss concealment.
        unsafe {
            opus::opus_decode(
                self.0.as_ptr(),
                data,
                len,
                pcm.as_mut_ptr(),
                (pcm.len() / CHANNELS) as i32,
                i32::from(fec),
            ) == (pcm.len() / CHANNELS) as i32
        }
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        // SAFETY: this is the sole owner of the state allocated by opus_decoder_create.
        unsafe { opus::opus_decoder_destroy(self.0.as_ptr()) }
    }
}

#[cfg(test)]
mod input_preference_tests {
    use super::*;

    #[test]
    fn exact_opus_quiet_profiles_replay_native_state_through_tiny_onset() {
        use crate::codec::{canonical_unit, opus_quiet_packet, PrimaryFormat};
        use crate::silence_run::SilenceSpan;
        for (signal, bitrate) in [(OpusSignal::Music, 80_000), (OpusSignal::Voice, 20_000)] {
            let mut encoder = Encoder::new().unwrap();
            encoder.configure_input(SendChannels::Mono, signal).unwrap();
            let rate = Rate { bitrate, loss_percent: 0, ..Rate::default() };
            let mut direct = Decoder::new().unwrap();
            let mut sparse = Decoder::new().unwrap();
            let mut shadow = Decoder::new().unwrap();
            let mut packet = [0; MAX_PACKET];
            let mut quiet = 0;
            for slot in 0..86 {
                let mut pcm = [0; FRAME_SAMPLES];
                if slot < 5 || slot == 85 {
                    for (i, pair) in pcm.chunks_exact_mut(2).enumerate() {
                        let value = if slot == 85 { 1 } else { ((i as f64 * 0.08).sin() * 5000.0) as i16 };
                        pair.fill(value);
                    }
                }
                let len = encoder.encode(&pcm, rate, &mut packet).unwrap();
                if slot == 85 {
                    assert!(!encoder.dtx);
                }
                let mut expected = [0; FRAME_SAMPLES];
                let mut actual = [0; FRAME_SAMPLES];
                assert!(direct.decode(Some(&packet[..len]), &mut expected, false));
                let profile = pcm.iter().all(|&s| s == 0)
                    .then(|| canonical_unit(PrimaryFormat::Opus, &packet[..len])).flatten();
                if let Some(profile) = profile {
                    let span = SilenceSpan { first: slot, end: slot + 1, format: PrimaryFormat::Opus, unit_bytes: profile };
                    let parsed = SilenceSpan::read(&span.bytes()).unwrap();
                    let (reconstructed, size) = opus_quiet_packet(parsed.unit_bytes).unwrap();
                    assert_eq!(packet[..len], reconstructed[..size]);
                    sparse.copy_state_to(&mut shadow);
                    assert!(shadow.decode(Some(&reconstructed[..size]), &mut actual, false));
                    std::mem::swap(&mut sparse, &mut shadow);
                    quiet += 1;
                } else {
                    assert!(sparse.decode(Some(&packet[..len]), &mut actual, false));
                }
                assert_eq!(actual, expected, "slot {slot} at {bitrate}");
            }
            assert!(quiet >= 45, "only {quiet} dictionary slots at {bitrate}");
        }
    }

    #[test]
    fn native_encoder_applies_and_retains_each_signal_hint_and_channel_preference() {
        let mut encoder = Encoder::new().unwrap();
        for (hint, signal_ctl) in [
            (OpusSignal::Voice, opus::OPUS_SIGNAL_VOICE as i32),
            (OpusSignal::Auto, opus::OPUS_AUTO),
            (OpusSignal::Music, opus::OPUS_SIGNAL_MUSIC as i32),
        ] {
            for (channels, channel_ctl) in [
                (SendChannels::Auto, opus::OPUS_AUTO),
                (SendChannels::Mono, 1),
                (SendChannels::Stereo, 2),
            ] {
                encoder.configure_input(channels, hint).unwrap();
                encoder.reset();
                for (request, expected) in [
                    (opus::OPUS_GET_SIGNAL_REQUEST, signal_ctl),
                    (opus::OPUS_GET_FORCE_CHANNELS_REQUEST, channel_ctl),
                ] {
                    let mut value = 0i32;
                    // SAFETY: both GET requests write one i32 to the supplied pointer.
                    checked(unsafe {
                        opus::opus_encoder_ctl(
                            encoder.handle.as_ptr(),
                            request as i32,
                            &raw mut value,
                        )
                    })
                    .unwrap();
                    assert_eq!(value, expected);
                }
            }
        }
    }
}
