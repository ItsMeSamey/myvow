use super::*;
use crate::SendCodecPreference;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct CodecProfileRegister {
    pub preference: SendCodecPreference,
    pub revision: u64,
    pub writer: u8,
}

impl CodecProfileRegister {
    pub(super) fn validate(self) -> io::Result<()> {
        self.preference.validate()?;
        if self.writer > 1
            || self.revision > AUDIO_PREFERENCE_MAX_REVISION
            || (self.revision == 0 && self != Self::default())
        {
            return Err(invalid("Invalid codec profile revision"));
        }
        Ok(())
    }

    pub(super) fn merged(self, other: Self) -> io::Result<Self> {
        match (self.revision, self.writer).cmp(&(other.revision, other.writer)) {
            std::cmp::Ordering::Equal if self != other => {
                Err(invalid("Conflicting codec profile revision"))
            }
            std::cmp::Ordering::Less => Ok(other),
            _ => Ok(self),
        }
    }
}

impl AudioPreferences {
    pub fn edited_codec_profile(
        mut self,
        sender: u8,
        preference: SendCodecPreference,
        writer: u8,
    ) -> io::Result<Self> {
        self.validate()?;
        preference.validate()?;
        if writer > 1 {
            return Err(invalid("Invalid codec profile writer"));
        }
        let register = self
            .codec_profiles
            .get_mut(usize::from(sender))
            .ok_or_else(|| invalid("Invalid codec profile direction"))?;
        // An explicit selection can match the revision-zero wire value.
        if register.revision == 0 || register.preference != preference {
            let revision = register
                .revision
                .checked_add(1)
                .filter(|value| *value <= AUDIO_PREFERENCE_MAX_REVISION)
                .ok_or_else(|| invalid("Codec profile revision is exhausted"))?;
            *register = CodecProfileRegister {
                preference,
                revision,
                writer,
            };
        }
        Ok(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_zero_codec_profile_is_distinct_from_an_unset_register() {
        let unset = AudioPreferences::default();
        let lc3 = SendCodecPreference::from_packed(0).unwrap();
        let saved = unset.edited_codec_profile(1, lc3, 0).unwrap();

        assert_eq!(saved.codec_profiles[0], unset.codec_profiles[0]);
        assert_eq!(saved.codec_profiles[1].preference.pack(), 0);
        assert_eq!(saved.codec_profiles[1].revision, 1);
        assert_eq!(unset.merged(saved).unwrap(), saved);
        assert_eq!(saved.edited_codec_profile(1, lc3, 0).unwrap(), saved);
    }
}

impl Session {
    pub fn prepare_codec_profile_edit(
        &self,
        sender: u8,
        preference: SendCodecPreference,
    ) -> io::Result<AudioPreferenceSnapshot> {
        self.inner
            .preferences
            .prepare_with(|state, writer| state.edited_codec_profile(sender, preference, writer))
    }
    pub fn peer_supports_linear_codecs(&self) -> bool {
        self.inner.preferences.data.lock().unwrap().linear_peer
    }
    pub fn peer_supports_codec_profiles(&self) -> bool {
        self.inner.preferences.data.lock().unwrap().profile_peer
    }
}
