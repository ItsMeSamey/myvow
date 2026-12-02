use std::io;
use std::sync::atomic::{AtomicU32, Ordering};

use crate::{Session, Shared};

/// The local sending codec. Older peers can still receive LC3.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum SendCodec {
    #[default]
    Lc3,
    Opus,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum SendChannels {
    #[default]
    Auto,
    Mono,
    Stereo,
}

/// Content hint for the Opus encoder.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum OpusSignal {
    #[default]
    Music,
    Voice,
    Auto,
}

/// Local sender settings with independent options for the two codecs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(default))]
pub struct SendCodecPreference {
    pub codec: SendCodec,
    /// Zero selects the adaptive bitrate.
    pub lc3_bitrate_kbps: u16,
    pub lc3_channels: SendChannels,
    /// Zero selects the adaptive bitrate.
    pub opus_bitrate_kbps: u16,
    pub opus_channels: SendChannels,
    pub opus_signal: OpusSignal,
}

pub const SEND_CODEC_BITRATES_KBPS: [u16; 6] = [0, 32, 64, 96, 128, 160];

impl SendCodecPreference {
    /// The requested profile when neither endpoint has saved a choice.
    /// The worker still requires current peer support before sending Opus.
    pub fn preferred_default() -> Self {
        Self {
            codec: SendCodec::Opus,
            ..Self::default()
        }
    }

    pub fn validate(self) -> io::Result<()> {
        if SEND_CODEC_BITRATES_KBPS.contains(&self.lc3_bitrate_kbps)
            && SEND_CODEC_BITRATES_KBPS.contains(&self.opus_bitrate_kbps)
        {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Unsupported sending codec bitrate.",
            ))
        }
    }

    // Publish the codec and its options together to the send worker.
    pub fn pack(self) -> u32 {
        (self.codec as u32)
            | ((self.lc3_channels as u32) << 1)
            | ((self.opus_channels as u32) << 3)
            | (u32::from(self.lc3_bitrate_kbps) << 5)
            | (u32::from(self.opus_bitrate_kbps) << 13)
            | ((self.opus_signal as u32) << 21)
    }

    pub fn from_packed(value: u32) -> io::Result<Self> {
        let preference = Self::unpack(value);
        if preference.pack() != value {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Invalid packed codec profile",
            ));
        }
        preference.validate()?;
        Ok(preference)
    }

    pub(super) fn unpack(value: u32) -> Self {
        Self {
            codec: if value & 1 == 0 {
                SendCodec::Lc3
            } else {
                SendCodec::Opus
            },
            lc3_bitrate_kbps: ((value >> 5) & 0xff) as u16,
            lc3_channels: channels((value >> 1) & 0b11),
            opus_bitrate_kbps: ((value >> 13) & 0xff) as u16,
            opus_channels: channels((value >> 3) & 0b11),
            opus_signal: match (value >> 21) & 0b11 {
                1 => OpusSignal::Voice,
                2 => OpusSignal::Auto,
                _ => OpusSignal::Music,
            },
        }
    }
}

fn channels(index: u32) -> SendChannels {
    match index {
        1 => SendChannels::Mono,
        2 => SendChannels::Stereo,
        _ => SendChannels::Auto,
    }
}

pub(super) struct SendCodecState(AtomicU32);

impl SendCodecState {
    const UNSET: u32 = u32::MAX;

    fn preference(&self) -> Option<SendCodecPreference> {
        let packed = self.0.load(Ordering::Relaxed);
        (packed != Self::UNSET).then(|| SendCodecPreference::unpack(packed))
    }
}

impl Default for SendCodecState {
    fn default() -> Self {
        Self(AtomicU32::new(Self::UNSET))
    }
}

impl Session {
    /// Change only the outgoing encoder. The sender reads the settings at an
    /// encode boundary, including after peer reconnects within this session.
    pub fn set_send_codec_preference(&self, preference: SendCodecPreference) -> io::Result<()> {
        preference.validate()?;
        let packed = preference.pack();
        if self.inner.send_codec.0.swap(packed, Ordering::Relaxed) != packed {
            self.inner.wake_sender();
        }
        Ok(())
    }

    pub fn send_codec_preference(&self) -> SendCodecPreference {
        self.inner.send_codec_preference()
    }
}

impl Shared {
    pub(super) fn send_codec_preference(&self) -> SendCodecPreference {
        self.preferences
            .local_codec_profile()
            .or_else(|| self.send_codec.preference())
            .unwrap_or_else(SendCodecPreference::preferred_default)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preferred_profile_is_opus_with_unmodified_default_options() {
        let preferred = SendCodecPreference::preferred_default();
        assert_eq!(preferred.codec, SendCodec::Opus);
        assert_eq!(
            SendCodecPreference { codec: SendCodec::Lc3, ..preferred },
            SendCodecPreference::default(),
        );
        assert_eq!(SendCodecState::default().preference(), None);
        assert_eq!(
            SendCodecState(AtomicU32::new(0)).preference(),
            Some(SendCodecPreference::default()),
        );
    }

    #[test]
    fn sender_setting_packs_both_codecs_without_overlapping_fields() {
        let preference = SendCodecPreference {
            codec: SendCodec::Opus,
            lc3_bitrate_kbps: 160,
            lc3_channels: SendChannels::Stereo,
            opus_bitrate_kbps: 128,
            opus_channels: SendChannels::Mono,
            opus_signal: OpusSignal::Auto,
        };
        assert_eq!(SendCodecPreference::unpack(preference.pack()), preference);
        assert_eq!(
            SendCodecPreference::unpack(0),
            SendCodecPreference::default()
        );
        assert!(preference.validate().is_ok());
        assert!(SendCodecPreference {
            opus_bitrate_kbps: 256,
            ..preference
        }
        .validate()
        .is_err());
    }
}
