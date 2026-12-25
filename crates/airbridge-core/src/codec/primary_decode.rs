use super::{PrimaryFormat, FRAME_SAMPLES, MAX_SAMPLES};
use crate::lc3;
use std::io;

/// Decoder state follows the playout timeline, including missing frames.
pub(crate) struct PrimaryDecoder {
    lc3: lc3::Decoder,
    ldac: Option<super::ldac::Decoder>,
    opus: Option<super::Decoder>,
    last: Option<PrimaryFormat>,
}

impl PrimaryDecoder {
    pub(crate) fn new() -> io::Result<Self> {
        Ok(Self {
            lc3: lc3::Decoder::new()?,
            ldac: None,
            opus: None,
            last: None,
        })
    }

    pub(super) fn reset(&mut self) {
        self.lc3.reset();
        self.opus = None;
        self.last = None;
        self.ldac = None;
    }

    /// Forks established native decoder history into worker-owned scratch.
    pub(super) fn copy_lc3_state_to(&self, destination: &mut Self) -> bool {
        if !self.last.is_some_and(PrimaryFormat::is_lc3) {
            return false;
        }
        self.lc3.copy_state_to(&mut destination.lc3);
        destination.opus = None;
        destination.last = self.last;
        true
    }

    pub(super) fn copy_quiet_state_to(&self, destination: &mut Self) -> bool {
        let Some(opus) = &self.opus else {
            return self.copy_lc3_state_to(destination);
        };
        let Some(shadow) = destination.select_opus() else {
            return false;
        };
        opus.copy_state_to(shadow);
        true
    }

    fn select_opus(&mut self) -> Option<&mut super::Decoder> {
        if self.opus.is_none() {
            self.opus = Some(super::Decoder::new().ok()?);
            self.lc3.reset();
        }
        self.last = Some(PrimaryFormat::Opus);
        self.opus.as_mut()
    }

    fn select_lc3(&mut self, format: PrimaryFormat) {
        // The native LC3 decoder owns the overlap across mono/stereo and rate changes.
        self.opus = None;
        self.last = Some(format);
    }

    /// A failed optional decode must leave the live state available for FEC or PLC.
    /// The decode worker lazily allocates and reuses one Opus state for this purpose.
    pub(super) fn decode_opus_repeat(
        &mut self,
        scratch: &mut Option<super::Decoder>,
        bytes: &[u8],
        pcm: &mut [i16; FRAME_SAMPLES],
    ) -> bool {
        let Some(live) = self.opus.as_mut() else { return false; };
        if scratch.is_none() {
            *scratch = super::Decoder::new().ok();
        }
        let Some(candidate) = scratch.as_mut() else { return false; };
        live.copy_state_to(candidate);
        if !candidate.decode(Some(bytes), pcm, false) {
            return false;
        }
        std::mem::swap(live, candidate);
        true
    }

    /// Each set bit identifies a 10 ms slot containing decoded source audio.
    /// Other slots have already undergone concealment.
    pub(super) fn decode_original(
        &mut self,
        format: PrimaryFormat,
        bytes: &[u8],
        pcm: &mut [i16],
    ) -> u8 {
        self.decode_source(format, bytes, pcm).0
    }

    /// Fully original slot mask and whether any slot also contained partial stereo.
    pub(super) fn decode_source(
        &mut self,
        format: PrimaryFormat,
        bytes: &[u8],
        pcm: &mut [i16],
    ) -> (u8, bool) {
        let Some(slots) = format.slots(bytes) else {
            self.decode_plc(pcm);
            return (0, false);
        };
        if pcm.len() != FRAME_SAMPLES * usize::from(slots) {
            self.decode_plc(pcm);
            return (0, false);
        }
        if format.is_linear() {
            if self.last != Some(format) {
                self.reset();
                self.last = Some(format);
            }
            let valid = if format == PrimaryFormat::Flac && super::linear::is_ldac(bytes) {
                self.ldac.get_or_insert_with(Default::default).decode(bytes,pcm)
            } else {
                self.ldac = None;
                super::linear::decode(format,bytes,pcm)
            };
            if !valid {pcm.fill(0); return (0,false);}
            return (1, false);
        }
        if format == PrimaryFormat::Opus {
            if self
                .select_opus()
                .is_some_and(|opus| opus.decode(Some(bytes), pcm, false))
            {
                return ((1 << slots) - 1, false);
            }
            self.decode_plc(pcm);
            return (0, false);
        }
        self.select_lc3(format);
        let channels = format.channels().expect("validated LC3 channel layout");
        let bytes_per_slot = bytes.len() / usize::from(slots);
        let mut originals = 0;
        let mut partial_stereo = false;
        for (index, (frame, samples)) in bytes
            .chunks_exact(bytes_per_slot)
            .zip(pcm.chunks_exact_mut(FRAME_SAMPLES))
            .enumerate()
        {
            match self.lc3.decode(channels, Some(frame), samples) {
                lc3::DecodeResult::Original => originals |= 1 << index,
                lc3::DecodeResult::PartialStereo => partial_stereo = true,
                lc3::DecodeResult::Concealed => {}
                // Invalid arguments did not advance native state; conceal once.
                lc3::DecodeResult::Invalid => self.conceal_lc3(channels, samples),
            }
        }
        (originals, partial_stereo)
    }

    fn conceal_lc3(&mut self, channels: usize, pcm: &mut [i16]) {
        if let lc3::DecodeResult::Invalid = self.lc3.decode(channels, None, pcm) {
            pcm.fill(0);
        }
    }

    pub(super) fn decode_plc(&mut self, pcm: &mut [i16]) {
        let Some(format) = self.last else {
            pcm.fill(0);
            return;
        };
        if format.is_linear() {
            self.ldac = None;
            pcm.fill(0);
            return;
        }
        if format == PrimaryFormat::Opus {
            if !self
                .opus
                .as_mut()
                .is_some_and(|opus| opus.decode(None, pcm, false))
            {
                pcm.fill(0);
            }
            return;
        }
        if !matches!(pcm.len(), FRAME_SAMPLES | MAX_SAMPLES) {
            pcm.fill(0);
            return;
        }
        let channels = format.channels().expect("validated LC3 channel layout");
        for samples in pcm.chunks_exact_mut(FRAME_SAMPLES) {
            self.conceal_lc3(channels, samples);
        }
    }

    pub(super) fn decode_fec_frames(
        &mut self,
        format: PrimaryFormat,
        packet: &[u8],
        pcm: &mut [i16],
    ) -> Option<usize> {
        if format == PrimaryFormat::Opus && super::Decoder::packet_lbrr(packet) == 1 {
            self.select_opus()?.decode_fec_frames(packet, pcm)
        } else {
            None
        }
    }
}

#[cfg(test)]
#[path = "primary_decode_tests.rs"]
mod tests;
