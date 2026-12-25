//! Durable per-connection preferences on the existing control path.
//! Received/prepared values are staged until the application durably persists
//! and commits the exact snapshot. No persistence happens under these locks.
mod codec_profile;
use crate::{wire::Kind, SendCodecPreference, Session};
pub use codec_profile::CodecProfileRegister;
use std::io;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub const AUDIO_PREFERENCE_MAX_REVISION: u64 = i64::MAX as u64;
pub(crate) const MESSAGE_BYTES: usize = 20;
pub(crate) const PROFILE_MESSAGE_BYTES: usize = MESSAGE_BYTES + 26;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[repr(u8)]
pub enum AudioPreferenceField {
    Quality = 0,
    Protection = 1,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct AudioPreferenceRegister {
    pub value: u8,
    pub revision: u64,
    pub writer: u8,
}
impl Default for AudioPreferenceRegister {
    fn default() -> Self {
        Self {
            value: 100,
            revision: 0,
            writer: 0,
        }
    }
}
impl AudioPreferenceRegister {
    fn validate(self) -> io::Result<()> {
        if self.value > 100
            || self.writer > 1
            || self.revision > AUDIO_PREFERENCE_MAX_REVISION
            || (self.revision == 0 && self != Self::default())
        {
            return Err(invalid("Invalid audio preference register"));
        }
        Ok(())
    }
    fn version(self) -> (u64, u8) {
        (self.revision, self.writer)
    }
    fn merged(self, other: Self) -> io::Result<Self> {
        if self.version() == other.version() && self.value != other.value {
            return Err(invalid("Conflicting audio preference revision"));
        }
        Ok(if other.version() > self.version() {
            other
        } else {
            self
        })
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct AudioPreferences {
    /// Retained in saved and exchanged records. The encoder selects quality automatically.
    pub quality: AudioPreferenceRegister,
    pub protection: AudioPreferenceRegister,
    #[cfg_attr(feature = "serde", serde(default))]
    pub codec_profiles: [CodecProfileRegister; 2],
}
impl AudioPreferences {
    pub fn validate(self) -> io::Result<()> {
        self.quality.validate()?;
        self.codec_profiles[0].validate()?;
        self.codec_profiles[1].validate()?;
        self.protection.validate()
    }
    /// Stable public identity order, independent of host/join role.
    pub fn writer_for_pair(local_id: &str, peer_id: &str) -> io::Result<u8> {
        let local = public_id(local_id)?;
        let peer = public_id(peer_id)?;
        if local == peer {
            return Err(invalid("Audio preference peers must differ"));
        }
        Ok(u8::from(local > peer))
    }
    pub fn merged(self, other: Self) -> io::Result<Self> {
        self.validate()?;
        other.validate()?;
        Ok(Self {
            quality: self.quality.merged(other.quality)?,
            protection: self.protection.merged(other.protection)?,
            codec_profiles: [
                self.codec_profiles[0].merged(other.codec_profiles[0])?,
                self.codec_profiles[1].merged(other.codec_profiles[1])?,
            ],
        })
    }
    /// Pure helper for a saved disconnected connection. Active connections use
    /// Session::prepare_audio_preference_edit to include pending peer edits.
    pub fn edited(self, field: AudioPreferenceField, value: u8, writer: u8) -> io::Result<Self> {
        self.validate()?;
        if value > 100 || writer > 1 {
            return Err(invalid("Invalid audio preference edit"));
        }
        let mut next = self;
        let register = match field {
            AudioPreferenceField::Quality => &mut next.quality,
            AudioPreferenceField::Protection => &mut next.protection,
        };
        if register.value == value {
            return Ok(next);
        }
        let revision = register
            .revision
            .checked_add(1)
            .filter(|revision| *revision <= AUDIO_PREFERENCE_MAX_REVISION)
            .ok_or_else(|| invalid("Audio preference revision is exhausted"))?;
        *register = AudioPreferenceRegister {
            value,
            revision,
            writer,
        };
        Ok(next)
    }
    fn covers(self, other: Self) -> bool {
        self.merged(other).is_ok_and(|merged| merged == self)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct AudioPreferenceSnapshot {
    /// Positive signed-64-bit-compatible local scope; never persisted or sent.
    pub context: u64,
    pub preferences: AudioPreferences,
}
/// Requested strength, not a loss probability. Higher values retain more
/// earned receive reserve and more of the existing sender repair budget.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioProtectionPreference(u8);
impl AudioProtectionPreference {
    pub fn strength(self) -> u8 {
        self.0
    }
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioPolicyRequest {
    pub protection: AudioProtectionPreference,
}

impl Session {
    /// Configure once from the last accepted store value, never an unsaved UI
    /// preview. If backing storage is unknown or has an in-flight write, pass
    /// false atomically: audio retains this accepted policy, but no preference
    /// announcement or acknowledgement is permitted until a confirmed commit.
    /// An exact original-argument repeat never restores older state.
    pub fn configure_audio_preferences(
        &self,
        local_id: &str,
        peer_id: &str,
        persisted: AudioPreferences,
        storage_confirmed: bool,
    ) -> io::Result<AudioPreferenceSnapshot> {
        let snapshot = self.inner.preferences.configure(
            local_id,
            peer_id,
            persisted,
            storage_confirmed,
            Instant::now(),
        )?;
        self.inner.wake_sender();
        Ok(snapshot)
    }
    /// Staged candidate, not an assertion of durable storage.
    pub fn audio_preference_snapshot(&self) -> Option<AudioPreferenceSnapshot> {
        self.inner.preferences.snapshot()
    }
    pub fn prepare_audio_preference_edit(
        &self,
        field: AudioPreferenceField,
        value: u8,
    ) -> io::Result<AudioPreferenceSnapshot> {
        self.inner.preferences.prepare(field, value)
    }
    /// Repeatable until committed; there is no delivery timer.
    pub fn pending_audio_preferences(&self) -> Option<AudioPreferenceSnapshot> {
        self.inner.preferences.pending()
    }
    /// Call after durable persistence succeeds on the serialized settings owner,
    /// while this is still its CURRENT confirmed accepted store. Process that
    /// completion before dispatching another write: a historical success cannot
    /// confirm storage made unknown by a later operation in the same context.
    /// The ticket must be the reservation captured for this storage operation.
    /// No persistence, UI wait or audio reset occurs inside this operation.
    pub fn commit_audio_preferences(
        &self,
        persisted: AudioPreferenceSnapshot,
        storage_ticket: u64,
    ) -> io::Result<()> {
        self.inner
            .preferences
            .commit(persisted, storage_ticket, Instant::now())?;
        self.inner.wake_sender();
        Ok(())
    }
    /// Reconcile the CURRENT accepted per-peer store with this session's staged
    /// candidate after an offline write or session replacement. The caller must
    /// recheck the current peer and context and read the accepted store; an old
    /// completion payload is not a fresh store read. This stages only. If the
    /// result differs from that durable tuple, persist the merged result before
    /// committing it. No audio policy or acknowledgement changes here.
    pub fn stage_saved_audio_preferences(
        &self,
        context: u64,
        persisted: AudioPreferences,
    ) -> io::Result<AudioPreferenceSnapshot> {
        self.inner.preferences.stage_saved(context, persisted)
    }
    /// Suspend preference announcements and acknowledgements BEFORE dispatching
    /// a write that can leave backing storage unconfirmed. Returns its positive
    /// operation ticket; later reservations invalidate older completions. Audio
    /// keeps its last accepted policy. A no-write adoption still requires a fresh
    /// confirmed-store observation before committing the returned ticket.
    pub fn mark_audio_preference_storage_unconfirmed(&self, context: u64) -> io::Result<u64> {
        self.inner.preferences.mark_storage_unconfirmed(context)
    }
    /// Lock-free last accepted policy; does not assert current storage health.
    pub fn audio_policy_request(&self) -> AudioPolicyRequest {
        self.inner.preferences.policy()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct RepeatPolicySnapshot {
    context: u64,
    revision: u64,
    pub(crate) codec: Option<SendCodecPreference>,
    pub(crate) protection: u8,
}

pub(crate) struct PreferenceState {
    data: Mutex<Data>,
    protection: AtomicU8,
    codec: AtomicU32,
    repeat_revision: AtomicU64,
}
impl Default for PreferenceState {
    fn default() -> Self {
        Self {
            data: Mutex::new(Data::default()),
            codec: AtomicU32::new(u32::MAX),
            repeat_revision: AtomicU64::new(0),
            protection: AtomicU8::new(AudioPreferences::default().protection.value),
        }
    }
}
#[derive(Clone, Copy, Eq, PartialEq)]
struct Configuration {
    local: [u8; 32],
    peer: [u8; 32],
    writer: u8,
    initial: AudioPreferences,
    initial_storage_confirmed: bool,
}
struct Data {
    context: u64,
    exhausted: bool,
    configuration: Option<Configuration>,
    epoch: Option<[u8; 16]>,
    connected: bool,
    profile_peer: bool,
    linear_peer: bool,
    committed: AudioPreferences,
    storage_confirmed: bool,
    storage_serial: u64,
    staged: AudioPreferences,
    last_received: Option<AudioPreferences>,
    ack: Option<Ack>,
    outbound: Option<Outbound>,
}
impl Default for Data {
    fn default() -> Self {
        Self {
            context: 1,
            exhausted: false,
            configuration: None,
            epoch: None,
            connected: false,
            profile_peer: false,
            linear_peer: false,
            committed: AudioPreferences::default(),
            storage_confirmed: false,
            storage_serial: 0,
            staged: AudioPreferences::default(),
            last_received: None,
            ack: None,
            outbound: None,
        }
    }
}
struct Ack {
    preferences: AudioPreferences,
    due: bool,
}
struct Outbound {
    preferences: AudioPreferences,
    retry_at: Instant,
    attempts: u8,
}
#[derive(Clone, Copy)]
struct Prepared {
    kind: Kind,
    preferences: AudioPreferences,
    context: u64,
}
impl Data {
    // Keep unsupported registers unset on the wire. Substituting a different
    // codec at the same revision would create an unmergeable conflict later.
    fn for_peer(&self, mut preferences: AudioPreferences) -> AudioPreferences {
        for profile in &mut preferences.codec_profiles {
            if !self.profile_peer
                || (!self.linear_peer && matches!(
                    profile.preference.codec,
                    crate::SendCodec::Pcm16 | crate::SendCodec::Flac | crate::SendCodec::Ldac
                ))
            {
                *profile = CodecProfileRegister::default();
            }
        }
        preferences
    }

    fn snapshot(&self) -> Option<AudioPreferenceSnapshot> {
        (self.configuration.is_some() && !self.exhausted).then_some(AudioPreferenceSnapshot {
            context: self.context,
            preferences: self.staged,
        })
    }
    fn advance_context(&mut self) -> bool {
        match self
            .context
            .checked_add(1)
            .filter(|next| *next <= AUDIO_PREFERENCE_MAX_REVISION)
        {
            Some(next) => {
                self.context = next;
                true
            }
            None => {
                self.exhausted = true;
                self.connected = false;
                self.ack = None;
                self.outbound = None;
                false
            }
        }
    }
    fn announce(&mut self, now: Instant) {
        self.outbound = (self.connected
            && self.storage_confirmed
            && self.configuration.is_some()
            && !self.exhausted)
            .then_some(Outbound {
                preferences: self.committed,
                retry_at: now,
                attempts: 0,
            });
    }
    fn acknowledge_covered(&mut self) -> bool {
        if self.connected && self.storage_confirmed {
            if let Some(preferences) = self
                .last_received
                .filter(|state| self.committed.covers(*state))
            {
                self.ack = Some(Ack {
                    preferences,
                    due: true,
                });
                return true;
            }
        }
        false
    }
}
impl PreferenceState {
    /// Optional work never waits for persistence/commit. The existing data
    /// lock makes revision and committed values coherent, including ABA edits.
    pub(crate) fn repeat_snapshot(&self) -> Option<RepeatPolicySnapshot> {
        let data = self.data.try_lock().ok()?;
        let revision = self.repeat_revision.load(Ordering::Acquire);
        if data.exhausted || revision == u64::MAX { return None; }
        let codec = data.configuration.and_then(|config| {
            let profile = data.committed.codec_profiles[usize::from(config.writer)];
            (profile.revision != 0).then_some(profile.preference)
        });
        Some(RepeatPolicySnapshot { context: data.context, revision, codec,
            protection: data.committed.protection.value })
    }
    fn publish(&self, data: &Data) {
        self.protection
            .store(data.committed.protection.value, Ordering::Release);
        let profile =
            data.committed.codec_profiles[usize::from(data.configuration.unwrap().writer)];
        self.codec.store(
            if profile.revision == 0 {
                u32::MAX
            } else {
                profile.preference.pack()
            },
            Ordering::Release,
        );
        // publish is serialized by data; exhaustion disables optional proofs.
        let _ = self.repeat_revision.fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_add(1));
    }
    pub(super) fn local_codec_profile(&self) -> Option<SendCodecPreference> {
        let value = self.codec.load(Ordering::Acquire);
        (value != u32::MAX).then(|| SendCodecPreference::unpack(value))
    }
    pub(super) fn advertise_linear_profiles(&self, epoch: [u8; 16], now: Instant) -> bool {
        let mut data = self.data.lock().unwrap();
        if data.connected && data.epoch == Some(epoch) && !data.linear_peer {
            data.linear_peer = true;
            data.announce(now);
            return true;
        }
        false
    }
    pub(super) fn advertise_profiles(&self, epoch: [u8; 16], now: Instant) -> bool {
        let mut data = self.data.lock().unwrap();
        if data.connected && data.epoch == Some(epoch) && !data.profile_peer {
            data.profile_peer = true;
            data.announce(now);
            return true;
        }
        false
    }
    fn configure(
        &self,
        local_id: &str,
        peer_id: &str,
        persisted: AudioPreferences,
        storage_confirmed: bool,
        now: Instant,
    ) -> io::Result<AudioPreferenceSnapshot> {
        persisted.validate()?;
        let configuration = Configuration {
            local: public_id(local_id)?,
            peer: public_id(peer_id)?,
            writer: AudioPreferences::writer_for_pair(local_id, peer_id)?,
            initial: persisted,
            initial_storage_confirmed: storage_confirmed,
        };
        let mut data = self.data.lock().unwrap();
        if data.exhausted {
            return Err(invalid("Audio preference context is exhausted"));
        }
        if let Some(previous) = data.configuration {
            if previous != configuration {
                return Err(invalid("Audio preferences are already configured"));
            }
            return Ok(data.snapshot().unwrap());
        }
        data.configuration = Some(configuration);
        data.committed = persisted;
        data.storage_confirmed = storage_confirmed;
        data.staged = persisted;
        self.publish(&data);
        data.announce(now);
        Ok(data.snapshot().unwrap())
    }
    fn snapshot(&self) -> Option<AudioPreferenceSnapshot> {
        self.data.lock().unwrap().snapshot()
    }
    fn pending(&self) -> Option<AudioPreferenceSnapshot> {
        let data = self.data.lock().unwrap();
        (data.staged != data.committed || !data.storage_confirmed)
            .then(|| data.snapshot())
            .flatten()
    }
    fn prepare(
        &self,
        field: AudioPreferenceField,
        value: u8,
    ) -> io::Result<AudioPreferenceSnapshot> {
        self.prepare_with(|state, writer| state.edited(field, value, writer))
    }
    fn prepare_with(
        &self,
        edit: impl FnOnce(AudioPreferences, u8) -> io::Result<AudioPreferences>,
    ) -> io::Result<AudioPreferenceSnapshot> {
        let mut data = self.data.lock().unwrap();
        let configuration = data
            .configuration
            .filter(|_| !data.exhausted)
            .ok_or_else(|| invalid("Audio preferences are not configured"))?;
        data.staged = edit(data.staged, configuration.writer)?;
        Ok(data.snapshot().unwrap())
    }
    fn stage_saved(
        &self,
        context: u64,
        persisted: AudioPreferences,
    ) -> io::Result<AudioPreferenceSnapshot> {
        persisted.validate()?;
        let mut data = self.data.lock().unwrap();
        if data.configuration.is_none() || data.exhausted || context != data.context {
            return Err(invalid(
                "Saved audio preference adoption is no longer current",
            ));
        }
        data.staged = data.staged.merged(persisted)?;
        Ok(data.snapshot().unwrap())
    }
    fn mark_storage_unconfirmed(&self, context: u64) -> io::Result<u64> {
        let mut data = self.data.lock().unwrap();
        if data.configuration.is_none() || data.exhausted || context != data.context {
            return Err(invalid(
                "Audio preference storage owner is no longer current",
            ));
        }
        data.storage_confirmed = false;
        data.ack = None;
        data.outbound = None;
        let Some(serial) = data
            .storage_serial
            .checked_add(1)
            .filter(|serial| *serial <= AUDIO_PREFERENCE_MAX_REVISION)
        else {
            data.exhausted = true;
            return Err(invalid("Audio preference storage ticket is exhausted"));
        };
        data.storage_serial = serial;
        Ok(serial)
    }
    fn commit(
        &self,
        persisted: AudioPreferenceSnapshot,
        storage_ticket: u64,
        now: Instant,
    ) -> io::Result<()> {
        persisted.preferences.validate()?;
        let mut data = self.data.lock().unwrap();
        if data.configuration.is_none()
            || data.exhausted
            || persisted.context != data.context
            || storage_ticket == 0
            || storage_ticket != data.storage_serial
        {
            return Err(invalid(
                "Audio preference storage completion is no longer current",
            ));
        }
        if data.storage_confirmed {
            return if persisted.preferences == data.committed {
                Ok(())
            } else {
                Err(invalid(
                    "Audio preference storage ticket was already completed",
                ))
            };
        }
        if !persisted.preferences.covers(data.committed)
            || !data.staged.covers(persisted.preferences)
        {
            return Err(invalid(
                "Audio preference storage completion is outside its staged versions",
            ));
        }
        let changed = data.committed != persisted.preferences || !data.storage_confirmed;
        data.committed = persisted.preferences;
        data.storage_confirmed = true;
        self.publish(&data);
        if changed {
            data.announce(now);
        }
        data.acknowledge_covered();
        Ok(())
    }
    pub(crate) fn policy(&self) -> AudioPolicyRequest {
        AudioPolicyRequest {
            protection: AudioProtectionPreference(self.protection.load(Ordering::Acquire)),
        }
    }
    pub(crate) fn bind_peer(&self, epoch: Option<[u8; 16]>) {
        let mut data = self.data.lock().unwrap();
        if data.exhausted {
            return;
        }
        let changed = data.connected != epoch.is_some()
            || epoch.is_some_and(|epoch| Some(epoch) != data.epoch);
        if !changed {
            return;
        }
        if !data.advance_context() {
            return;
        }
        data.profile_peer = false;
        data.linear_peer = false;
        data.connected = epoch.is_some();
        if epoch.is_some() {
            data.epoch = epoch;
        }
        data.last_received = None;
        data.ack = None;
        data.announce(Instant::now());
    }
    pub(crate) fn receive(&self, epoch: [u8; 16], kind: Kind, body: &[u8], _now: Instant) -> bool {
        let Some(preferences) = decode(body) else {
            return false;
        };
        let mut data = self.data.lock().unwrap();
        if !data.connected
            || data.exhausted
            || data.epoch != Some(epoch)
            || data.configuration.is_none()
        {
            return false;
        }
        match kind {
            Kind::AudioPreferences => {
                // A profile may race the first capability ping after rebinding.
                // Wait for the retransmission rather than persisting a codec
                // an earlier epoch supported on behalf of this endpoint.
                if !data.linear_peer && preferences.codec_profiles.iter().any(|profile| {
                    matches!(profile.preference.codec, crate::SendCodec::Pcm16 | crate::SendCodec::Flac | crate::SendCodec::Ldac)
                }) {
                    return false;
                }
                let Ok(staged) = data.staged.merged(preferences) else {
                    return false;
                };
                data.staged = staged;
                data.last_received = Some(preferences);
                data.acknowledge_covered()
            }
            Kind::AudioPreferencesAck => {
                if data.outbound.as_ref().is_some_and(|outbound| {
                    data.for_peer(outbound.preferences) == preferences
                        && (body.len() == PROFILE_MESSAGE_BYTES || !data.profile_peer)
                }) {
                    data.outbound = None;
                }
                false
            }
            _ => false,
        }
    }
    pub(crate) fn transmit(
        &self,
        epoch: [u8; 16],
        now: Instant,
        mut send: impl FnMut(Kind, &[u8]) -> bool,
    ) {
        let mut prepared = [None, None];
        {
            let mut data = self.data.lock().unwrap();
            if !data.connected
                || !data.storage_confirmed
                || data.exhausted
                || data.epoch != Some(epoch)
                || data.configuration.is_none()
            {
                return;
            }
            let context = data.context;
            if let Some(ack) = &mut data.ack {
                if ack.due {
                    prepared[0] = Some(Prepared {
                        kind: Kind::AudioPreferencesAck,
                        preferences: ack.preferences,
                        context,
                    });
                    ack.due = false;
                }
            }
            if let Some(outbound) = &mut data.outbound {
                if now >= outbound.retry_at {
                    prepared[1] = Some(Prepared {
                        kind: Kind::AudioPreferences,
                        preferences: outbound.preferences,
                        context,
                    });
                    let delay = (20_u64 << outbound.attempts.min(4)).min(250);
                    outbound.attempts = outbound.attempts.saturating_add(1);
                    outbound.retry_at = now + Duration::from_millis(delay);
                }
            }
        }
        for prepared in prepared.into_iter().flatten() {
            let (current, extended, preferences) = {
                let data = self.data.lock().unwrap();
                let current = data.connected
                    && data.storage_confirmed
                    && !data.exhausted
                    && data.epoch == Some(epoch)
                    && data.context == prepared.context
                    && match prepared.kind {
                        Kind::AudioPreferences => data
                            .outbound
                            .as_ref()
                            .is_some_and(|outbound| outbound.preferences == prepared.preferences),
                        Kind::AudioPreferencesAck => {
                            data.ack
                                .as_ref()
                                .is_some_and(|ack| ack.preferences == prepared.preferences)
                                && data.committed.covers(prepared.preferences)
                        }
                        _ => false,
                    };
                (current, data.profile_peer, data.for_peer(prepared.preferences))
            };
            if current {
                let bytes = encode(preferences);
                send(
                    prepared.kind,
                    if extended {
                        &bytes
                    } else {
                        &bytes[..MESSAGE_BYTES]
                    },
                );
            }
        }
    }
    pub(crate) fn wait_time(&self, now: Instant) -> Duration {
        Self::wait_time_for(&self.data.lock().unwrap(), now)
    }
    pub(crate) fn try_wait_time(&self, now: Instant) -> Option<Duration> {
        let data = self.data.try_lock().ok()?;
        Some(Self::wait_time_for(&data, now))
    }
    fn wait_time_for(data: &Data, now: Instant) -> Duration {
        if !data.connected
            || !data.storage_confirmed
            || data.exhausted
            || data.configuration.is_none()
        {
            return Duration::MAX;
        }
        if data.ack.as_ref().is_some_and(|ack| ack.due) {
            return Duration::ZERO;
        }
        data.outbound.as_ref().map_or(Duration::MAX, |outbound| {
            outbound.retry_at.saturating_duration_since(now)
        })
    }
}
fn encode(preferences: AudioPreferences) -> [u8; PROFILE_MESSAGE_BYTES] {
    let mut bytes = [0; PROFILE_MESSAGE_BYTES];
    for (chunk, register) in bytes
        .chunks_exact_mut(10)
        .zip([preferences.quality, preferences.protection])
    {
        chunk[..8].copy_from_slice(&register.revision.to_le_bytes());
        chunk[8] = register.value;
        chunk[9] = register.writer;
    }
    for (chunk, profile) in bytes[MESSAGE_BYTES..]
        .chunks_exact_mut(13)
        .zip(preferences.codec_profiles)
    {
        chunk[..8].copy_from_slice(&profile.revision.to_le_bytes());
        chunk[8] = profile.writer;
        chunk[9..].copy_from_slice(&profile.preference.pack().to_le_bytes());
    }
    bytes
}
fn decode(bytes: &[u8]) -> Option<AudioPreferences> {
    if !matches!(bytes.len(), MESSAGE_BYTES | PROFILE_MESSAGE_BYTES) {
        return None;
    }
    let mut codec_profiles = [CodecProfileRegister::default(); 2];
    for (profile, chunk) in codec_profiles
        .iter_mut()
        .zip(bytes[MESSAGE_BYTES..].chunks_exact(13))
    {
        *profile = CodecProfileRegister {
            revision: u64::from_le_bytes(chunk[..8].try_into().ok()?),
            writer: chunk[8],
            preference: SendCodecPreference::from_packed(u32::from_le_bytes(
                chunk[9..].try_into().ok()?,
            ))
            .ok()?,
        };
    }
    let register = |offset| {
        Some(AudioPreferenceRegister {
            revision: u64::from_le_bytes(bytes[offset..offset + 8].try_into().ok()?),
            value: bytes[offset + 8],
            writer: bytes[offset + 9],
        })
    };
    let preferences = AudioPreferences {
        codec_profiles,
        quality: register(0)?,
        protection: register(10)?,
    };
    preferences.validate().ok()?;
    Some(preferences)
}
fn public_id(id: &str) -> io::Result<[u8; 32]> {
    if id.len() != 64
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(invalid(
            "Audio preference device identifier is not canonical",
        ));
    }
    let mut bytes = [0; 32];
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&id[index * 2..index * 2 + 2], 16)
            .map_err(|_| invalid("Invalid audio preference device identifier"))?;
    }
    Ok(bytes)
}
fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}
#[cfg(test)]
mod tests;
