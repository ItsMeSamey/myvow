use super::{FORMAT_SHIFT, MAX_PACKET, MIN_LC3_UNIT_BYTES};

/// LC3 units contain 10 ms of PCM for one channel. Aggregates store successive
/// stereo or mono frames with the same number of bytes in every channel unit.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub(crate) enum PrimaryFormat {
    Pcm16 = 5,
    Flac = 6,
    Opus = 7,
    Lc3Stereo10 = 1,
    Lc3Stereo20 = 2,
    Lc3Mono10 = 3,
    Lc3Mono20 = 4,
}

impl PrimaryFormat {
    pub(super) fn from_header(word: u32) -> Option<Self> {
        match (word >> FORMAT_SHIFT) & 7 {
            5 => Some(Self::Pcm16),
            6 => Some(Self::Flac),
            7 => Some(Self::Opus),
            1 => Some(Self::Lc3Stereo10),
            2 => Some(Self::Lc3Stereo20),
            3 => Some(Self::Lc3Mono10),
            4 => Some(Self::Lc3Mono20),
            _ => None,
        }
    }

    pub(super) fn lc3(channels: usize, slots: u8) -> Option<Self> {
        match (channels, slots) {
            (2, 1) => Some(Self::Lc3Stereo10),
            (2, 2) => Some(Self::Lc3Stereo20),
            (1, 1) => Some(Self::Lc3Mono10),
            (1, 2) => Some(Self::Lc3Mono20),
            _ => None,
        }
    }

    pub(super) fn channels(self) -> Option<usize> {
        match self {
            Self::Lc3Stereo10 | Self::Lc3Stereo20 => Some(2),
            Self::Lc3Mono10 | Self::Lc3Mono20 => Some(1),
            Self::Opus | Self::Pcm16 | Self::Flac => None,
        }
    }

    pub(crate) fn is_linear(self) -> bool {
        matches!(self, Self::Pcm16 | Self::Flac)
    }

    pub(crate) fn is_lc3(self) -> bool {
        self.channels().is_some()
    }

    pub(super) fn minimum_lc3_bytes(self) -> Option<usize> {
        let slots = match self {
            Self::Lc3Stereo10 | Self::Lc3Mono10 => 1,
            Self::Lc3Stereo20 | Self::Lc3Mono20 => 2,
            Self::Opus | Self::Pcm16 | Self::Flac => return None,
        };
        self.channels()
            .map(|channels| MIN_LC3_UNIT_BYTES * channels * slots)
    }

    /// Call only for a complete primary accepted by the decoder.
    pub(super) fn received_encoding(self, bytes: &[u8], slots: u8) -> crate::ReceivedAudioEncoding {
        if self.is_linear() {
            return crate::ReceivedAudioEncoding {
                codec: if self == Self::Pcm16 { crate::SendCodec::Pcm16 } else if super::linear::is_ldac(bytes) { crate::SendCodec::Ldac } else { crate::SendCodec::Flac },
                channels: 2,
                bitrate_bps: Some(if self == Self::Flac && super::linear::is_ldac(bytes) {990_000} else {bytes.len() as u32 * 800}),
            };
        }
        match self.channels() {
            Some(channels) => crate::ReceivedAudioEncoding {
                codec: crate::SendCodec::Lc3,
                channels: channels as u8,
                bitrate_bps: Some(bytes.len() as u32 * 8 * 100 / u32::from(slots)),
            },
            None => crate::ReceivedAudioEncoding {
                codec: crate::SendCodec::Opus,
                // The Opus TOC's stereo bit is independent of the PCM output channels.
                channels: 1 + ((bytes[0] >> 2) & 1),
                bitrate_bps: None,
            },
        }
    }

    pub(super) fn slots(self, bytes: &[u8]) -> Option<u8> {
        if !self.is_linear() && (bytes.is_empty() || bytes.len() > if self == Self::Opus {super::MAX_OPUS} else {MAX_PACKET}) {
            return None;
        }
        let count = match self {
            Self::Pcm16 => return (bytes.len() == super::linear::MAX_SOURCE).then_some(1),
            Self::Flac => return (bytes.len() == super::linear::MAX_SOURCE || super::linear::is_ldac(bytes) || (bytes.len() < super::linear::MAX_SOURCE && bytes.starts_with(&[0xff,0xf8]))).then_some(1),
            Self::Opus => {
                // SAFETY: the nonempty packet slice covers the declared length.
                let frames = unsafe {
                    libopus_sys::opus_packet_get_nb_samples(
                        bytes.as_ptr(),
                        bytes.len() as i32,
                        crate::SAMPLE_RATE as i32,
                    )
                };
                return match frames {
                    480 => Some(1),
                    960 => Some(2),
                    _ => None,
                };
            }
            Self::Lc3Stereo10 | Self::Lc3Mono10 => 1,
            Self::Lc3Stereo20 | Self::Lc3Mono20 => 2,
        };
        let units = self.channels()? * usize::from(count);
        (bytes.len().is_multiple_of(units)
            && (MIN_LC3_UNIT_BYTES..=400).contains(&(bytes.len() / units)))
        .then_some(count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_zero_format_never_selects_an_audio_decoder() {
        assert_eq!(PrimaryFormat::from_header(0), None);
        assert_eq!(
            PrimaryFormat::from_header(7 << FORMAT_SHIFT),
            Some(PrimaryFormat::Opus)
        );
    }
}
