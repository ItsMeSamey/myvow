use super::*;

const EPOCH: [u8; 16] = [7; 16];
const NEXT_EPOCH: [u8; 16] = [8; 16];

fn ids() -> (String, String) {
    ("11".repeat(32), "22".repeat(32))
}
fn state() -> (PreferenceState, Instant) {
    let s = PreferenceState::default();
    let (local, peer) = ids();
    s.configure(
        &local,
        &peer,
        AudioPreferences::default(),
        true,
        Instant::now(),
    )
    .unwrap();
    s.bind_peer(Some(EPOCH));
    (s, Instant::now())
}
fn sent(s: &PreferenceState, epoch: [u8; 16], now: Instant) -> Vec<(Kind, AudioPreferences)> {
    let mut out = Vec::new();
    s.transmit(epoch, now, |kind, body| {
        out.push((kind, decode(body).unwrap()));
        true
    });
    out
}
fn settle(s: &PreferenceState, now: Instant) {
    let packets = sent(s, EPOCH, now);
    let current = packets
        .iter()
        .find(|(kind, _)| *kind == Kind::AudioPreferences)
        .unwrap()
        .1;
    s.receive(EPOCH, Kind::AudioPreferencesAck, &encode(current), now);
    assert_eq!(s.wait_time(now), Duration::MAX);
}
fn committed_quality(state: &PreferenceState) -> u8 {
    state.data.lock().unwrap().committed.quality.value
}
fn edit(field: AudioPreferenceField, value: u8, writer: u8) -> AudioPreferences {
    AudioPreferences::default()
        .edited(field, value, writer)
        .unwrap()
}
fn receive(s: &PreferenceState, preferences: AudioPreferences, now: Instant) {
    s.receive(EPOCH, Kind::AudioPreferences, &encode(preferences), now);
}

// An immediate successful storage operation in the in-memory fixture. Races
// below retain an explicit ticket across their intervening events instead.
fn commit_now(
    s: &PreferenceState,
    snapshot: AudioPreferenceSnapshot,
    now: Instant,
) -> io::Result<()> {
    let ticket = s.mark_storage_unconfirmed(snapshot.context)?;
    s.commit(snapshot, ticket, now)
}

#[test]
fn pair_role_is_stable_and_public_ids_must_be_canonical() {
    let (a, b) = ids();
    assert_eq!(AudioPreferences::writer_for_pair(&a, &b).unwrap(), 0);
    assert_eq!(AudioPreferences::writer_for_pair(&b, &a).unwrap(), 1);
    assert!(AudioPreferences::writer_for_pair(&a, &a).is_err());
    for invalid in [
        "AA".repeat(32),
        "g0".repeat(32),
        "a".repeat(63),
        "é".repeat(32),
    ] {
        assert!(AudioPreferences::writer_for_pair(&invalid, &b).is_err());
    }
}

#[test]
fn default_preferences_and_requested_policy_are_strong_but_not_a_probability() {
    let (s, _) = state();
    assert_eq!(
        s.snapshot().unwrap().preferences,
        AudioPreferences::default()
    );
    assert_eq!(committed_quality(&s), 100);
    assert_eq!(s.policy().protection.strength(), 100);
    assert!(s.pending().is_none());
}

#[test]
fn independent_concurrent_edits_merge_and_same_field_ties_are_deterministic() {
    let a = edit(AudioPreferenceField::Quality, 40, 0);
    let b = edit(AudioPreferenceField::Protection, 60, 1);
    let merged = a.merged(b).unwrap();
    assert_eq!(merged, b.merged(a).unwrap());
    assert_eq!((merged.quality.value, merged.protection.value), (40, 60));
    let c = edit(AudioPreferenceField::Quality, 70, 1);
    assert_eq!(a.merged(c).unwrap().quality, c.quality);
    assert_eq!(c.merged(a).unwrap().quality, c.quality);
    let mut conflict = c;
    conflict.quality.value = 71;
    assert!(c.merged(conflict).is_err());
    assert!(conflict.merged(c).is_err());
}

#[test]
fn invalid_registers_and_exhausted_revisions_are_rejected_without_wrap() {
    let baseline = AudioPreferences::default();
    for bad in [
        AudioPreferenceRegister {
            value: 101,
            revision: 1,
            writer: 0,
        },
        AudioPreferenceRegister {
            value: 10,
            revision: 1,
            writer: 2,
        },
        AudioPreferenceRegister {
            value: 10,
            revision: 0,
            writer: 0,
        },
        AudioPreferenceRegister {
            value: 100,
            revision: 0,
            writer: 1,
        },
        AudioPreferenceRegister {
            value: 10,
            revision: AUDIO_PREFERENCE_MAX_REVISION + 1,
            writer: 0,
        },
    ] {
        assert!(AudioPreferences {
            quality: bad,
            ..baseline
        }
        .validate()
        .is_err());
        assert!(AudioPreferences {
            protection: bad,
            ..baseline
        }
        .validate()
        .is_err());
    }
    assert!(baseline
        .edited(AudioPreferenceField::Quality, 101, 0)
        .is_err());
    assert!(baseline
        .edited(AudioPreferenceField::Quality, 50, 2)
        .is_err());
    let last = AudioPreferences {
        quality: AudioPreferenceRegister {
            value: 10,
            revision: AUDIO_PREFERENCE_MAX_REVISION,
            writer: 1,
        },
        ..baseline
    };
    assert!(last.edited(AudioPreferenceField::Quality, 11, 1).is_err());
    assert_eq!(
        last.edited(AudioPreferenceField::Quality, 10, 1).unwrap(),
        last
    );
}

#[test]
fn extended_and_legacy_state_keep_maximum_signed_revision() {
    let mut p = edit(AudioPreferenceField::Quality, 0, 1);
    p.protection = AudioPreferenceRegister {
        value: 1,
        revision: AUDIO_PREFERENCE_MAX_REVISION,
        writer: 0,
    };
    let encoded = encode(p);
    assert_eq!(encoded.len(), PROFILE_MESSAGE_BYTES);
    assert_eq!(decode(&encoded[..20]), Some(p));
    assert_eq!(&encoded[..10], &[1, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    assert_eq!(decode(&encoded), Some(p));
    assert!(decode(&encoded[..19]).is_none());
    assert!(decode(&[0; 21]).is_none());
    let mut bad = encoded;
    bad[8] = 101;
    assert!(decode(&bad).is_none());
}

#[test]
fn unconfigured_or_wrong_epoch_input_cannot_stage_settings() {
    let s = PreferenceState::default();
    let now = Instant::now();
    let remote = edit(AudioPreferenceField::Quality, 40, 1);
    s.bind_peer(Some(EPOCH));
    receive(&s, remote, now);
    assert!(s.snapshot().is_none());
    assert!(s.pending().is_none());
    assert!(s.prepare(AudioPreferenceField::Quality, 40).is_err());
    let (s, now) = state();
    settle(&s, now);
    assert!(!s.receive(NEXT_EPOCH, Kind::AudioPreferences, &encode(remote), now));
    assert!(s.pending().is_none());
    assert_eq!(committed_quality(&s), 100);
}

#[test]
fn remote_settings_do_not_apply_announce_or_ack_until_durable_commit() {
    let (s, now) = state();
    settle(&s, now);
    let remote = edit(AudioPreferenceField::Quality, 20, 1);
    receive(&s, remote, now);
    let pending = s.pending().unwrap();
    assert_eq!(pending.preferences, remote);
    for offset in [0, 100, 1_000] {
        let later = now + Duration::from_millis(offset);
        assert_eq!(s.pending(), Some(pending));
        assert_eq!(committed_quality(&s), 100);
        assert!(sent(&s, EPOCH, later).is_empty());
        assert_eq!(s.wait_time(later), Duration::MAX);
    }
    let now = now + Duration::from_millis(1_000);
    commit_now(&s, pending, now).unwrap();
    assert_eq!(committed_quality(&s), 20);
    let packets = sent(&s, EPOCH, now);
    assert!(packets.contains(&(Kind::AudioPreferencesAck, remote)));
    assert!(packets.contains(&(Kind::AudioPreferences, remote)));
    assert!(s.pending().is_none());
}

#[test]
fn saved_preferences_converge_in_both_directions_and_leave_other_peer_unchanged() {
    let (phone_id, desktop_id) = ids();
    let other_id = "33".repeat(32);
    let phone_saved = AudioPreferences::default()
        .edited(
            AudioPreferenceField::Protection,
            25,
            AudioPreferences::writer_for_pair(&phone_id, &desktop_id).unwrap(),
        )
        .unwrap();
    let connect = |local: &str, peer: &str, saved, epoch| {
        let state = PreferenceState::default();
        state
            .configure(local, peer, saved, true, Instant::now())
            .unwrap();
        state.bind_peer(Some(epoch));
        state
    };
    let phone = connect(&phone_id, &desktop_id, phone_saved, EPOCH);
    let desktop = connect(&desktop_id, &phone_id, AudioPreferences::default(), EPOCH);
    let other = connect(&desktop_id, &other_id, AudioPreferences::default(), NEXT_EPOCH);
    let now = Instant::now();

    // Forward the real payload bytes through the respective bound epochs.
    let transfer = |from: &PreferenceState, to: &PreferenceState| {
        from.transmit(EPOCH, now, |kind, bytes| {
            to.receive(EPOCH, kind, bytes, now);
            assert!(!other.receive(EPOCH, kind, bytes, now));
            true
        });
    };
    transfer(&phone, &desktop);
    let pending_on_desktop = desktop.pending().unwrap();
    assert_eq!(pending_on_desktop.preferences, phone_saved);
    assert_eq!(desktop.policy().protection.strength(), 100);
    let desktop_saved = pending_on_desktop.preferences; // Durable receipt.
    commit_now(&desktop, pending_on_desktop, now).unwrap();
    transfer(&desktop, &phone);
    assert!(phone.pending().is_none());
    assert_eq!(desktop.policy().protection.strength(), 25);

    let desktop_edit = desktop.prepare(AudioPreferenceField::Quality, 55).unwrap();
    assert_eq!(desktop_edit.preferences.protection, desktop_saved.protection);
    assert_eq!(desktop_edit.preferences.quality.writer, 1);
    commit_now(&desktop, desktop_edit, now).unwrap();
    transfer(&desktop, &phone);
    assert_eq!(committed_quality(&phone), 100);
    let pending_on_phone = phone.pending().unwrap();
    assert_eq!(pending_on_phone.preferences, desktop_edit.preferences);
    let phone_saved = pending_on_phone.preferences; // Durable receipt.
    commit_now(&phone, pending_on_phone, now).unwrap();
    transfer(&phone, &desktop);
    transfer(&desktop, &phone);

    assert!(phone.pending().is_none() && desktop.pending().is_none());
    assert_eq!(phone.wait_time(now), Duration::MAX);
    assert_eq!(desktop.wait_time(now), Duration::MAX);
    assert_eq!(phone.policy(), desktop.policy());
    assert_eq!(committed_quality(&phone), 55);
    let reopened = connect(&phone_id, &desktop_id, phone_saved, EPOCH);
    assert_eq!(reopened.policy(), desktop.policy());
    assert!(other.pending().is_none());
    assert_eq!(
        other.snapshot().unwrap().preferences,
        AudioPreferences::default()
    );
}

#[test]
fn two_local_prepares_reserve_versions_and_older_write_keeps_newer_pending() {
    let (s, now) = state();
    settle(&s, now);
    let first = s.prepare(AudioPreferenceField::Quality, 40).unwrap();
    let ticket = s.mark_storage_unconfirmed(first.context).unwrap();
    let second = s.prepare(AudioPreferenceField::Quality, 50).unwrap();
    assert_eq!(
        first.preferences.quality.revision + 1,
        second.preferences.quality.revision
    );
    assert_eq!(committed_quality(&s), 100);
    assert!(sent(&s, EPOCH, now).is_empty());
    s.commit(first, ticket, now).unwrap();
    assert_eq!(committed_quality(&s), 40);
    assert_eq!(s.pending(), Some(second));
    commit_now(&s, second, now).unwrap();
    assert!(s.pending().is_none());
    assert!(s.commit(first, ticket, now).is_err());
}

#[test]
fn newer_remote_arrival_during_save_is_not_consumed_or_acknowledged() {
    let (s, now) = state();
    settle(&s, now);
    let remote = edit(AudioPreferenceField::Quality, 40, 1);
    receive(&s, remote, now);
    let writing = s.pending().unwrap();
    let ticket = s.mark_storage_unconfirmed(writing.context).unwrap();
    let newer = remote.edited(AudioPreferenceField::Quality, 30, 1).unwrap();
    receive(&s, newer, now);
    s.commit(writing, ticket, now).unwrap();
    assert_eq!(s.pending().unwrap().preferences, newer);
    assert!(!sent(&s, EPOCH, now)
        .iter()
        .any(|(kind, _)| *kind == Kind::AudioPreferencesAck));
    commit_now(&s, s.pending().unwrap(), now).unwrap();
    assert!(sent(&s, EPOCH, now).contains(&(Kind::AudioPreferencesAck, newer)));
}

#[test]
fn local_edit_during_remote_save_advances_above_the_staged_revision() {
    let (s, now) = state();
    let remote = edit(AudioPreferenceField::Quality, 40, 1);
    receive(&s, remote, now);
    let writing = s.pending().unwrap();
    let ticket = s.mark_storage_unconfirmed(writing.context).unwrap();
    let local = s.prepare(AudioPreferenceField::Quality, 60).unwrap();
    assert_eq!(local.preferences.quality.revision, 2);
    assert_eq!(local.preferences.quality.writer, 0);
    s.commit(writing, ticket, now).unwrap();
    assert_eq!(s.pending(), Some(local));
    commit_now(&s, local, now).unwrap();
    assert_eq!(committed_quality(&s), 60);
}

#[test]
fn commit_cannot_inject_unstaged_future_or_incomparable_versions() {
    let (s, now) = state();
    let current = s.snapshot().unwrap();
    let future = AudioPreferenceSnapshot {
        preferences: edit(AudioPreferenceField::Quality, 30, 0),
        ..current
    };
    assert!(commit_now(&s, future, now).is_err());
    let staged = s.prepare(AudioPreferenceField::Quality, 30).unwrap();
    let wrong = AudioPreferenceSnapshot {
        preferences: edit(AudioPreferenceField::Protection, 30, 0),
        ..staged
    };
    assert!(commit_now(&s, wrong, now).is_err());
    assert_eq!(committed_quality(&s), 100);
}

#[test]
fn exact_configuration_repeat_does_not_restore_initial_or_change_pair() {
    let (s, now) = state();
    let change = s.prepare(AudioPreferenceField::Quality, 50).unwrap();
    commit_now(&s, change, now).unwrap();
    let (a, b) = ids();
    assert_eq!(
        s.configure(&a, &b, AudioPreferences::default(), true, now)
            .unwrap(),
        change
    );
    assert_eq!(committed_quality(&s), 50);
    assert!(s.configure(&a, &b, change.preferences, true, now).is_err());
    assert!(s
        .configure(&b, &a, AudioPreferences::default(), true, now)
        .is_err());
    assert!(s
        .configure(&a, &"33".repeat(32), AudioPreferences::default(), true, now)
        .is_err());
}

#[test]
fn idempotent_same_epoch_bind_preserves_scope_and_settled_state() {
    let (s, now) = state();
    settle(&s, now);
    s.bind_peer(Some(EPOCH));
    assert_eq!(
        s.wait_time(now),
        Duration::MAX,
        "a confirmed settled binding must not reannounce"
    );
    assert!(sent(&s, EPOCH, now).is_empty());
    let pending = s.prepare(AudioPreferenceField::Quality, 40).unwrap();
    let ticket = s.mark_storage_unconfirmed(pending.context).unwrap();
    s.bind_peer(Some(EPOCH));
    s.bind_peer(Some(EPOCH));
    assert_eq!(s.pending(), Some(pending));
    assert_eq!(s.wait_time(now), Duration::MAX);
    s.commit(pending, ticket, now).unwrap();
    assert_eq!(committed_quality(&s), 40);
}

#[test]
fn disconnect_preserves_pending_but_rejects_old_completion_and_epoch() {
    let (s, now) = state();
    settle(&s, now);
    let old = s.prepare(AudioPreferenceField::Quality, 40).unwrap();
    let old_ticket = s.mark_storage_unconfirmed(old.context).unwrap();
    s.bind_peer(None);
    let offline = s.pending().unwrap();
    assert_ne!(offline.context, old.context);
    assert_eq!(offline.preferences, old.preferences);
    assert!(s.commit(old, old_ticket, now).is_err());
    s.bind_peer(None);
    assert_eq!(s.pending(), Some(offline));
    let offline_ticket = s.mark_storage_unconfirmed(offline.context).unwrap();
    s.commit(offline, offline_ticket, now).unwrap();
    assert_eq!(committed_quality(&s), 40);
    assert!(sent(&s, EPOCH, now).is_empty());
    s.bind_peer(Some(NEXT_EPOCH));
    assert!(s.commit(offline, offline_ticket, now).is_err());
    let current = s.snapshot().unwrap();
    assert_ne!(current.context, offline.context);
    assert_eq!(current.preferences, offline.preferences);
    s.receive(
        EPOCH,
        Kind::AudioPreferencesAck,
        &encode(current.preferences),
        now,
    );
    let packets = sent(&s, NEXT_EPOCH, Instant::now());
    assert_eq!(packets, vec![(Kind::AudioPreferences, current.preferences)]);
}

#[test]
fn context_exhaustion_is_terminal_and_never_wraps_into_a_valid_token() {
    let (s, now) = state();
    let prepared = s.prepare(AudioPreferenceField::Quality, 40).unwrap();
    let ticket = s.mark_storage_unconfirmed(prepared.context).unwrap();
    s.data.lock().unwrap().context = AUDIO_PREFERENCE_MAX_REVISION - 1;
    s.bind_peer(None);
    let last = s.pending().unwrap();
    assert_eq!(last.context, AUDIO_PREFERENCE_MAX_REVISION);
    s.bind_peer(Some(NEXT_EPOCH));
    assert!(s.pending().is_none());
    assert!(s.snapshot().is_none());
    assert!(s.commit(last, ticket, now).is_err());
    assert!(s.prepare(AudioPreferenceField::Quality, 30).is_err());
    assert_eq!(s.wait_time(now), Duration::MAX);
    assert!(sent(&s, NEXT_EPOCH, now).is_empty());
    assert_eq!(
        s.data.lock().unwrap().context,
        AUDIO_PREFERENCE_MAX_REVISION
    );
}

#[test]
fn only_exact_current_ack_stops_retries_and_settled_state_has_no_extra_wake() {
    let (s, now) = state();
    settle(&s, now);
    let first = s.prepare(AudioPreferenceField::Quality, 20).unwrap();
    commit_now(&s, first, now).unwrap();
    assert_eq!(
        sent(&s, EPOCH, now),
        vec![(Kind::AudioPreferences, first.preferences)]
    );
    let second = s.prepare(AudioPreferenceField::Quality, 40).unwrap();
    commit_now(&s, second, now).unwrap();
    s.receive(
        EPOCH,
        Kind::AudioPreferencesAck,
        &encode(first.preferences),
        now,
    );
    assert_eq!(
        sent(&s, EPOCH, now),
        vec![(Kind::AudioPreferences, second.preferences)]
    );
    let mut conflicting_ack = second.preferences;
    conflicting_ack.quality.value = 41;
    s.receive(
        EPOCH,
        Kind::AudioPreferencesAck,
        &encode(conflicting_ack),
        now,
    );
    assert_eq!(s.wait_time(now), Duration::from_millis(20));
    s.receive(
        EPOCH,
        Kind::AudioPreferencesAck,
        &encode(second.preferences),
        now,
    );
    assert_eq!(s.wait_time(now), Duration::MAX);
    s.receive(
        EPOCH,
        Kind::AudioPreferencesAck,
        &encode(second.preferences),
        now,
    );
    assert!(sent(&s, EPOCH, now + Duration::from_secs(60)).is_empty());
    assert_eq!(s.wait_time(now + Duration::from_secs(60)), Duration::MAX);
}

#[test]
fn a_durable_superset_acks_received_versions_without_downgrading_outbound() {
    let (s, now) = state();
    settle(&s, now);
    let local = s.prepare(AudioPreferenceField::Quality, 30).unwrap();
    let remote = edit(AudioPreferenceField::Protection, 50, 1);
    receive(&s, remote, now);
    let union = s.pending().unwrap();
    assert_eq!(union.preferences, local.preferences.merged(remote).unwrap());
    commit_now(&s, union, now).unwrap();
    let packets = sent(&s, EPOCH, now);
    assert!(packets.contains(&(Kind::AudioPreferencesAck, remote)));
    assert!(packets.contains(&(Kind::AudioPreferences, union.preferences)));
    receive(&s, remote, now);
    assert_eq!(s.snapshot().unwrap(), union);
    assert!(sent(&s, EPOCH, now).contains(&(Kind::AudioPreferencesAck, remote)));
}

#[test]
fn retries_back_off_to_a_bounded_interval_without_busy_retries() {
    let (s, mut now) = state();
    let current = s.snapshot().unwrap().preferences;
    for millis in [20, 40, 80, 160, 250, 250, 250] {
        assert_eq!(
            sent(&s, EPOCH, now),
            vec![(Kind::AudioPreferences, current)]
        );
        let delay = Duration::from_millis(millis);
        assert_eq!(s.wait_time(now), delay);
        assert!(sent(&s, EPOCH, now + delay - Duration::from_nanos(1)).is_empty());
        now += delay;
    }
    s.receive(EPOCH, Kind::AudioPreferencesAck, &encode(current), now);
    assert_eq!(s.wait_time(now), Duration::MAX);
}

#[test]
fn a_failed_send_waits_for_retry_instead_of_spinning() {
    let (s, now) = state();
    let mut calls = 0;
    s.transmit(EPOCH, now, |_, _| {
        calls += 1;
        false
    });
    assert_eq!(calls, 1);
    assert_eq!(s.wait_time(now), Duration::from_millis(20));
    assert!(sent(&s, EPOCH, now).is_empty());
    assert_eq!(sent(&s, EPOCH, now + Duration::from_millis(20)).len(), 1);
}

#[test]
fn send_holds_no_state_lock_and_rebinding_suppresses_the_rest_of_the_batch() {
    let (s, now) = state();
    receive(&s, AudioPreferences::default(), now);
    let mut kinds = Vec::new();
    s.transmit(EPOCH, now, |kind, _| {
        assert!(
            s.data.try_lock().is_ok(),
            "send must run outside the state lock"
        );
        kinds.push(kind);
        s.bind_peer(None);
        true
    });
    assert_eq!(kinds, vec![Kind::AudioPreferencesAck]);
    assert_eq!(s.wait_time(now), Duration::MAX);
    assert!(sent(&s, EPOCH, now).is_empty());
}

#[test]
fn equal_version_conflict_rejects_the_whole_received_pair() {
    let (s, now) = state();
    settle(&s, now);
    let local = s.prepare(AudioPreferenceField::Quality, 40).unwrap();
    let mut conflict = local
        .preferences
        .edited(AudioPreferenceField::Protection, 50, 1)
        .unwrap();
    conflict.quality.value = 41;
    receive(&s, conflict, now);
    assert_eq!(s.pending(), Some(local));
    assert!(sent(&s, EPOCH, now).is_empty());
    assert_eq!(s.policy().protection.strength(), 100);
}

#[test]
fn only_protection_changes_audio_policy_after_a_durable_commit() {
    let (s, now) = state();
    let original = s.policy();
    s.prepare(AudioPreferenceField::Quality, 0).unwrap();
    let pair = s.prepare(AudioPreferenceField::Protection, 0).unwrap();
    assert_eq!(s.policy(), original);
    commit_now(&s, pair, now).unwrap();
    assert_eq!(committed_quality(&s), 0);
    assert_eq!(s.policy().protection.strength(), 0);
    let protection = s.prepare(AudioPreferenceField::Protection, 100).unwrap();
    assert_eq!(s.policy().protection.strength(), 0);
    commit_now(&s, protection, now).unwrap();
    assert_eq!(committed_quality(&s), 0);
    assert_eq!(s.policy(), original);
}

#[test]
fn stored_and_received_quality_values_do_not_cap_the_active_encoder() {
    let (local, peer) = ids();
    let state = PreferenceState::default();
    let now = Instant::now();
    let saved = edit(AudioPreferenceField::Quality, 0, 0);
    state.configure(&local, &peer, saved, true, now).unwrap();
    state.bind_peer(Some(EPOCH));

    let mut control = crate::codec::RateControl::default();
    for sample in 0..240 {
        control.observe(0, Some((sample * 350, 8_000)));
    }
    let encoding = || {
        control
            .rate
            .primary_encoding(state.policy().protection.strength())
    };
    assert_eq!(encoding().format, crate::codec::PrimaryFormat::Lc3Stereo10);
    assert_eq!(encoding().bitrate(), 160_000);

    let remote = saved.edited(AudioPreferenceField::Quality, 1, 1).unwrap();
    receive(&state, remote, now);
    commit_now(&state, state.pending().unwrap(), now).unwrap();
    assert_eq!(committed_quality(&state), 1);
    assert_eq!(encoding().bitrate(), 160_000);
}

#[test]
fn newly_accepted_saved_tuple_stages_without_applying_or_announcing() {
    let (s, now) = state();
    settle(&s, now);
    let context = s.snapshot().unwrap().context;
    let saved = edit(AudioPreferenceField::Quality, 40, 0);
    let staged = s.stage_saved(context, saved).unwrap();
    assert_eq!(staged.preferences, saved);
    assert_eq!(s.pending(), Some(staged));
    assert_eq!(committed_quality(&s), 100);
    assert!(sent(&s, EPOCH, now).is_empty());
    commit_now(&s, staged, now).unwrap();
    assert_eq!(committed_quality(&s), 40);
}

#[test]
fn saved_adoption_preserves_newer_pending_fields_and_requires_the_merged_save() {
    let (s, now) = state();
    settle(&s, now);
    let remote = edit(AudioPreferenceField::Protection, 50, 1);
    receive(&s, remote, now);
    let old_write = s.pending().unwrap();
    let saved = edit(AudioPreferenceField::Quality, 40, 0);
    let merged = s.stage_saved(old_write.context, saved).unwrap();
    assert_eq!(merged.preferences, saved.merged(remote).unwrap());
    assert_ne!(
        merged.preferences, saved,
        "the caller must persist this merged tuple again"
    );
    assert_eq!(committed_quality(&s), 100);
    assert_eq!(s.policy().protection.strength(), 100);
    assert!(sent(&s, EPOCH, now).is_empty());
    commit_now(&s, merged, now).unwrap();
    assert_eq!(committed_quality(&s), 40);
    assert_eq!(s.policy().protection.strength(), 50);
    assert!(sent(&s, EPOCH, now).contains(&(Kind::AudioPreferencesAck, remote)));
}

#[test]
fn saved_adoption_rejects_stale_context_and_same_version_conflict() {
    let (s, now) = state();
    let prepared = s.prepare(AudioPreferenceField::Quality, 40).unwrap();
    let mut conflicting = prepared.preferences;
    conflicting.quality.value = 41;
    assert!(s.stage_saved(prepared.context, conflicting).is_err());
    assert_eq!(s.pending(), Some(prepared));
    s.bind_peer(None);
    assert!(s
        .stage_saved(prepared.context, prepared.preferences)
        .is_err());
    let current = s.pending().unwrap();
    assert_eq!(
        s.stage_saved(current.context, AudioPreferences::default())
            .unwrap(),
        current
    );
    assert_eq!(s.pending(), Some(current));
    assert_eq!(committed_quality(&s), 100);
    assert!(sent(&s, EPOCH, now).is_empty());
}

#[test]
fn initially_unconfirmed_storage_never_announces_or_acks_and_still_stages() {
    let s = PreferenceState::default();
    let (a, b) = ids();
    s.configure(&a, &b, AudioPreferences::default(), false, Instant::now())
        .unwrap();
    s.bind_peer(Some(EPOCH));
    let now = Instant::now();
    let initial = s.pending().unwrap();
    assert_eq!(initial.preferences, AudioPreferences::default());
    receive(&s, initial.preferences, now);
    assert_eq!(s.wait_time(now), Duration::MAX);
    assert!(sent(&s, EPOCH, now).is_empty());
    let remote = edit(AudioPreferenceField::Quality, 40, 1);
    receive(&s, remote, now);
    assert_eq!(s.pending().unwrap().preferences, remote);
    assert_eq!(committed_quality(&s), 100);
    assert!(sent(&s, EPOCH, now).is_empty());
    commit_now(&s, s.pending().unwrap(), now).unwrap();
    let packets = sent(&s, EPOCH, now);
    assert!(packets.contains(&(Kind::AudioPreferencesAck, remote)));
    assert!(packets.contains(&(Kind::AudioPreferences, remote)));
    assert_eq!(committed_quality(&s), 40);
}

#[test]
fn unconfirmed_save_keeps_audio_and_staged_edits_until_verified_recommit() {
    let (s, now) = state();
    settle(&s, now);
    let durable = s.prepare(AudioPreferenceField::Quality, 40).unwrap();
    commit_now(&s, durable, now).unwrap();
    settle(&s, now);
    let newer = s.prepare(AudioPreferenceField::Protection, 50).unwrap();
    let ticket = s.mark_storage_unconfirmed(newer.context).unwrap();
    receive(&s, durable.preferences, now);
    assert_eq!(s.pending(), Some(newer));
    assert_eq!(committed_quality(&s), 40);
    assert_eq!(s.policy().protection.strength(), 100);
    assert_eq!(s.wait_time(now), Duration::MAX);
    assert!(sent(&s, EPOCH, now).is_empty());
    s.commit(durable, ticket, now).unwrap();
    assert_eq!(s.pending(), Some(newer));
    assert_eq!(s.policy().protection.strength(), 100);
    let packets = sent(&s, EPOCH, now);
    assert!(packets.contains(&(Kind::AudioPreferencesAck, durable.preferences)));
    assert!(packets.contains(&(Kind::AudioPreferences, durable.preferences)));
}

#[test]
fn starting_a_save_during_first_send_suppresses_the_remaining_prepared_packet() {
    let (s, now) = state();
    receive(&s, AudioPreferences::default(), now);
    let context = s.snapshot().unwrap().context;
    let mut kinds = Vec::new();
    s.transmit(EPOCH, now, |kind, _| {
        assert!(s.data.try_lock().is_ok());
        kinds.push(kind);
        s.mark_storage_unconfirmed(context).unwrap();
        true
    });
    assert_eq!(kinds, vec![Kind::AudioPreferencesAck]);
    assert_eq!(s.wait_time(now), Duration::MAX);
    assert_eq!(
        s.pending().unwrap().preferences,
        AudioPreferences::default()
    );
    assert!(sent(&s, EPOCH, now).is_empty());
}

#[test]
fn stale_scope_completion_cannot_reconfirm_storage_after_reconnect() {
    let (s, now) = state();
    settle(&s, now);
    let before = s.snapshot().unwrap();
    let ticket = s.mark_storage_unconfirmed(before.context).unwrap();
    s.bind_peer(None);
    s.bind_peer(Some(NEXT_EPOCH));
    let after = s.pending().unwrap();
    assert_ne!(before.context, after.context);
    assert!(s.commit(before, ticket, now).is_err());
    assert!(s.mark_storage_unconfirmed(before.context).is_err());
    assert_eq!(s.wait_time(now), Duration::MAX);
    assert!(sent(&s, NEXT_EPOCH, Instant::now()).is_empty());
    let now = Instant::now();
    commit_now(&s, after, now).unwrap();
    assert_eq!(
        sent(&s, NEXT_EPOCH, now),
        vec![(Kind::AudioPreferences, after.preferences)]
    );
    assert!(s.pending().is_none());
}

#[test]
fn a_new_storage_operation_invalidates_older_completion_in_the_same_scope() {
    let (s, now) = state();
    settle(&s, now);
    let first = s.prepare(AudioPreferenceField::Quality, 40).unwrap();
    let first_ticket = s.mark_storage_unconfirmed(first.context).unwrap();
    // First write has finished externally, but its completion is still queued.
    let second = s.prepare(AudioPreferenceField::Quality, 60).unwrap();
    let second_ticket = s.mark_storage_unconfirmed(second.context).unwrap();
    assert_eq!(first.context, second.context);
    assert!(second_ticket > first_ticket);
    assert!(s.commit(first, first_ticket, now).is_err());
    assert_eq!(committed_quality(&s), 100);
    assert_eq!(s.pending(), Some(second));
    assert_eq!(s.wait_time(now), Duration::MAX);
    assert!(sent(&s, EPOCH, now).is_empty());
    s.commit(second, second_ticket, now).unwrap();
    assert_eq!(committed_quality(&s), 60);
    assert!(s.pending().is_none());
    assert_eq!(
        sent(&s, EPOCH, now),
        vec![(Kind::AudioPreferences, second.preferences)]
    );
}

#[test]
fn completed_ticket_is_idempotent_only_for_its_exact_committed_tuple() {
    let (s, now) = state();
    settle(&s, now);
    let first = s.prepare(AudioPreferenceField::Quality, 40).unwrap();
    let ticket = s.mark_storage_unconfirmed(first.context).unwrap();
    s.commit(first, ticket, now).unwrap();
    settle(&s, now);
    let second = s.prepare(AudioPreferenceField::Protection, 50).unwrap();
    s.commit(first, ticket, now).unwrap();
    assert_eq!(s.pending(), Some(second));
    assert_eq!(s.wait_time(now), Duration::MAX);
    assert!(s.commit(second, ticket, now).is_err());
    assert_eq!(committed_quality(&s), 40);
    assert_eq!(s.policy().protection.strength(), 100);
    assert!(sent(&s, EPOCH, now).is_empty());
    let next_ticket = s.mark_storage_unconfirmed(second.context).unwrap();
    s.commit(second, next_ticket, now).unwrap();
    assert_eq!(s.policy().protection.strength(), 50);
}

#[test]
fn zero_or_unissued_storage_ticket_cannot_apply_staged_values() {
    let (s, now) = state();
    settle(&s, now);
    let prepared = s.prepare(AudioPreferenceField::Quality, 40).unwrap();
    assert!(s.commit(prepared, 0, now).is_err());
    assert!(s.commit(prepared, 1, now).is_err());
    assert_eq!(committed_quality(&s), 100);
    assert_eq!(s.pending(), Some(prepared));
    let ticket = s.mark_storage_unconfirmed(prepared.context).unwrap();
    assert!(s.commit(prepared, ticket + 1, now).is_err());
    assert_eq!(s.wait_time(now), Duration::MAX);
    s.commit(prepared, ticket, now).unwrap();
    assert_eq!(committed_quality(&s), 40);
}

#[test]
fn storage_ticket_exhaustion_closes_announcements_without_wrapping_or_audio_reset() {
    let (s, now) = state();
    settle(&s, now);
    let prepared = s.prepare(AudioPreferenceField::Quality, 40).unwrap();
    s.data.lock().unwrap().storage_serial = AUDIO_PREFERENCE_MAX_REVISION - 1;
    let last = s.mark_storage_unconfirmed(prepared.context).unwrap();
    assert_eq!(last, AUDIO_PREFERENCE_MAX_REVISION);
    assert!(s.mark_storage_unconfirmed(prepared.context).is_err());
    assert_eq!(
        s.data.lock().unwrap().storage_serial,
        AUDIO_PREFERENCE_MAX_REVISION
    );
    assert!(s.commit(prepared, last, now).is_err());
    assert_eq!(committed_quality(&s), 100);
    assert_eq!(s.wait_time(now), Duration::MAX);
    assert!(sent(&s, EPOCH, now).is_empty());
    s.bind_peer(None);
    s.bind_peer(Some(NEXT_EPOCH));
    assert!(s.mark_storage_unconfirmed(prepared.context).is_err());
    assert!(sent(&s, NEXT_EPOCH, Instant::now()).is_empty());
}

#[test]
fn codec_profile_changes_only_its_sender_after_commit_and_ignores_stale_retries() {
    use crate::SendCodec;
    let (sender, now) = state();
    let receiver = PreferenceState::default();
    let (a, b) = ids();
    receiver
        .configure(&b, &a, AudioPreferences::default(), true, now)
        .unwrap();
    receiver.bind_peer(Some(EPOCH));
    for endpoint in [&sender, &receiver] {
        assert!(endpoint.advertise_profiles(EPOCH, now));
    }

    let requested = SendCodecPreference {
        codec: SendCodec::Opus,
        opus_bitrate_kbps: 128,
        ..Default::default()
    };
    let request = receiver
        .prepare_with(|state, writer| state.edited_codec_profile(0, requested, writer))
        .unwrap();
    commit_now(&receiver, request, now).unwrap();
    assert_eq!(receiver.local_codec_profile(), None);
    let mut update = Vec::new();
    receiver.transmit(EPOCH, now, |kind, body| {
        assert_eq!(kind, Kind::AudioPreferences);
        update.extend_from_slice(body);
        true
    });
    assert_eq!(update.len(), PROFILE_MESSAGE_BYTES);
    assert!(!sender.receive(EPOCH, Kind::AudioPreferences, &update, now));
    assert_eq!(sender.local_codec_profile(), None);
    commit_now(&sender, sender.pending().unwrap(), now).unwrap();
    assert_eq!(sender.local_codec_profile(), Some(requested));
    sender.transmit(EPOCH, now, |kind, body| {
        receiver.receive(EPOCH, kind, body, now);
        true
    });
    assert!(receiver.data.lock().unwrap().outbound.is_none());

    let replacement = SendCodecPreference {
        opus_bitrate_kbps: 160,
        ..requested
    };
    let manual = sender
        .prepare_with(|state, writer| state.edited_codec_profile(0, replacement, writer))
        .unwrap();
    commit_now(&sender, manual, now).unwrap();
    sender.bind_peer(Some(NEXT_EPOCH));
    assert!(!sender.advertise_profiles(EPOCH, now));
    assert!(!sender.receive(EPOCH, Kind::AudioPreferences, &update, now));
    sender.advertise_profiles(NEXT_EPOCH, now);
    sender.receive(NEXT_EPOCH, Kind::AudioPreferences, &update, now);
    assert!(sender.pending().is_none());
    assert_eq!(sender.local_codec_profile(), Some(replacement));
}

#[test]
fn legacy_preferences_settle_without_acknowledging_extended_profiles() {
    let (s, now) = state();
    let edit = s
        .prepare_with(|state, writer| {
            state.edited_codec_profile(
                0,
                SendCodecPreference {
                    lc3_bitrate_kbps: 96,
                    ..Default::default()
                },
                writer,
            )
        })
        .unwrap();
    commit_now(&s, edit, now).unwrap();
    let mut legacy = Vec::new();
    s.transmit(EPOCH, now, |_, body| {
        legacy.extend_from_slice(body);
        true
    });
    assert_eq!(legacy.len(), MESSAGE_BYTES);
    s.receive(EPOCH, Kind::AudioPreferencesAck, &legacy, now);
    assert_eq!(s.wait_time(now), Duration::MAX);
    assert!(s.advertise_profiles(EPOCH, now));
    s.receive(EPOCH, Kind::AudioPreferencesAck, &legacy, now);
    assert_eq!(s.wait_time(now), Duration::ZERO);
    let mut full = Vec::new();
    s.transmit(EPOCH, now, |_, body| {
        full.extend_from_slice(body);
        true
    });
    assert_eq!(decode(&full), Some(edit.preferences));
    let mut malformed = full.clone();
    malformed[MESSAGE_BYTES + 12] = 0x80;
    assert!(decode(&malformed).is_none());
    assert!(!s.receive(EPOCH, Kind::AudioPreferencesAck, &malformed, now));
    assert_ne!(s.wait_time(now), Duration::MAX);
    s.receive(EPOCH, Kind::AudioPreferencesAck, &full, now);
    assert_eq!(s.wait_time(now), Duration::MAX);
}

#[test]
fn fixed_rate_profiles_wait_for_each_epochs_capability_and_preserve_the_reverse_direction() {
    for codec in [crate::SendCodec::Pcm16, crate::SendCodec::Flac] {
        let (s, now) = state();
        let fixed = SendCodecPreference { codec, ..Default::default() };
        let opus = SendCodecPreference {
            codec: crate::SendCodec::Opus,
            opus_bitrate_kbps: 160,
            ..Default::default()
        };
        let edit = s
            .prepare_with(|state, writer| {
                state
                    .edited_codec_profile(0, fixed, writer)?
                    .edited_codec_profile(1, opus, writer)
            })
            .unwrap();
        commit_now(&s, edit, now).unwrap();
        assert!(s.advertise_profiles(EPOCH, now));
        let legacy = sent(&s, EPOCH, now)[0].1;
        assert_eq!(legacy.codec_profiles[0], CodecProfileRegister::default());
        assert_eq!(legacy.codec_profiles[1], edit.preferences.codec_profiles[1]);
        s.receive(EPOCH, Kind::AudioPreferencesAck, &encode(legacy), now);
        assert_eq!(s.wait_time(now), Duration::MAX);
        assert!(s.advertise_linear_profiles(EPOCH, now));
        s.receive(EPOCH, Kind::AudioPreferencesAck, &encode(legacy), now);
        assert_eq!(sent(&s, EPOCH, now)[0].1, edit.preferences);
        s.receive(EPOCH, Kind::AudioPreferencesAck, &encode(edit.preferences), now);
        assert_eq!(s.wait_time(now), Duration::MAX);
        s.bind_peer(Some(NEXT_EPOCH));
        assert!(!s.advertise_linear_profiles(EPOCH, now));
        assert!(s.advertise_profiles(NEXT_EPOCH, now));
        assert_eq!(sent(&s, NEXT_EPOCH, now)[0].1, legacy);

        let (receiver, now) = state();
        assert!(receiver.advertise_profiles(EPOCH, now));
        receive(&receiver, edit.preferences, now);
        assert!(receiver.pending().is_none());
        assert!(receiver.advertise_linear_profiles(EPOCH, now));
        receive(&receiver, edit.preferences, now);
        assert_eq!(receiver.pending().unwrap().preferences, edit.preferences);
    }
}
