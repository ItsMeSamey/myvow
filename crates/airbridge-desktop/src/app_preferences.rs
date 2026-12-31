//! The daemon-side preference store and current-session handoff.
use super::*;
use crate::audio_preference_store::{PreferenceStore, StoreStatus};
use std::{collections::BTreeSet, sync::Weak};

#[cfg(test)]
#[path = "app_preferences_tests.rs"]
mod tests;

#[derive(Default)]
pub(super) struct PeerPreferences {
    store: PreferenceStore<AudioPreferences>,
    load_error: Option<String>,
    local_id: Option<String>,
    owners: BTreeMap<String, u64>,
    suppressed: BTreeSet<String>,
    touched: BTreeSet<String>,
    native_save: Option<NativePreferenceSave>,
    storage_gate: Option<NativeStorageGate>,
    last_edit_peer: Option<Peer>,
    cleanup_peer: Option<Peer>,
    maintenance_retry: Option<(u64, u8)>,
    reported_error: Option<(String, String)>,
}

struct NativePreferenceSave {
    peer_id: String,
    peer_owner: u64,
    session_id: String,
    owner: Weak<Session>,
    snapshot: AudioPreferenceSnapshot,
    generation: u64,
}

struct NativeStorageGate {
    owner: Weak<Session>,
    context: u64,
    ticket: u64,
}

impl NativeStorageGate {
    fn owns(&self, session: &Arc<Session>, context: u64) -> bool {
        self.context == context && self.owner.ptr_eq(&Arc::downgrade(session))
    }
}

impl NativePreferenceSave {
    fn owns(&self, live: &AudioLink, peer_owner: u64, current: AudioPreferenceSnapshot) -> bool {
        self.peer_owner == peer_owner
            && live.view.session_id == self.session_id
            && live
                .view
                .peer
                .as_ref()
                .is_some_and(|peer| peer.id == self.peer_id)
            && self.owner.ptr_eq(&Arc::downgrade(&live.session))
            && current.context == self.snapshot.context
    }
}

fn public_device_id(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn next_peer_owner() -> io::Result<u64> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let now = airbridge_core::monotonic_ns().max(1);
    NEXT.fetch_update(Ordering::AcqRel, Ordering::Acquire, |old| {
        old.checked_add(1).map(|next| next.max(now))
    })
    .map(|old| old.saturating_add(1).max(now))
    .map_err(|_| io::Error::other("Audio preference ownership is exhausted."))
}

impl PeerPreferences {
    pub(super) fn idle_poll_required(&self) -> bool {
        self.store.status() == StoreStatus::Pending
            || self.native_save.is_some()
            || self.storage_gate.is_some()
            || self.maintenance_retry_ready().is_some()
    }

    fn maintenance_retry_ready(&self) -> Option<(u64, u8)> {
        let (generation, remaining) = self.maintenance_retry?;
        if self.load_error.is_some() || remaining == 0
            || self.store.status() != StoreStatus::Failed
            || generation != self.store.desired_generation()
        {
            return None;
        }
        self.store.desired().iter().all(|(id, desired)| {
            self.store.persisted().get(id)
                .map_or(*desired == AudioPreferences::default(), |saved| saved == desired)
        }).then_some((generation, remaining))
    }

    #[cfg(test)]
    pub(super) fn set_test_local_id(&mut self, local_id: &str) {
        self.local_id = Some(local_id.to_owned());
    }

    pub(super) fn load(path: PathBuf) -> Self {
        match PreferenceStore::<AudioPreferences>::load(path).and_then(|store| {
            for (peer_id, preferences) in store.persisted() {
                if !public_device_id(peer_id) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "Invalid saved device identity.",
                    ));
                }
                preferences.validate()?;
            }
            Ok(store)
        }) {
            Ok(store) => Self {
                store,
                ..Self::default()
            },
            Err(error) => Self {
                load_error: Some(error.to_string()),
                ..Self::default()
            },
        }
    }

    fn desired(&self, peer_id: &str) -> AudioPreferences {
        if self.suppressed.contains(peer_id) {
            return AudioPreferences::default();
        }
        self.store
            .desired()
            .get(peer_id)
            .copied()
            .unwrap_or_default()
    }

    fn accepted(&self, peer_id: &str) -> AudioPreferences {
        if self.suppressed.contains(peer_id) {
            return AudioPreferences::default();
        }
        self.store
            .persisted()
            .get(peer_id)
            .copied()
            .unwrap_or_default()
    }

    fn ensure_writable(&self, peer_id: &str) -> io::Result<()> {
        if let Some(error) = &self.load_error {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Could not read this device's audio preferences. {error}"),
            ));
        }
        if self.suppressed.contains(peer_id) {
            return Err(io::Error::other("The previous audio preferences are still being removed. Retry after the save finishes."));
        }
        Ok(())
    }
}

impl Engine {
    fn preference_peer(&self, peer_id: &str, owner: u64) -> io::Result<Peer> {
        if owner == 0 || self.preferences.owners.get(peer_id) != Some(&owner) {
            return Err(stale_action(
                "That device's audio controls are no longer current.",
            ));
        }
        self.state
            .saved_device(peer_id)
            .cloned()
            .ok_or_else(|| stale_action("That saved device is no longer available."))
    }

    pub(super) fn set_peer_audio_preference(
        &mut self,
        peer_id: &str,
        owner: u64,
        field: AudioPreferenceField,
        value: u8,
    ) -> io::Result<()> {
        let peer = self.preference_peer(peer_id, owner)?;
        self.preferences.ensure_writable(peer_id)?;
        let local_id = self
            .preferences
            .local_id
            .as_deref()
            .or_else(|| self.discovery.as_ref().map(Discovery::local_id))
            .ok_or_else(|| stale_action("VOW's device identity is unavailable."))?;
        let writer = AudioPreferences::writer_for_pair(local_id, peer_id)?;
        let desired = self.preferences.desired(peer_id);
        let active = self.live.as_ref().filter(|live| {
            self.desired_peer(peer_id)
                && live
                    .view
                    .peer
                    .as_ref()
                    .is_some_and(|peer| peer.id == peer_id)
        });
        let native = active.and_then(|live| live.session.audio_preference_snapshot());
        let base = match native {
            Some(snapshot) => desired.merged(snapshot.preferences)?,
            None => desired,
        };
        let next = if let (Some(live), Some(snapshot)) = (active, native) {
            if snapshot.preferences == base {
                live.session
                    .prepare_audio_preference_edit(field, value)?
                    .preferences
            } else {
                // A saved-device edit may still be in flight when the Session starts.
                // Reserve against the newer daemon-owned candidate in that case.
                base.edited(field, value, writer)?
            }
        } else {
            base.edited(field, value, writer)?
        };
        self.stage_peer_preferences(&peer, next)?;
        self.clear_preference_error(peer_id);
        Ok(())
    }

    pub(super) fn set_peer_codec_profile(
        &mut self,
        peer_id: &str,
        owner: u64,
        incoming: bool,
        preference: SendCodecPreference,
    ) -> io::Result<()> {
        let peer = self.preference_peer(peer_id, owner)?;
        self.preferences.ensure_writable(peer_id)?;
        let local_id = self
            .preferences
            .local_id
            .as_deref()
            .or_else(|| self.discovery.as_ref().map(Discovery::local_id))
            .ok_or_else(|| stale_action("VOW's device identity is unavailable."))?;
        let writer = AudioPreferences::writer_for_pair(local_id, peer_id)?;
        preference.validate()?;
        let sender = if incoming { 1 - writer } else { writer };
        let desired = self.preferences.desired(peer_id);
        let active = self.live.as_ref().filter(|live| {
            self.desired_peer(peer_id)
                && live
                    .view
                    .peer
                    .as_ref()
                    .is_some_and(|peer| peer.id == peer_id)
        });
        let native = active.and_then(|live| live.session.audio_preference_snapshot());
        let base = match native {
            Some(snapshot) => desired.merged(snapshot.preferences)?,
            None => desired,
        };
        let next = if let (Some(live), Some(snapshot)) = (active, native) {
            if snapshot.preferences == base {
                live.session
                    .prepare_codec_profile_edit(sender, preference)?
                    .preferences
            } else {
                // A saved-device edit may still be in flight when the Session starts.
                // Reserve against the newer daemon-owned candidate in that case.
                base.edited_codec_profile(sender, preference, writer)?
            }
        } else {
            base.edited_codec_profile(sender, preference, writer)?
        };
        self.stage_peer_preferences(&peer, next)?;
        self.clear_preference_error(peer_id);
        Ok(())
    }

    pub(super) fn retry_peer_audio_preferences(
        &mut self,
        peer_id: &str,
        owner: u64,
    ) -> io::Result<()> {
        let peer = self.preference_peer(peer_id, owner)?;
        if let Some(error) = &self.preferences.load_error {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Could not read this device's audio preferences. {error}"),
            ));
        }
        self.preferences.last_edit_peer = Some(peer);
        self.preferences.touched.insert(peer_id.to_owned());
        self.preferences.store.retry();
        self.clear_preference_error(peer_id);
        Ok(())
    }

    pub(super) fn configure_peer_preferences(
        &mut self,
        session: &Arc<Session>,
        peer: &Peer,
    ) -> io::Result<()> {
        let local_id = self
            .preferences
            .local_id
            .as_deref()
            .or_else(|| self.discovery.as_ref().map(Discovery::local_id))
            .ok_or_else(|| stale_action("VOW's device identity is unavailable."))?;
        let local_id = local_id.to_owned();
        let writer = AudioPreferences::writer_for_pair(&local_id, &peer.id)?;
        let legacy = self.peer_directions.get(&peer.id).send_codec_preference;
        let desired = self.preferences.desired(&peer.id);
        if let Some(legacy) = legacy {
            if self.state.saved_device(&peer.id).is_some()
                && desired.codec_profiles[usize::from(writer)].revision == 0
                && self.preferences.ensure_writable(&peer.id).is_ok()
            {
                let migration = desired
                    .edited_codec_profile(writer, legacy, writer)
                    .and_then(|migrated| self.stage_peer_preferences(peer, migrated));
                if let Err(error) = migration {
                    self.preference_error(Some(peer.clone()), &error);
                }
            }
        }
        let mut migrated = self.preferences.desired(&peer.id);
        let before = migrated;
        for sender in 0..2 {
            let mut profile = migrated.codec_profiles[sender].preference;
            if profile.codec == airbridge_core::SendCodec::Pcm16 {
                profile.codec = airbridge_core::SendCodec::Flac;
                migrated = migrated.edited_codec_profile(sender as u8, profile, writer)?;
            }
        }
        if before != migrated && self.preferences.ensure_writable(&peer.id).is_ok() {
            if let Err(error) = self.stage_peer_preferences(peer, migrated) {
                self.preference_error(Some(peer.clone()), &error);
            }
        }
        let (accepted, confirmed) = self.accepted_preferences_for_session(peer);
        session.configure_audio_preferences(&local_id, &peer.id, accepted, confirmed)?;
        self.preferences.native_save = None;
        self.preferences.storage_gate = None;
        Ok(())
    }

    fn accepted_preferences_for_session(&self, peer: &Peer) -> (AudioPreferences, bool) {
        let accepted = if self.state.saved_device(&peer.id).is_some() {
            self.preferences.accepted(&peer.id)
        } else {
            AudioPreferences::default()
        };
        let confirmed = self.preferences.load_error.is_none()
            && self.preferences.store.peer_backing_confirmed(&peer.id)
            && self.preferences.store.desired().get(&peer.id)
                == self.preferences.store.persisted().get(&peer.id)
            && self.preferences.store.persisted().contains_key(&peer.id)
            && self.state.saved_device(&peer.id).is_some()
            && !self.preferences.suppressed.contains(&peer.id);
        (accepted, confirmed)
    }

    fn preference_error(&mut self, peer: Option<Peer>, error: &io::Error) {
        let Some(peer) = peer else {
            return;
        };
        let message = format!("Could not save this device's audio preferences. {error}");
        let key = (peer.id.clone(), message.clone());
        if self.preferences.reported_error.as_ref() != Some(&key) {
            self.preferences.reported_error = Some(key);
            self.set_peer_notice(Some(peer), Notice::Error(message));
        }
    }

    fn clear_preference_error(&mut self, peer_id: &str) {
        let Some((owner, message)) = self.preferences.reported_error.as_ref() else {
            return;
        };
        if owner != peer_id {
            return;
        }
        let owned_notice = self.state.peer_notice.as_ref().is_some_and(|notice| {
            notice.peer.id == peer_id && notice.message == Notice::Error(message.clone())
        });
        self.preferences.reported_error = None;
        if owned_notice {
            self.clear_peer_notice(peer_id);
        }
    }

    fn preference_save_owner(&self, failed: &BTreeMap<String, AudioPreferences>) -> Option<Peer> {
        let affected =
            |peer: &Peer| self.preferences.store.persisted().get(&peer.id) != failed.get(&peer.id);
        self.preferences
            .last_edit_peer
            .clone()
            .filter(affected)
            .or_else(|| {
                self.state
                    .known_peers
                    .iter()
                    .find(|peer| self.preferences.touched.contains(&peer.id) && affected(peer))
                    .cloned()
            })
            .or_else(|| self.preferences.cleanup_peer.clone().filter(affected))
    }

    pub(super) fn poll_audio_preferences(&mut self) -> bool {
        let mut changed = false;
        if let Some(completion) = self.preferences.store.poll() {
            changed = true;
            if let Err(error) = &completion.result {
                self.preference_error(self.preference_save_owner(&completion.values), error);
            }
        }
        let store = &self.preferences.store;
        self.preferences.suppressed.retain(|peer_id| {
            !store.peer_backing_confirmed(peer_id)
                || store.desired().contains_key(peer_id)
                || store.persisted().contains_key(peer_id)
        });
        self.preferences.touched.retain(|peer_id| {
            !store.peer_backing_confirmed(peer_id)
                || store.desired().get(peer_id) != store.persisted().get(peer_id)
        });
        if store.backing_confirmed() {
            self.preferences.maintenance_retry = None;
            self.preferences.cleanup_peer = None;
        }
        if let Some((peer_id, _)) = self.preferences.reported_error.clone() {
            if !self.preferences.touched.contains(&peer_id) {
                self.clear_preference_error(&peer_id);
            }
        }
        if self.preferences.load_error.is_some() {
            return changed;
        }
        changed |= self.retry_preference_maintenance();
        match self.synchronize_live_preferences() {
            Ok(progress) => changed | progress,
            Err(error) => {
                let peer = self.live.as_ref().and_then(|live| live.view.peer.clone());
                self.preference_error(peer, &error);
                changed
            }
        }
    }

    fn retry_preference_maintenance(&mut self) -> bool {
        let Some((generation, remaining)) = self.preferences.maintenance_retry_ready() else {
            return false;
        };
        // Bound retries across existing daemon turns; never retry on a worker
        // callback, spin a failing save, or attribute cleanup to another peer.
        self.preferences.maintenance_retry = Some((generation, remaining - 1));
        self.preferences.store.retry();
        true
    }

    fn synchronize_live_preferences(&mut self) -> io::Result<bool> {
        let Some(live) = self.live.as_ref() else {
            self.preferences.storage_gate = None;
            return Ok(self.preferences.native_save.take().is_some());
        };
        let Some(peer) = live
            .view
            .peer
            .as_ref()
            .filter(|peer| {
                self.state.saved_device(&peer.id).is_some()
                    && self.desired_peer(&peer.id)
                    && !self.preferences.suppressed.contains(&peer.id)
            })
            .cloned()
        else {
            return Ok(self.preferences.native_save.take().is_some());
        };
        let Some(peer_owner) = self.preferences.owners.get(&peer.id).copied() else {
            return Ok(false);
        };
        let session = Arc::clone(&live.session);
        let session_id = live.view.session_id.clone();
        let Some(mut current) = session.audio_preference_snapshot() else {
            return Ok(false);
        };
        if self
            .preferences
            .storage_gate
            .as_ref()
            .is_some_and(|gate| !gate.owns(&session, current.context))
        {
            self.preferences.storage_gate = None;
        }
        if self
            .preferences
            .native_save
            .as_ref()
            .is_some_and(|save| !save.owns(live, peer_owner, current))
        {
            self.preferences.native_save = None;
        }
        if self.preferences.store.peer_backing_confirmed(&peer.id) {
            let accepted = self.preferences.accepted(&peer.id);
            if current.preferences.merged(accepted)? != current.preferences {
                current = session.stage_saved_audio_preferences(current.context, accepted)?;
            }
        }
        let Some(pending) = session.pending_audio_preferences() else {
            return Ok(self.preferences.native_save.take().is_some());
        };
        if pending.context != current.context {
            return Ok(false);
        }
        let (merged, generation, changed) =
            self.stage_native_preference_candidate(&peer, pending.preferences)?;
        if merged != pending.preferences {
            // The daemon has a newer local edit; import it only after its write.
            self.preferences.native_save = None;
            return Ok(changed);
        }
        let needs_owner = self.preferences.native_save.as_ref().is_none_or(|save| {
            save.snapshot != pending
                || save.generation != generation
                || save.peer_owner != peer_owner
                || save.session_id != session_id
                || !save.owner.ptr_eq(&Arc::downgrade(&session))
        });
        if needs_owner {
            self.preferences.native_save = Some(NativePreferenceSave {
                peer_id: peer.id.clone(),
                peer_owner,
                session_id,
                owner: Arc::downgrade(&session),
                snapshot: pending,
                generation,
            });
        }
        let durable = self.preferences.store.peer_backing_confirmed(&peer.id)
            && self.preferences.store.persisted().get(&peer.id) == Some(&pending.preferences)
            && self.preferences.store.desired().get(&peer.id) == Some(&pending.preferences);
        if !durable {
            return Ok(changed);
        }
        let Some(live) = self.live.as_ref() else {
            return Ok(changed);
        };
        let Some(fresh) = session.audio_preference_snapshot() else {
            return Ok(changed);
        };
        let Some(save) = self
            .preferences
            .native_save
            .as_ref()
            .filter(|save| save.owns(live, peer_owner, fresh))
        else {
            return Ok(changed);
        };
        if save.snapshot.preferences != self.preferences.accepted(&peer.id) {
            return Ok(changed);
        }
        let snapshot = save.snapshot;
        let ticket = match self
            .preferences
            .storage_gate
            .as_ref()
            .filter(|gate| gate.owns(&session, snapshot.context))
        {
            Some(gate) => gate.ticket,
            None => {
                // A replacement Session adopts the currently confirmed peer map;
                // this is a new operation, never an old receipt with a new owner.
                let ticket = session.mark_audio_preference_storage_unconfirmed(snapshot.context)?;
                self.preferences.storage_gate = Some(NativeStorageGate {
                    owner: Arc::downgrade(&session),
                    context: snapshot.context,
                    ticket,
                });
                ticket
            }
        };
        match session.commit_audio_preferences(snapshot, ticket) {
            Ok(()) => {
                self.preferences.native_save = None;
                self.preferences.storage_gate = None;
                self.clear_preference_error(&peer.id);
                Ok(true)
            }
            Err(_)
                if session
                    .audio_preference_snapshot()
                    .is_some_and(|now| now.context != fresh.context) =>
            {
                self.preferences.native_save = None;
                self.preferences.storage_gate = None;
                Ok(changed)
            }
            Err(error) => Err(error),
        }
    }

    pub(super) fn preference_views(&self) -> BTreeMap<String, PeerPreferenceView> {
        self.state
            .known_peers
            .iter()
            .map(|peer| {
                let desired = self.preferences.desired(&peer.id);
                let persisted = self.preferences.accepted(&peer.id);
                let save_state = if self.preferences.load_error.is_some() {
                    PeerPreferenceSaveState::Unavailable
                } else if self.preferences.touched.contains(&peer.id)
                    || self.preferences.suppressed.contains(&peer.id)
                {
                    match self.preferences.store.status() {
                        StoreStatus::Pending => PeerPreferenceSaveState::Saving,
                        StoreStatus::Failed => PeerPreferenceSaveState::Failed,
                        StoreStatus::Idle if self.preferences.store.backing_confirmed() => {
                            PeerPreferenceSaveState::Saved
                        }
                        StoreStatus::Idle => PeerPreferenceSaveState::Failed,
                    }
                } else {
                    PeerPreferenceSaveState::Saved
                };
                (
                    peer.id.clone(),
                    PeerPreferenceView {
                        local_sender: self
                            .preferences
                            .local_id
                            .as_deref()
                            .or_else(|| self.discovery.as_ref().map(Discovery::local_id))
                            .and_then(|local| {
                                AudioPreferences::writer_for_pair(local, &peer.id).ok()
                            }),
                        desired,
                        persisted,
                        save_state,
                        owner: self.preferences.owners.get(&peer.id).copied().unwrap_or(0),
                    },
                )
            })
            .collect()
    }

    fn stage_preference_values(
        &mut self,
        values: BTreeMap<String, AudioPreferences>,
    ) -> io::Result<u64> {
        if let Some(live) = &self.live {
            let changes_live_peer = live.view.peer.as_ref().is_some_and(|peer| {
                values.get(&peer.id) != self.preferences.store.desired().get(&peer.id)
            });
            if let Some(snapshot) = live
                .session
                .audio_preference_snapshot()
                .filter(|_| changes_live_peer)
            {
                let ticket = live
                    .session
                    .mark_audio_preference_storage_unconfirmed(snapshot.context)?;
                self.preferences.storage_gate = Some(NativeStorageGate {
                    owner: Arc::downgrade(&live.session),
                    context: snapshot.context,
                    ticket,
                });
            }
        }
        self.preferences.store.stage(values)
    }

    fn stage_peer_preferences(
        &mut self,
        peer: &Peer,
        preferences: AudioPreferences,
    ) -> io::Result<u64> {
        preferences.validate()?;
        let mut values = self.preferences.store.desired().clone();
        values.insert(peer.id.clone(), preferences);
        let generation = self.stage_preference_values(values)?;
        self.preferences.touched.insert(peer.id.clone());
        self.preferences.last_edit_peer = Some(peer.clone());
        Ok(generation)
    }

    fn stage_native_preference_candidate(
        &mut self,
        peer: &Peer,
        pending: AudioPreferences,
    ) -> io::Result<(AudioPreferences, u64, bool)> {
        let desired = self.preferences.desired(&peer.id);
        let merged = desired.merged(pending)?;
        let changed = merged != desired || !self.preferences.store.desired().contains_key(&peer.id);
        let generation = if changed && merged == AudioPreferences::default() {
            let mut values = self.preferences.store.desired().clone();
            values.insert(peer.id.clone(), merged);
            let generation = self.stage_preference_values(values)?;
            self.preferences.maintenance_retry = Some((generation, 3));
            generation
        } else if changed {
            self.stage_peer_preferences(peer, merged)?
        } else {
            self.preferences.store.desired_generation()
        };
        Ok((merged, generation, changed))
    }

    pub(super) fn reconcile_preference_peers(&mut self, local_id: Option<&str>) {
        if let Some(local_id) = local_id.filter(|id| public_device_id(id)) {
            self.preferences.local_id = Some(local_id.to_owned());
        }
        let known: BTreeSet<_> = self
            .state
            .known_peers
            .iter()
            .map(|peer| peer.id.clone())
            .collect();
        self.preferences
            .owners
            .retain(|peer_id, _| known.contains(peer_id));
        for peer_id in &known {
            if !self.preferences.owners.contains_key(peer_id) {
                match next_peer_owner() {
                    Ok(owner) => {
                        self.preferences.owners.insert(peer_id.clone(), owner);
                    }
                    Err(error) => {
                        self.preferences.load_error = Some(error.to_string());
                    }
                }
            }
        }
        let mut desired = self.preferences.store.desired().clone();
        for peer_id in desired
            .keys()
            .filter(|peer_id| !known.contains(*peer_id))
            .cloned()
            .collect::<Vec<_>>()
        {
            desired.remove(&peer_id);
            self.preferences.suppressed.insert(peer_id.clone());
            self.preferences.touched.insert(peer_id);
        }
        let changed = &desired != self.preferences.store.desired();
        match self.stage_preference_values(desired) {
            Ok(generation) if changed => self.preferences.maintenance_retry = Some((generation, 3)),
            Ok(_) => (),
            Err(error) => self.preferences.load_error = Some(error.to_string()),
        }
        if self
            .preferences
            .native_save
            .as_ref()
            .is_some_and(|save| !known.contains(&save.peer_id))
        {
            self.preferences.native_save = None;
        }
    }

    pub(super) fn forget_peer_preferences(&mut self, peer: &Peer) -> io::Result<()> {
        let peer_id = peer.id.as_str();
        self.preferences.owners.remove(peer_id);
        self.preferences.suppressed.insert(peer_id.to_owned());
        self.preferences.touched.insert(peer_id.to_owned());
        if self
            .preferences
            .native_save
            .as_ref()
            .is_some_and(|save| save.peer_id == peer_id)
        {
            self.preferences.native_save = None;
        }
        let mut desired = self.preferences.store.desired().clone();
        let changed = desired.remove(peer_id).is_some();
        let generation = self.stage_preference_values(desired)?;
        if changed {
            self.preferences.cleanup_peer = Some(peer.clone());
            self.preferences.maintenance_retry = Some((generation, 3));
        }
        Ok(())
    }
}
