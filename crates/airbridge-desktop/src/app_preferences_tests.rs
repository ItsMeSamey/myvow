use super::*;
use std::sync::{
    atomic::{AtomicBool, AtomicUsize},
    mpsc, Mutex,
};

const LOCAL: &str = "1111111111111111111111111111111111111111111111111111111111111111";
const FIRST: &str = "2222222222222222222222222222222222222222222222222222222222222222";
const SECOND: &str = "3333333333333333333333333333333333333333333333333333333333333333";

fn peer(id: &str) -> Peer {
    Peer {
        id: id.to_owned(),
        name: "Saved phone".into(),
        kind: PeerKind::Android,
    }
}

fn engine(peers: &[&str], store: PreferenceStore<AudioPreferences>) -> Engine {
    let mut engine = Engine::default();
    engine.state.known_peers = peers.iter().map(|id| peer(id)).collect();
    engine.preferences.store = store;
    engine.reconcile_preference_peers(Some(LOCAL));
    engine
}

fn owner(engine: &Engine, peer_id: &str) -> u64 {
    engine.preferences.owners[peer_id]
}

fn settle(engine: &mut Engine) {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        engine.poll_audio_preferences();
        if engine.preferences.store.status() != StoreStatus::Pending {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "Synthetic preference writer did not finish"
        );
        thread::yield_now();
    }
}

fn blocked_store(
    values: BTreeMap<String, AudioPreferences>,
) -> (
    PreferenceStore<AudioPreferences>,
    mpsc::SyncSender<()>,
    mpsc::Receiver<()>,
) {
    let (release, released) = mpsc::sync_channel(1);
    let (started, started_rx) = mpsc::sync_channel(1);
    let released = Mutex::new(released);
    let first = AtomicBool::new(true);
    let store = PreferenceStore::with_test_writer(
        values,
        Arc::new(move |_| {
            if first.swap(false, Ordering::SeqCst) {
                started.send(()).unwrap();
                released
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(3))
                    .map_err(|_| io::Error::other("Synthetic writer release timed out"))?;
            }
            Ok(())
        }),
    );
    (store, release, started_rx)
}

#[test]
fn offline_preference_edits_preserve_route_gain_and_require_current_known_owner() {
    let mut engine = engine(&[FIRST], PreferenceStore::default());
    let route = PeerAudio {
        direction: Direction::Receive,
        capture: Some("Microphone".into()),
        playback_gain_percent: 160,
        ..PeerAudio::default()
    };
    engine
        .peer_directions
        .values
        .insert(FIRST.into(), route.clone());
    let owner = owner(&engine, FIRST);
    assert!(engine
        .set_peer_audio_preference(FIRST, owner + 1, AudioPreferenceField::Quality, 40)
        .is_err());
    assert!(engine
        .set_peer_audio_preference(SECOND, owner, AudioPreferenceField::Quality, 40)
        .is_err());
    engine
        .set_peer_audio_preference(FIRST, owner, AudioPreferenceField::Quality, 40)
        .unwrap();
    engine
        .set_peer_audio_preference(FIRST, owner, AudioPreferenceField::Protection, 85)
        .unwrap();
    settle(&mut engine);
    let saved = engine.preferences.accepted(FIRST);
    assert_eq!((saved.quality.value, saved.protection.value), (40, 85));
    assert_eq!((saved.quality.revision, saved.protection.revision), (1, 1));
    assert!(engine.peer_directions.get(FIRST) == route);
    assert!(engine.live.is_none() && engine.desired.is_none() && engine.scan.is_none());
}

#[test]
fn editing_another_peer_during_save_keeps_both_desired_maps() {
    let (store, release, started) = blocked_store(BTreeMap::new());
    let mut engine = engine(&[FIRST, SECOND], store);
    engine
        .set_peer_audio_preference(
            FIRST,
            owner(&engine, FIRST),
            AudioPreferenceField::Quality,
            30,
        )
        .unwrap();
    started.recv_timeout(Duration::from_secs(3)).unwrap();
    engine
        .set_peer_audio_preference(
            SECOND,
            owner(&engine, SECOND),
            AudioPreferenceField::Protection,
            70,
        )
        .unwrap();
    assert_eq!(engine.preferences.desired(FIRST).quality.value, 30);
    assert_eq!(engine.preferences.desired(SECOND).protection.value, 70);
    assert!(!engine.preferences.store.backing_confirmed());
    release.send(()).unwrap();
    settle(&mut engine);
    assert_eq!(engine.preferences.accepted(FIRST).quality.value, 30);
    assert_eq!(engine.preferences.accepted(SECOND).protection.value, 70);
}

#[test]
fn forget_then_readd_rejects_old_owner_and_late_save_cannot_resurrect_settings() {
    let (store, release, started) = blocked_store(BTreeMap::new());
    let mut engine = engine(&[FIRST], store);
    let old_owner = owner(&engine, FIRST);
    engine
        .set_peer_audio_preference(FIRST, old_owner, AudioPreferenceField::Quality, 25)
        .unwrap();
    started.recv_timeout(Duration::from_secs(3)).unwrap();
    engine.state.known_peers.clear();
    engine.forget_peer_preferences(&peer(FIRST)).unwrap();
    engine.state.known_peers.push(peer(FIRST));
    engine.reconcile_preference_peers(None);
    let new_owner = owner(&engine, FIRST);
    assert_ne!(old_owner, new_owner);
    assert!(engine
        .set_peer_audio_preference(FIRST, old_owner, AudioPreferenceField::Quality, 80)
        .is_err());
    assert!(engine
        .set_peer_audio_preference(FIRST, new_owner, AudioPreferenceField::Quality, 80)
        .is_err());
    assert_eq!(
        engine.preferences.accepted(FIRST),
        AudioPreferences::default()
    );
    release.send(()).unwrap();
    settle(&mut engine);
    assert!(!engine.preferences.store.persisted().contains_key(FIRST));
    assert!(!engine.preferences.suppressed.contains(FIRST));
    engine
        .set_peer_audio_preference(FIRST, new_owner, AudioPreferenceField::Quality, 80)
        .unwrap();
    settle(&mut engine);
    assert_eq!(engine.preferences.accepted(FIRST).quality.revision, 1);
    assert_eq!(engine.preferences.accepted(FIRST).quality.value, 80);
}

#[test]
fn startup_orphans_are_suppressed_before_a_same_identity_is_repaired() {
    let old = AudioPreferences::default()
        .edited(AudioPreferenceField::Quality, 20, 0)
        .unwrap();
    let (store, release, started) = blocked_store(BTreeMap::from([(FIRST.into(), old)]));
    let mut engine = engine(&[], store);
    started.recv_timeout(Duration::from_secs(3)).unwrap();
    engine.state.known_peers.push(peer(FIRST));
    engine.reconcile_preference_peers(None);
    assert_eq!(
        engine.accepted_preferences_for_session(&peer(FIRST)),
        (AudioPreferences::default(), false)
    );
    release.send(()).unwrap();
    settle(&mut engine);
    assert!(!engine.preferences.store.persisted().contains_key(FIRST));
}

#[test]
fn a_failed_write_is_explicitly_retryable_without_tick_retries_or_error_blink() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let calls = Arc::clone(&attempts);
    let store = PreferenceStore::with_test_writer(
        BTreeMap::new(),
        Arc::new(move |_| {
            if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                Err(io::Error::other("Synthetic disk failure"))
            } else {
                Ok(())
            }
        }),
    );
    let mut engine = engine(&[FIRST, SECOND], store);
    let owner = owner(&engine, FIRST);
    engine
        .set_peer_audio_preference(FIRST, owner, AudioPreferenceField::Quality, 55)
        .unwrap();
    settle(&mut engine);
    assert_eq!(
        engine.preference_views()[FIRST].save_state,
        PeerPreferenceSaveState::Failed
    );
    assert_eq!(
        engine.preference_views()[SECOND].save_state,
        PeerPreferenceSaveState::Saved
    );
    assert_eq!(
        engine.preferences.accepted(FIRST),
        AudioPreferences::default()
    );
    let notice_until = engine.peer_notice_until;
    for _ in 0..8 {
        engine.poll_audio_preferences();
    }
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
    assert_eq!(engine.peer_notice_until, notice_until);
    engine.retry_peer_audio_preferences(FIRST, owner).unwrap();
    settle(&mut engine);
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    assert_eq!(engine.preferences.accepted(FIRST).quality.value, 55);
    assert_eq!(
        engine.preference_views()[FIRST].save_state,
        PeerPreferenceSaveState::Saved
    );
    assert!(engine.state.peer_notice.is_none());
}

#[test]
fn transient_orphan_cleanup_retries_without_assigning_an_unrelated_peer_error() {
    let accepted = AudioPreferences::default()
        .edited(AudioPreferenceField::Quality, 70, 0)
        .unwrap();
    let attempts = Arc::new(AtomicUsize::new(0));
    let calls = Arc::clone(&attempts);
    let store = PreferenceStore::with_test_writer(
        BTreeMap::from([
            (FIRST.into(), AudioPreferences::default()),
            (SECOND.into(), accepted),
        ]),
        Arc::new(move |_| {
            if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                Err(io::Error::other("Synthetic prune failure"))
            } else {
                Ok(())
            }
        }),
    );
    let mut engine = engine(&[SECOND], store);
    settle(&mut engine);
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    assert!(engine.state.peer_notice.is_none());
    assert_eq!(
        engine.accepted_preferences_for_session(&peer(SECOND)),
        (accepted, true)
    );
    assert!(!engine.preferences.store.persisted().contains_key(FIRST));
    assert_eq!(
        engine.preference_views()[SECOND].save_state,
        PeerPreferenceSaveState::Saved
    );
}

#[test]
fn persistent_orphan_cleanup_failure_has_bounded_retries_and_keeps_its_tombstone() {
    let accepted = AudioPreferences::default()
        .edited(AudioPreferenceField::Quality, 70, 0)
        .unwrap();
    let attempts = Arc::new(AtomicUsize::new(0));
    let failing = Arc::new(AtomicBool::new(true));
    let calls = Arc::clone(&attempts);
    let fail = Arc::clone(&failing);
    let store = PreferenceStore::with_test_writer(
        BTreeMap::from([
            (FIRST.into(), AudioPreferences::default()),
            (SECOND.into(), accepted),
        ]),
        Arc::new(move |_| {
            calls.fetch_add(1, Ordering::SeqCst);
            if fail.load(Ordering::SeqCst) {
                Err(io::Error::other("Synthetic persistent cleanup failure"))
            } else {
                Ok(())
            }
        }),
    );
    let mut engine = engine(&[SECOND], store);
    settle(&mut engine);
    for _ in 0..8 {
        engine.poll_audio_preferences();
    }
    assert_eq!(attempts.load(Ordering::SeqCst), 4);
    assert!(engine.preferences.suppressed.contains(FIRST));
    assert_eq!(
        engine.preferences.accepted(FIRST),
        AudioPreferences::default()
    );
    assert_eq!(
        engine.preference_views()[SECOND].save_state,
        PeerPreferenceSaveState::Saved
    );
    assert_eq!(
        engine.accepted_preferences_for_session(&peer(SECOND)),
        (accepted, true)
    );
    assert!(engine.state.peer_notice.is_none());
    failing.store(false, Ordering::SeqCst);
    engine
        .set_peer_audio_preference(
            SECOND,
            owner(&engine, SECOND),
            AudioPreferenceField::Quality,
            60,
        )
        .unwrap();
    settle(&mut engine);
    assert!(!engine.preferences.store.persisted().contains_key(FIRST));
    assert_eq!(engine.preferences.accepted(SECOND).quality.value, 60);
    assert!(engine.preferences.store.backing_confirmed());
}

#[test]
fn absent_default_tuple_requires_an_explicit_durable_record() {
    let mut engine = engine(&[FIRST], PreferenceStore::default());
    assert_eq!(
        engine.accepted_preferences_for_session(&peer(FIRST)),
        (AudioPreferences::default(), false)
    );
    let (candidate, _, changed) = engine
        .stage_native_preference_candidate(&peer(FIRST), AudioPreferences::default())
        .unwrap();
    assert!(changed);
    assert_eq!(candidate, AudioPreferences::default());
    assert!(engine.preferences.store.desired().contains_key(FIRST));
    assert!(!engine.accepted_preferences_for_session(&peer(FIRST)).1);
    settle(&mut engine);
    assert_eq!(
        engine.accepted_preferences_for_session(&peer(FIRST)),
        (AudioPreferences::default(), true)
    );
}

#[test]
fn replacement_session_keeps_accepted_policy_while_newer_offline_edit_is_saving() {
    let accepted = AudioPreferences::default()
        .edited(AudioPreferenceField::Quality, 60, 0)
        .unwrap();
    let (store, release, started) = blocked_store(BTreeMap::from([(FIRST.into(), accepted)]));
    let mut engine = engine(&[FIRST], store);
    engine
        .set_peer_audio_preference(
            FIRST,
            owner(&engine, FIRST),
            AudioPreferenceField::Quality,
            20,
        )
        .unwrap();
    started.recv_timeout(Duration::from_secs(3)).unwrap();
    assert_eq!(
        engine.accepted_preferences_for_session(&peer(FIRST)),
        (accepted, false)
    );
    let (candidate, _, changed) = engine
        .stage_native_preference_candidate(&peer(FIRST), accepted)
        .unwrap();
    assert!(!changed);
    assert_eq!(candidate.quality.value, 20);
    release.send(()).unwrap();
    settle(&mut engine);
    assert_eq!(
        engine.accepted_preferences_for_session(&peer(FIRST)),
        (candidate, true)
    );
}

#[test]
fn pending_remote_field_merges_with_inflight_local_field_and_conflicts_do_not_mutate() {
    let (store, release, started) = blocked_store(BTreeMap::new());
    let mut engine = engine(&[FIRST], store);
    engine
        .set_peer_audio_preference(
            FIRST,
            owner(&engine, FIRST),
            AudioPreferenceField::Quality,
            45,
        )
        .unwrap();
    started.recv_timeout(Duration::from_secs(3)).unwrap();
    let remote = AudioPreferences::default()
        .edited(AudioPreferenceField::Protection, 65, 1)
        .unwrap();
    let (merged, _, changed) = engine
        .stage_native_preference_candidate(&peer(FIRST), remote)
        .unwrap();
    assert!(changed);
    assert_eq!((merged.quality.value, merged.protection.value), (45, 65));
    let conflict = AudioPreferences {
        quality: AudioPreferenceRegister {
            value: 99,
            ..merged.quality
        },
        ..merged
    };
    assert!(engine
        .stage_native_preference_candidate(&peer(FIRST), conflict)
        .is_err());
    assert_eq!(engine.preferences.desired(FIRST), merged);
    release.send(()).unwrap();
    settle(&mut engine);
    assert_eq!(engine.preferences.accepted(FIRST), merged);
}

#[test]
fn unreadable_preferences_disable_edits_without_overwriting_or_resetting_routes() {
    let mut engine = engine(&[FIRST], PreferenceStore::default());
    engine.preferences.load_error = Some("Synthetic unreadable file".into());
    assert_eq!(
        engine.preference_views()[FIRST].save_state,
        PeerPreferenceSaveState::Unavailable
    );
    assert!(engine
        .set_peer_audio_preference(
            FIRST,
            owner(&engine, FIRST),
            AudioPreferenceField::Quality,
            50
        )
        .is_err());
    assert!(engine
        .retry_peer_audio_preferences(FIRST, owner(&engine, FIRST))
        .is_err());
    assert!(engine.preferences.store.desired().is_empty());
    assert!(engine.preferences.store.backing_confirmed());
    assert!(!engine.accepted_preferences_for_session(&peer(FIRST)).1);
}

#[test]
fn clearing_a_preference_error_preserves_newer_and_unrelated_peer_notices() {
    let mut engine = engine(&[FIRST, SECOND], PreferenceStore::default());
    engine.preference_error(
        Some(peer(FIRST)),
        &io::Error::other("Synthetic write failure"),
    );
    assert!(engine.state.peer_notice.is_some());
    engine.clear_preference_error(FIRST);
    assert!(engine.state.peer_notice.is_none());

    engine.preference_error(
        Some(peer(FIRST)),
        &io::Error::other("Synthetic write failure"),
    );
    engine.set_peer_notice(
        Some(peer(FIRST)),
        Notice::Error("Network link was interrupted.".into()),
    );
    engine.clear_preference_error(FIRST);
    assert_eq!(
        engine.state.peer_notice.as_ref().unwrap().message,
        Notice::Error("Network link was interrupted.".into())
    );

    engine.preference_error(
        Some(peer(FIRST)),
        &io::Error::other("Synthetic write failure"),
    );
    engine.set_peer_notice(Some(peer(SECOND)), Notice::Info("Disconnected.".into()));
    engine.clear_preference_error(FIRST);
    assert_eq!(engine.state.peer_notice.as_ref().unwrap().peer.id, SECOND);
    assert_eq!(
        engine.state.peer_notice.as_ref().unwrap().message,
        Notice::Info("Disconnected.".into())
    );
}

#[test]
fn failed_offline_save_does_not_pause_the_live_peers_confirmed_preferences() {
    use airbridge_core::{Mode, PairingKey};
    let accepted = AudioPreferences::default()
        .edited(AudioPreferenceField::Quality, 60, 0)
        .unwrap();
    let (release, released) = mpsc::sync_channel(1);
    let (started, started_rx) = mpsc::sync_channel(1);
    let released = Mutex::new(released);
    let store = PreferenceStore::with_test_writer(
        BTreeMap::from([(FIRST.into(), accepted)]),
        Arc::new(move |_| {
            started.send(()).unwrap();
            released
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(3))
                .unwrap();
            Err(io::Error::other("Synthetic offline save failed"))
        }),
    );
    let mut engine = engine(&[FIRST, SECOND], store);
    engine.state.direction = Direction::Paused;
    engine.desired = Some(ConnectionIntent::new(
        "test-link".into(),
        peer(FIRST),
        true,
        true,
    ));
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    let bind = socket.local_addr().unwrap();
    let key = PairingKey::generate().unwrap();
    engine
        .start(
            "test-session".into(),
            Config {
                bind,
                mode: airbridge_core::Mode::Host,
                key: key.clone(),
            },
            socket,
            &peer(FIRST),
        )
        .unwrap();
    let live = Arc::clone(&engine.live.as_ref().unwrap().session);
    assert!(live.pending_audio_preferences().is_none());

    engine
        .set_peer_audio_preference(
            SECOND,
            owner(&engine, SECOND),
            AudioPreferenceField::Quality,
            40,
        )
        .unwrap();
    started_rx.recv_timeout(Duration::from_secs(3)).unwrap();
    assert!(live.pending_audio_preferences().is_none());
    assert!(engine.preferences.storage_gate.is_none());
    assert_eq!(
        engine.accepted_preferences_for_session(&peer(FIRST)),
        (accepted, true)
    );
    release.send(()).unwrap();
    settle(&mut engine);

    assert!(live.pending_audio_preferences().is_none());
    assert_eq!(
        live.audio_preference_snapshot().unwrap().preferences,
        accepted
    );
    assert!(engine.preferences.storage_gate.is_none());
    assert_eq!(
        engine.accepted_preferences_for_session(&peer(FIRST)),
        (accepted, true)
    );
    assert_eq!(
        engine.preference_views()[FIRST].save_state,
        PeerPreferenceSaveState::Saved
    );
    assert_eq!(
        engine.preference_views()[SECOND].save_state,
        PeerPreferenceSaveState::Failed
    );
    assert_eq!(engine.state.peer_notice.as_ref().unwrap().peer.id, SECOND);

    let remote = Session::start(Config {
        bind: "127.0.0.1:0".parse().unwrap(),
        mode: Mode::Join(bind),
        key,
    })
    .unwrap();
    remote
        .configure_audio_preferences(FIRST, LOCAL, AudioPreferences::default(), true)
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    while !remote
        .pending_audio_preferences()
        .is_some_and(|pending| pending.preferences == accepted)
    {
        assert!(
            Instant::now() < deadline,
            "Live A stopped announcing while offline B's write failed"
        );
        engine.poll_audio_preferences();
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn directional_codec_profiles_persist_reopen_and_reject_stale_owners() {
    for (outgoing, incoming) in [
        (SendCodec::Opus, SendCodec::Lc3),
        (SendCodec::Pcm16, SendCodec::Flac),
    ] {
        check_directional_persistence(outgoing, incoming);
    }
}

fn check_directional_persistence(tx: SendCodec, rx: SendCodec) {
    let path = std::env::temp_dir().join(format!(
        "vow-codec-profiles-{}-{}.json",
        std::process::id(),
        airbridge_core::monotonic_ns()
    ));
    let mut engine = engine(
        &[FIRST, SECOND],
        PreferenceStore::load(path.clone()).unwrap(),
    );
    let owner = owner(&engine, FIRST);
    let outgoing = SendCodecPreference {
        codec: tx,
        opus_bitrate_kbps: 128,
        ..Default::default()
    };
    let incoming = SendCodecPreference {
        codec: rx,
        lc3_bitrate_kbps: 64,
        lc3_channels: SendChannels::Stereo,
        ..Default::default()
    };
    assert!(engine
        .set_peer_codec_profile(FIRST, owner + 1, true, incoming)
        .is_err());
    engine
        .set_peer_codec_profile(FIRST, owner, false, outgoing)
        .unwrap();
    engine
        .set_peer_codec_profile(FIRST, owner, true, incoming)
        .unwrap();
    settle(&mut engine);
    let accepted = engine.preferences.accepted(FIRST);
    assert_eq!(accepted.codec_profiles[0].preference, outgoing);
    assert_eq!(accepted.codec_profiles[1].preference, incoming);
    assert_eq!(
        engine.preferences.accepted(SECOND),
        AudioPreferences::default()
    );
    assert!(engine.live.is_none());
    drop(engine);
    let reopened = PreferenceStore::<AudioPreferences>::load(path.clone()).unwrap();
    assert_eq!(reopened.persisted()[FIRST], accepted);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn legacy_sender_profile_migrates_once_and_shared_profile_wins_on_reconnect() {
    assert_legacy_sender_profile_migration(SendCodecPreference {
        codec: SendCodec::Opus,
        opus_bitrate_kbps: 96,
        ..Default::default()
    });
}

#[test]
fn explicit_zero_legacy_sender_profile_migrates_as_a_positive_revision() {
    assert_legacy_sender_profile_migration(SendCodecPreference::default());
}

fn assert_legacy_sender_profile_migration(legacy: SendCodecPreference) {
    let mut engine = engine(&[FIRST], PreferenceStore::default());
    engine.peer_directions.values.insert(
        FIRST.into(),
        PeerAudio {
            send_codec_preference: Some(legacy),
            ..Default::default()
        },
    );
    let make_session = || {
        Arc::new(
            Session::start(Config {
                bind: "127.0.0.1:0".parse().unwrap(),
                mode: airbridge_core::Mode::Host,
                key: airbridge_core::PairingKey::generate().unwrap(),
            })
            .unwrap(),
        )
    };
    let first = make_session();
    first.set_send_codec_preference(legacy).unwrap();
    engine
        .configure_peer_preferences(&first, &peer(FIRST))
        .unwrap();
    settle(&mut engine);
    assert_eq!(
        engine.preferences.accepted(FIRST).codec_profiles[0].preference,
        legacy
    );
    assert!(engine.preferences.accepted(FIRST).codec_profiles[0].revision > 0);
    let updated = SendCodecPreference {
        lc3_bitrate_kbps: 128,
        ..Default::default()
    };
    engine
        .set_peer_codec_profile(FIRST, owner(&engine, FIRST), false, updated)
        .unwrap();
    settle(&mut engine);
    let revision = engine.preferences.accepted(FIRST).codec_profiles[0].revision;
    let reconnected = make_session();
    reconnected.set_send_codec_preference(legacy).unwrap();
    engine
        .configure_peer_preferences(&reconnected, &peer(FIRST))
        .unwrap();
    assert_eq!(reconnected.send_codec_preference(), updated);
    assert_eq!(
        engine.preferences.desired(FIRST).codec_profiles[0].revision,
        revision
    );
    engine.preferences.load_error = Some("Synthetic unreadable preferences".into());
    engine.preferences.store = PreferenceStore::default();
    let fallback = make_session();
    fallback.set_send_codec_preference(legacy).unwrap();
    engine
        .configure_peer_preferences(&fallback, &peer(FIRST))
        .unwrap();
    assert_eq!(fallback.send_codec_preference(), legacy);
    assert_eq!(
        engine.preference_views()[FIRST].save_state,
        PeerPreferenceSaveState::Unavailable
    );
}
