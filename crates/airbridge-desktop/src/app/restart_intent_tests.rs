use super::*;
use crate::connection_intent_store;
use std::{os::unix::fs::DirBuilderExt, path::Path};

struct TestDirectory(PathBuf);

impl TestDirectory {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let base = std::env::temp_dir();
        loop {
            let name = format!(
                "vow-restart-intent-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            );
            let path = base.join(name);
            match fs::DirBuilder::new().mode(0o700).create(&path) {
                Ok(()) => return Self(path),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => panic!("Could not create test directory: {error}"),
            }
        }
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

// Replacing the directory with a regular file also works when tests run as root.
fn interrupt_storage(directory: &Path) {
    fs::rename(directory, directory.with_file_name("original-pairing")).unwrap();
    fs::write(directory, b"temporarily unavailable").unwrap();
}

fn restore_storage(directory: &Path) {
    fs::remove_file(directory).unwrap();
    fs::rename(directory.with_file_name("original-pairing"), directory).unwrap();
}

#[test]
fn repeated_output_choice_skips_only_an_exact_private_receipt() {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};
    use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
    let directory = TestDirectory::new();
    let path = directory.0.join("output-device.json");
    let default = Device {
        name: "fixture-default".into(), label: "Fixture default".into(),
        kind: DeviceKind::Output, is_default: true,
    };
    let wired = Device {
        name: "fixture-wired".into(), is_default: false, ..default.clone()
    };
    let mut e = Engine::with_audio_preferences(directory.0.clone());
    e.select_direction(Direction::Receive);
    e.state.devices = Devices { outputs: vec![default.clone(), wired.clone()], ..Devices::default() };
    assert!(e.live.is_none()); // no real audio route, daemon or device
    let stamp = || {
        let meta = path.metadata().unwrap();
        (meta.dev(), meta.ino(), meta.mtime(), meta.mtime_nsec(), meta.ctime(), meta.ctime_nsec())
    };
    let auto = || DaemonCommand::SetOutput(None);
    let explicit = || DaemonCommand::SetOutput(Some(wired.name.clone()));

    // First intentional Auto choice still establishes the setting on disk.
    assert!(!path.exists());
    e.apply(auto()).unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"null");
    let auto_stamp = stamp();
    e.apply(auto()).unwrap();
    assert_eq!(stamp(), auto_stamp);
    assert_eq!(e.route().0.playback.unwrap().name, default.name);

    e.apply(explicit()).unwrap();
    let bytes = fs::read(&path).unwrap();
    let explicit_stamp = stamp();
    for _ in 0..5 {
        e.apply(explicit()).unwrap();
        assert_eq!(stamp(), explicit_stamp);
        assert_eq!(e.route().0.playback.unwrap().name, wired.name);
    }
    // A known in-memory selection never suppresses repair of missing,
    // corrupt, wrongly permissioned, hard-linked or symbolic-link files.
    fs::remove_file(&path).unwrap();
    e.apply(explicit()).unwrap();
    assert_eq!(fs::read(&path).unwrap(), bytes);
    fs::write(&path, vec![b'x'; bytes.len()]).unwrap();
    e.apply(explicit()).unwrap();
    assert_eq!(fs::read(&path).unwrap(), bytes);
    fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
    e.apply(explicit()).unwrap();
    assert_eq!(path.metadata().unwrap().mode() & 0o7777, 0o600);
    let linked = directory.0.join("linked-fixture");
    fs::hard_link(&path, &linked).unwrap();
    e.apply(explicit()).unwrap();
    assert_eq!(path.metadata().unwrap().nlink(), 1);
    assert_ne!(path.metadata().unwrap().ino(), linked.metadata().unwrap().ino());
    assert_eq!(fs::read(&linked).unwrap(), bytes);
    fs::remove_file(&path).unwrap();
    symlink(&linked, &path).unwrap();
    e.apply(explicit()).unwrap();
    assert!(path.symlink_metadata().unwrap().is_file());
    assert_eq!(fs::read(&path).unwrap(), bytes);
    assert_eq!(fs::read(&linked).unwrap(), bytes);
    let repaired_stamp = stamp();
    e.apply(explicit()).unwrap();
    assert_eq!(stamp(), repaired_stamp);

    // The equality probe must not hang on a replaced FIFO or acknowledge a
    // directory obstruction as a successful persistence operation.
    fs::remove_file(&path).unwrap();
    let fifo = CString::new(path.as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    e.apply(explicit()).unwrap();
    assert_eq!(fs::read(&path).unwrap(), bytes);
    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    assert!(e.apply(explicit()).is_err());
    assert_eq!(e.route().0.playback.unwrap().name, wired.name);
    fs::remove_dir(&path).unwrap();
    e.apply(explicit()).unwrap();
    assert_eq!(fs::read(&path).unwrap(), bytes);

    e.apply(auto()).unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"null");
    assert_eq!(e.route().0.playback.unwrap().name, default.name);
}

fn peer(key_digit: char) -> Peer {
    Peer {
        id: key_digit.to_string().repeat(64),
        // Matching display names make selecting by name fail this test.
        name: "Living room".into(),
        kind: PeerKind::Android,
    }
}

fn engine(directory: &Path, known: &[Peer]) -> Engine {
    Engine {
        pairing_directory: Some(directory.to_owned()),
        state: DaemonSnapshot {
            known_peers: known.to_vec(),
            ..Default::default()
        },
        ..Default::default()
    }
}

#[test]
fn only_the_established_remembered_selection_survives_a_restart() {
    let dir = TestDirectory::new();
    let (first, selected) = (peer('a'), peer('b'));
    let known = [first.clone(), selected.clone()];
    let mut original = engine(&dir.0, &known);
    original.restore_active_peer(Instant::now()).unwrap();
    assert!(original.desired.is_none());

    original.desired = Some(ConnectionIntent::new(
        "old-session".into(),
        selected.clone(),
        true,
        false,
    ));
    original.remember_established_peer(&selected.id).unwrap();
    assert_eq!(connection_intent_store::load(&dir.0).unwrap(), None);

    original.desired.as_mut().unwrap().remembered = true;
    original.remember_established_peer(&selected.id).unwrap();
    assert_eq!(connection_intent_store::load(&dir.0).unwrap(), None);
    original.desired.as_mut().unwrap().accepted_by_both = true;
    original.remember_established_peer(&first.id).unwrap();
    assert_eq!(connection_intent_store::load(&dir.0).unwrap(), None);
    original.remember_established_peer(&selected.id).unwrap();
    assert_eq!(
        connection_intent_store::load(&dir.0).unwrap(),
        Some(selected.id.clone())
    );
    drop(original);

    let mut restarted = engine(&dir.0, &known);
    restarted.peer_directions.values.insert(
        selected.id.clone(),
        PeerAudio {
            direction: Direction::Receive,
            ..Default::default()
        },
    );
    restarted.restore_active_peer(Instant::now()).unwrap();
    let recovery = restarted.desired.as_ref().unwrap();
    assert_eq!(recovery.view.peer, selected);
    assert_ne!(recovery.view.id, "old-session");
    assert!(
        !recovery.initiator
            && recovery.remembered
            && recovery.accepted_by_both
            && recovery.retry_at.is_some()
    );
    assert_eq!(restarted.state.direction, Direction::Receive);
    assert!(restarted.state.pending.is_none() && restarted.live.is_none());
    assert_eq!(
        restarted.incoming_offer_action(&Offer {
            id: "another-offer".into(),
            device: first,
            remembered: true,
            recovering: true,
        }),
        IncomingOfferAction::RecoveryUnavailable
    );
}

#[test]
fn a_nearby_device_cannot_restore_a_forgotten_identity() {
    let dir = TestDirectory::new();
    let forgotten = peer('c');
    connection_intent_store::save(&dir.0, Some(&forgotten.id)).unwrap();
    let mut restarted = engine(&dir.0, &[peer('d')]);
    restarted.state.peers = vec![forgotten];
    restarted.restore_active_peer(Instant::now()).unwrap();
    assert!(restarted.desired.is_none());
    assert!(restarted.state.pending.is_none());
    assert_eq!(connection_intent_store::load(&dir.0).unwrap(), None);
}

#[test]
fn restoring_a_selection_after_nearby_updates_has_the_same_deadline_in_either_order() {
    let dir = TestDirectory::new();
    let selected = peer('a');
    let other = peer('b');
    let known = [selected.clone(), other.clone()];
    connection_intent_store::save(&dir.0, Some(&selected.id)).unwrap();
    let now = Instant::now();

    for visible in [selected.clone(), other] {
        let mut before = engine(&dir.0, &known);
        before.update_nearby_peers(vec![visible.clone()], now);
        before.restore_active_peer(now).unwrap();

        let mut after = engine(&dir.0, &known);
        after.restore_active_peer(now).unwrap();
        after.update_nearby_peers(vec![visible.clone()], now);

        let first = before.desired.as_ref().unwrap();
        let second = after.desired.as_ref().unwrap();
        assert_eq!(first.view.peer.id, selected.id);
        assert_eq!(first.retry_at, second.retry_at);
        assert_eq!(first.retry_at == Some(now), visible.id == selected.id);
        assert_eq!(first.retry_delay, second.retry_delay);
    }
}

#[test]
fn readiness_during_a_hold_preserves_the_deadline_and_the_flap_floor() {
    let now = Instant::now();
    let hold_end = now + SOFT_RECOVERY_WINDOW;
    let mut desired = ConnectionIntent::new("restoring".into(), peer('b'), false, true);
    desired.schedule(now, SOFT_RECOVERY_WINDOW);
    assert!(desired.retry_at.unwrap() > hold_end);
    desired.peer_available_at(hold_end);
    assert_eq!(desired.retry_at, Some(hold_end));

    desired.last_nearby_retry = Some(hold_end);
    desired.schedule(hold_end, Duration::ZERO);
    desired.peer_available_at(hold_end + Duration::from_millis(20));
    assert_eq!(desired.retry_at, Some(hold_end + FIRST_RECOVERY_RETRY));

    desired.connected(hold_end);
    desired.peer_available_at(hold_end);
    assert!(desired.retry_at.is_none());
}

#[test]
fn rediscovering_the_selected_peer_makes_an_idle_retry_due_once() {
    let dir = TestDirectory::new();
    let (selected, other) = (peer('a'), peer('b'));
    connection_intent_store::save(&dir.0, Some(&selected.id)).unwrap();
    let mut running = engine(&dir.0, &[selected.clone(), other.clone()]);
    let now = Instant::now();
    running.restore_active_peer(now).unwrap();
    let deadline = running.desired.as_ref().unwrap().retry_at;
    assert!(deadline.unwrap() > now);

    running.update_nearby_peers(vec![other.clone()], now);
    assert_eq!(running.desired.as_ref().unwrap().retry_at, deadline);
    running.update_nearby_peers(vec![selected.clone()], now);
    assert_eq!(running.desired.as_ref().unwrap().retry_at, Some(now));

    // A failed attempt backs off even if the same peer stays visible.
    let desired = running.desired.as_mut().unwrap();
    desired.last_nearby_retry = Some(now);
    desired.schedule(now, Duration::ZERO);
    let next = running.desired.as_ref().unwrap().retry_at;
    running.update_nearby_peers(vec![selected.clone(), other], now);
    assert_eq!(running.desired.as_ref().unwrap().retry_at, next);

    running.state.pending = Some(Pending {
        id: "incoming".into(),
        device: selected.clone(),
        direction: OfferDirection::Incoming,
    });
    running.update_nearby_peers(vec![], now);
    running.update_nearby_peers(vec![selected.clone()], now);
    assert_eq!(running.desired.as_ref().unwrap().retry_at, next);
    assert!(!running.try_recovery(next.unwrap()));

    // A new discovery edge immediately after a failed nearby retry stays rate-limited.
    running.state.pending = None;
    let shortly_after = now + Duration::from_millis(10);
    running.update_nearby_peers(vec![], shortly_after);
    running.update_nearby_peers(vec![selected], shortly_after);
    assert_eq!(
        running.desired.as_ref().unwrap().retry_at,
        Some(now + FIRST_RECOVERY_RETRY)
    );
}

#[test]
fn stale_disconnect_preserves_selection_but_current_disconnect_cancels_recovery() {
    let dir = TestDirectory::new();
    let known = [peer('a')];
    connection_intent_store::save(&dir.0, Some(&known[0].id)).unwrap();
    let mut restarted = engine(&dir.0, &known);
    restarted.restore_active_peer(Instant::now()).unwrap();
    let current_id = restarted.desired.as_ref().unwrap().view.id.clone();
    assert!(restarted
        .apply(DaemonCommand::Disconnect {
            link_id: "obsolete".into()
        })
        .is_err());
    assert_eq!(
        connection_intent_store::load(&dir.0).unwrap(),
        Some(known[0].id.clone())
    );
    restarted
        .apply(DaemonCommand::Disconnect {
            link_id: current_id,
        })
        .unwrap();
    assert!(restarted.desired.is_none());
    let mut next = engine(&dir.0, &known);
    next.restore_active_peer(Instant::now()).unwrap();
    assert!(next.desired.is_none());
}

#[test]
fn a_remote_disconnect_or_rejected_recovery_stays_canceled_after_restart() {
    let dir = TestDirectory::new();
    let known = [peer('a')];
    for remote_closed in [true, false] {
        connection_intent_store::save(&dir.0, Some(&known[0].id)).unwrap();
        let mut restarted = engine(&dir.0, &known);
        restarted.restore_active_peer(Instant::now()).unwrap();
        if remote_closed {
            assert!(restarted.finish_remote_disconnect(Stats {
                remote_disconnected: true,
                ..Stats::default()
            }));
        } else {
            restarted.state.pending = Some(Pending {
                id: "recovery-request".into(),
                device: known[0].clone(),
                direction: OfferDirection::Outgoing,
            });
            restarted.finish_declined_offer(known[0].clone());
        }
        assert!(restarted.desired.is_none());
        let mut next = engine(&dir.0, &known);
        next.restore_active_peer(Instant::now()).unwrap();
        assert!(next.desired.is_none());
    }
}

#[test]
fn a_failed_durable_disconnect_remains_actionable_until_the_retry_succeeds() {
    let dir = TestDirectory::new();
    let config = dir.0.join("pairing");
    fs::create_dir(&config).unwrap();
    let known = [peer('a')];
    connection_intent_store::save(&config, Some(&known[0].id)).unwrap();
    let mut restarted = engine(&config, &known);
    restarted.restore_active_peer(Instant::now()).unwrap();
    let current_id = restarted.desired.as_ref().unwrap().view.id.clone();

    interrupt_storage(&config);
    assert!(restarted
        .apply(DaemonCommand::Disconnect {
            link_id: current_id.clone()
        })
        .is_err());
    assert!(restarted.desired_peer(&known[0].id));
    assert_eq!(
        connection_intent_store::load(&config.with_file_name("original-pairing")).unwrap(),
        Some(known[0].id.clone())
    );

    restore_storage(&config);
    restarted
        .apply(DaemonCommand::Disconnect {
            link_id: current_id,
        })
        .unwrap();
    assert!(restarted.desired.is_none());
    assert_eq!(connection_intent_store::load(&config).unwrap(), None);
}

#[test]
fn a_failed_first_write_can_recover_while_the_link_stays_up() {
    let dir = TestDirectory::new();
    let config = dir.0.join("pairing");
    let known = [peer('d')];
    fs::write(&config, b"temporarily unavailable").unwrap();
    let mut running = engine(&config, &known);
    let mut desired = ConnectionIntent::new("active-link".into(), known[0].clone(), true, true);
    desired.accepted_by_both = true;
    running.desired = Some(desired);
    assert!(running.remember_established_peer(&known[0].id).is_err());

    fs::remove_file(&config).unwrap();
    fs::create_dir(&config).unwrap();
    running.retry_active_peer_write(Instant::now() + Duration::from_secs(60));
    assert_eq!(
        connection_intent_store::load(&config).unwrap(),
        Some(known[0].id.clone())
    );
    let mut restarted = engine(&config, &known);
    restarted.restore_active_peer(Instant::now()).unwrap();
    assert!(restarted.desired_peer(&known[0].id));
}

#[test]
fn remote_erase_retries_without_another_user_action_or_before_orderly_shutdown() {
    let dir = TestDirectory::new();
    let config = dir.0.join("pairing");
    let known = [peer('a')];
    fs::create_dir(&config).unwrap();
    for shutting_down in [false, true] {
        connection_intent_store::save(&config, Some(&known[0].id)).unwrap();
        let mut running = engine(&config, &known);
        running.restore_active_peer(Instant::now()).unwrap();
        interrupt_storage(&config);
        assert!(running.finish_remote_disconnect(Stats {
            remote_disconnected: true,
            ..Stats::default()
        }));
        restore_storage(&config);
        if shutting_down {
            running.flush_active_peer_write(Instant::now()).unwrap();
        } else {
            running.retry_active_peer_write(Instant::now() + Duration::from_secs(60));
        }
        assert_eq!(connection_intent_store::load(&config).unwrap(), None);
    }
}

#[test]
fn failed_remote_erase_and_supersession_never_resurrect_the_previous_peer() {
    let dir = TestDirectory::new();
    let config = dir.0.join("pairing");
    let known = [peer('a'), peer('b')];
    fs::create_dir(&config).unwrap();
    connection_intent_store::save(&config, Some(&known[0].id)).unwrap();
    let mut running = engine(&config, &known);
    running.restore_active_peer(Instant::now()).unwrap();
    interrupt_storage(&config);

    assert!(running.finish_remote_disconnect(Stats {
        remote_disconnected: true,
        ..Stats::default()
    }));
    assert!(running.desired.is_none());
    assert!(running.finish_prior_selection().is_err());
    restore_storage(&config);
    running.finish_prior_selection().unwrap();
    // An intervening restart, before B establishes audio, must not pick A again.
    let mut during_handshake = engine(&config, &known);
    during_handshake
        .restore_active_peer(Instant::now())
        .unwrap();
    assert!(during_handshake.desired.is_none());

    let mut next = ConnectionIntent::new("second-link".into(), known[1].clone(), true, true);
    next.accepted_by_both = true;
    running.desired = Some(next);
    running.remember_established_peer(&known[1].id).unwrap();
    running.retry_active_peer_write(Instant::now() + Duration::from_secs(60));
    assert_eq!(
        connection_intent_store::load(&config).unwrap(),
        Some(known[1].id.clone())
    );
}

#[test]
fn unread_selection_defers_incoming_offers_until_the_selected_identity_is_known() {
    let dir = TestDirectory::new();
    let config = dir.0.join("pairing");
    fs::create_dir(&config).unwrap();
    let known = [peer('a'), peer('b')];
    connection_intent_store::save(&config, Some(&known[0].id)).unwrap();
    let mut restarted = engine(&config, &known);
    let now = Instant::now();
    let offer = |device: &Peer, remembered, recovering| Offer {
        id: "incoming".into(),
        device: device.clone(),
        remembered,
        recovering,
    };

    // Pairings have already been read, but their directory is temporarily offline.
    let offline = dir.0.join("offline");
    fs::rename(&config, &offline).unwrap();
    assert!(restarted.restore_active_peer(now).is_err());
    for device in &known {
        for recovering in [true, false] {
            assert_eq!(
                restarted.incoming_offer_action(&offer(device, true, recovering)),
                IncomingOfferAction::Busy
            );
        }
    }
    assert_eq!(
        restarted.incoming_offer_action(&offer(&known[0], false, true)),
        IncomingOfferAction::RecoveryUnavailable
    );
    assert_eq!(
        restarted.incoming_offer_action(&offer(&peer('c'), true, true)),
        IncomingOfferAction::RecoveryUnavailable
    );
    assert!(restarted.desired.is_none() && restarted.state.pending.is_none());
    assert!(!restarted.retry_active_peer_restore(now));
    assert!(restarted.offer(&known[1].id).is_err());
    assert!(restarted.finish_prior_selection().is_err()); // Cannot durably remove the old marker.
    assert!(restarted.active_peer_restore_retry.is_some());
    assert!(restarted.pending_active_peer_write.is_none());

    fs::rename(offline, &config).unwrap();
    assert!(restarted.retry_active_peer_restore(now + ACTIVE_PEER_STORAGE_RETRY));
    assert_eq!(
        restarted.incoming_offer_action(&offer(&known[0], true, true)),
        IncomingOfferAction::Receive
    );
    assert_eq!(
        restarted.incoming_offer_action(&offer(&known[1], true, true)),
        IncomingOfferAction::RecoveryUnavailable
    );
    assert!(restarted.desired_peer(&known[0].id));
}

#[test]
fn a_new_choice_durably_supersedes_an_unread_selection_before_it_can_retry() {
    let dir = TestDirectory::new();
    let config = dir.0.join("pairing");
    fs::create_dir(&config).unwrap();
    let known = [peer('a'), peer('b')];
    connection_intent_store::save(&config, Some(&known[0].id)).unwrap();
    let mut restarted = engine(&config, &known);
    let now = Instant::now();
    interrupt_storage(&config);
    assert!(restarted.restore_active_peer(now).is_err());
    assert!(restarted.finish_prior_selection().is_err());
    restore_storage(&config);
    restarted.finish_prior_selection().unwrap();
    assert!(!restarted.retry_active_peer_restore(now + ACTIVE_PEER_STORAGE_RETRY));
    assert_eq!(connection_intent_store::load(&config).unwrap(), None);

    let mut next = engine(&config, &known);
    next.restore_active_peer(now).unwrap();
    assert!(next.desired.is_none());
}

#[test]
fn an_empty_or_forgotten_marker_ends_recovery_after_a_read_failure() {
    let dir = TestDirectory::new();
    let config = dir.0.join("pairing");
    fs::create_dir(&config).unwrap();
    let trusted = peer('a');
    let forgotten = peer('b');
    let now = Instant::now();
    for stored in [None, Some(forgotten.id.as_str())] {
        connection_intent_store::save(&config, stored).unwrap();
        let mut restarted = engine(&config, std::slice::from_ref(&trusted));
        interrupt_storage(&config);
        assert!(restarted.restore_active_peer(now).is_err());
        restore_storage(&config);
        assert!(restarted.retry_active_peer_restore(now + ACTIVE_PEER_STORAGE_RETRY));
        assert!(restarted.active_peer_restore_retry.is_none() && restarted.desired.is_none());
        assert_eq!(
            restarted.incoming_offer_action(&Offer {
                id: "recovery".into(),
                device: trusted.clone(),
                remembered: true,
                recovering: true,
            }),
            IncomingOfferAction::RecoveryUnavailable
        );
    }
}

#[test]
fn unreadable_output_holds_restored_receive_until_a_choice_is_saved() {
    let directory = TestDirectory::new();
    let selected = peer('a');
    let mut prefs = PeerDirections::read(directory.0.join("peer-audio.json")).unwrap();
    prefs
        .update(&selected.id, std::slice::from_ref(&selected), |audio| {
            audio.direction = Direction::Receive;
        })
        .unwrap();
    connection_intent_store::save(&directory.0, Some(&selected.id)).unwrap();

    let path = directory.0.join("output-device.json");
    let default = Device {
        name: "system-default".into(),
        label: "Default".into(),
        kind: DeviceKind::Output,
        is_default: true,
    };
    let wired = Device {
        name: "wired-output".into(),
        is_default: false,
        ..default.clone()
    };
    let devices = Devices {
        outputs: vec![default.clone(), wired.clone()],
        ..Default::default()
    };
    for choice in [None, Some(wired.name.clone())] {
        if choice.is_none() {
            fs::write(&path, b"invalid json").unwrap();
        } else {
            fs::remove_file(&path).unwrap();
            std::os::unix::fs::symlink(directory.0.join("missing"), &path).unwrap();
        }
        let mut restored = Engine::with_audio_preferences(directory.0.clone());
        restored.state.known_peers = vec![selected.clone()];
        restored.restore_active_peer(Instant::now()).unwrap();
        restored.update_audio_devices(devices.clone());
        assert_eq!(restored.state.direction, Direction::Receive);
        assert!(
            restored.route().0.playback.is_none(),
            "unreadable saved output must not select the default"
        );
        assert_eq!(restored.route().1, Some(OUTPUT_GUIDANCE));
        assert_eq!(
            restored.state.output_selection_label(),
            "Selected device unavailable"
        );

        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        assert!(restored
            .apply(DaemonCommand::SetOutput(choice.clone()))
            .is_err());
        assert!(restored.route().0.playback.is_none());
        fs::remove_dir(&path).unwrap();
        restored
            .apply(DaemonCommand::SetOutput(choice.clone()))
            .unwrap();
        let expected = choice.as_deref().unwrap_or(&default.name);
        assert_eq!(restored.route().0.playback.unwrap().name, expected);
        let mut reopened = Engine::with_audio_preferences(directory.0.clone());
        reopened.update_audio_devices(devices.clone());
        assert_eq!(reopened.state.output().unwrap().name, expected);
    }
}
