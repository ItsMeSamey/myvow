use super::*;

fn fixture() -> (App, DaemonSnapshot) {
    let peers = [('a', "Phone"), ('b', "Tablet")].map(|(id, name)| Peer {
        id: id.to_string().repeat(64),
        name: name.into(),
        kind: PeerKind::Android,
    });
    let snapshot = DaemonSnapshot {
        listening: true,
        peers: peers.to_vec(),
        known_peers: peers.to_vec(),
        // Existing picker cases exercise explicit LC3, not an unset default.
        saved_audio: peers.iter().map(|peer| (peer.id.clone(), PeerAudio {
            send_codec_preference: Some(SendCodecPreference::default()),
            ..Default::default()
        })).collect(),
        saved_preferences: peers
            .iter()
            .enumerate()
            .map(|(index, peer)| {
                (
                    peer.id.clone(),
                    PeerPreferenceView {
                        owner: index as u64 + 1,
                        local_sender: Some(0),
                        ..Default::default()
                    },
                )
            })
            .collect(),
        ..DaemonSnapshot::default()
    };
    let mut app = App::default();
    app.apply_snapshot(snapshot.clone());
    app.activate(Field::SavedPeerAudio(0));
    (app, snapshot)
}

fn key(app: &mut App, code: KeyCode) {
    app.key(KeyEvent::new(code, KeyModifiers::NONE));
}

#[test]
fn pointer_previews_then_releases_one_peer_bound_command_without_snapback() {
    let (mut app, snapshot) = fixture();
    app.begin_pointer_preference(20, 100);
    app.move_pointer_preference(57, 100);
    assert_eq!(app.peer_playback_priority(), Some(57));
    assert!(app.take_commands().is_empty());
    app.finish_pointer_preference();
    app.finish_pointer_preference();
    assert_eq!(
        app.take_commands(),
        [DaemonCommand::SetPeerAudioPreference {
            peer_id: snapshot.known_peers[0].id.clone(),
            field: AudioPreferenceField::Protection,
            value: 57,
            owner: 1,
        }]
    );
    assert_eq!(app.peer_playback_priority(), Some(57));
    assert_eq!(app.peer_audio_direction(), Direction::Send);
}

#[test]
fn keyboard_applies_priority_without_confirmation_and_coalesces_unsent_values() {
    let (mut keyboard, _) = fixture();
    keyboard.focus(Field::PlaybackPriority);
    key(&mut keyboard, KeyCode::Home);
    let first = keyboard.take_ready_actions(false);
    assert!(matches!(first.as_slice(), [action] if matches!(
        action.command, DaemonCommand::SetPeerAudioPreference { value: 0, .. }
    )));
    key(&mut keyboard, KeyCode::PageUp);
    key(&mut keyboard, KeyCode::PageDown);
    for _ in 0..7 {
        key(&mut keyboard, KeyCode::Right);
    }
    assert_eq!(keyboard.peer_playback_priority(), Some(7));
    assert!(!keyboard.editing_control());
    assert!(keyboard.take_ready_actions(true).is_empty());
    key(&mut keyboard, KeyCode::Tab);
    assert_eq!(keyboard.focus, Field::Home);
    assert!(!keyboard.finish_preference_edit(&first[0]));
    let (mut pointer, _) = fixture();
    pointer.begin_pointer_preference(7, 100);
    pointer.finish_pointer_preference();
    assert_eq!(keyboard.take_commands(), pointer.take_commands());
}

#[test]
fn pending_keyboard_values_follow_their_peer_and_expire_with_its_owner() {
    let (mut app, mut snapshot) = fixture();
    app.focus(Field::PlaybackPriority);
    key(&mut app, KeyCode::PageDown);
    assert_eq!(app.peer_playback_priority(), Some(90));
    key(&mut app, KeyCode::Esc);
    app.activate(Field::SavedPeerAudio(1));
    app.focus(Field::PlaybackPriority);
    key(&mut app, KeyCode::Home);
    snapshot
        .saved_preferences
        .get_mut(&snapshot.known_peers[0].id)
        .unwrap()
        .owner += 1;
    app.apply_snapshot(snapshot.clone());
    let commands = app.take_commands();
    assert_eq!(
        commands,
        [DaemonCommand::SetPeerAudioPreference {
            peer_id: snapshot.known_peers[1].id.clone(),
            field: AudioPreferenceField::Protection,
            value: 0,
            owner: 2,
        }]
    );
    key(&mut app, KeyCode::End);
    key(&mut app, KeyCode::Enter);
    assert!(!app.editing_control());
    assert_eq!(app.take_commands().len(), 1);
}

#[test]
fn a_remote_update_does_not_move_the_local_finger() {
    let (mut app, mut snapshot) = fixture();
    app.begin_pointer_preference(10, 100);
    let next = AudioPreferences::default()
        .edited(AudioPreferenceField::Protection, 80, 1)
        .unwrap();
    let view = snapshot
        .saved_preferences
        .get_mut(&snapshot.known_peers[0].id)
        .unwrap();
    view.desired = next;
    view.persisted = next;
    app.apply_snapshot(snapshot);
    assert_eq!(app.peer_playback_priority(), Some(10));
    app.finish_pointer_preference();
    assert!(matches!(
        app.take_commands().as_slice(),
        [DaemonCommand::SetPeerAudioPreference {
            field: AudioPreferenceField::Protection,
            value: 10,
            owner: 1,
            ..
        }]
    ));
}

#[test]
fn forgetting_replacing_or_leaving_the_peer_cancels_the_edit() {
    for change in 0..3 {
        let (mut app, mut snapshot) = fixture();
        app.begin_pointer_preference(9, 100);
        match change {
            0 => {
                snapshot.known_peers.remove(0);
                app.apply_snapshot(snapshot);
            }
            1 => {
                snapshot
                    .saved_preferences
                    .get_mut(&snapshot.known_peers[0].id)
                    .unwrap()
                    .owner = 99;
                app.apply_snapshot(snapshot);
            }
            _ => app.activate(Field::Home),
        }
        app.finish_pointer_preference();
        assert!(!app.editing_control());
        assert!(app.take_commands().is_empty());
    }
}

#[test]
fn an_old_reply_cannot_clear_a_newer_preview_or_show_a_stale_error() {
    let (mut app, mut snapshot) = fixture();
    app.begin_pointer_preference(50, 100);
    app.finish_pointer_preference();
    let first = app.take_actions().pop().unwrap();
    app.begin_pointer_preference(80, 100);
    app.finish_pointer_preference();
    let second = app.take_actions().pop().unwrap();
    assert!(!app.finish_preference_edit(&first));
    let interim = AudioPreferences::default()
        .edited(AudioPreferenceField::Protection, 50, 1)
        .unwrap();
    snapshot
        .saved_preferences
        .get_mut(&snapshot.known_peers[0].id)
        .unwrap()
        .desired = interim;
    app.apply_snapshot(snapshot.clone());
    assert_eq!(app.peer_playback_priority(), Some(80));
    app.show_action_error(first, "Old request failed".into());
    assert_eq!(app.peer_notices().count(), 0);
    assert_eq!(app.peer_playback_priority(), Some(80));
    assert!(app.finish_preference_edit(&second));
    snapshot
        .saved_preferences
        .get_mut(&snapshot.known_peers[0].id)
        .unwrap()
        .desired = interim
        .edited(AudioPreferenceField::Protection, 80, 1)
        .unwrap();
    app.apply_snapshot(snapshot);
    assert_eq!(app.peer_playback_priority(), Some(80));
}

#[test]
fn cancelled_pointer_and_confirmed_keyboard_steps_are_independent() {
    let (mut app, _) = fixture();
    app.begin_pointer_preference(0, 0);
    assert!(!app.editing_control());
    app.begin_pointer_preference(900, 10);
    assert_eq!(app.peer_playback_priority(), Some(100));
    app.move_pointer_preference(0, 10);
    assert_eq!(app.peer_playback_priority(), Some(0));
    app.cancel_control_edit();
    assert!(app.take_commands().is_empty());
    app.focus(Field::PlaybackPriority);
    key(&mut app, KeyCode::Left);
    key(&mut app, KeyCode::Tab);
    assert_eq!(app.focus, Field::Home);
    assert_eq!(app.peer_playback_priority(), Some(99));
    assert!(matches!(
        app.take_commands().as_slice(),
        [DaemonCommand::SetPeerAudioPreference { value: 99, .. }]
    ));
    app.activate(Field::Home);
    app.focus(Field::Settings);
    key(&mut app, KeyCode::Right);
    assert_eq!(app.focus, Field::Connections);
    key(&mut app, KeyCode::Left);
    assert_eq!(app.focus, Field::Settings);
}

#[test]
fn save_failure_has_a_peer_bound_retry_without_changing_audio_routes() {
    let (mut app, mut snapshot) = fixture();
    let peer_id = snapshot.known_peers[0].id.clone();
    snapshot
        .saved_preferences
        .get_mut(&peer_id)
        .unwrap()
        .save_state = PeerPreferenceSaveState::Failed;
    app.apply_snapshot(snapshot);
    assert!(app.fields().contains(&Field::RetryAudioPreferences));
    app.activate(Field::RetryAudioPreferences);
    assert_eq!(
        app.take_commands(),
        [DaemonCommand::RetryPeerAudioPreferences { peer_id, owner: 1 }]
    );
    assert_eq!(app.peer_audio_direction(), Direction::Send);
}

#[test]
fn unreadable_preferences_do_not_offer_an_inert_slider_or_retry() {
    let (mut app, mut snapshot) = fixture();
    app.begin_pointer_preference(40, 100);
    app.finish_pointer_preference();
    assert_eq!(app.take_commands().len(), 1);
    app.begin_pointer_preference(70, 100);
    snapshot
        .saved_preferences
        .get_mut(&snapshot.known_peers[0].id)
        .unwrap()
        .save_state = PeerPreferenceSaveState::Unavailable;
    app.apply_snapshot(snapshot);
    assert!(!app.editing_control());
    assert!(app.peer_audio_preferences_unavailable());
    assert_eq!(app.peer_playback_priority(), None);
    assert!(!app.fields().iter().any(|field| matches!(
        field,
        Field::PlaybackPriority | Field::RetryAudioPreferences
    )));
    app.finish_pointer_preference();
    assert!(app.take_commands().is_empty());
}

#[test]
fn saved_peer_audio_page_offers_only_playback_priority() {
    use crate::ui::{Hit, View};
    use ratatui::{backend::TestBackend, Terminal};

    let (mut app, snapshot) = fixture();
    let field = AudioPreferenceField::Protection;
    let default = AudioPreferences::default().protection.value;
    let value = if default == 0 { 100 } else { 0 };
    let mut terminal = Terminal::new(TestBackend::new(72, 24)).unwrap();
    let mut view = View::new();
    for _ in 0..app.fields().len() {
        if app.focus == Field::PlaybackPriority {
            break;
        }
        key(&mut app, KeyCode::Tab);
    }
    assert_eq!(app.focus, Field::PlaybackPriority);
    terminal
        .draw(|frame| view.draw(frame, &mut app, &ServiceStatus::default()))
        .unwrap();
    let buffer = terminal.backend().buffer();
    let rendered = (0..buffer.area.height)
        .map(|y| {
            (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!rendered.contains("Sound quality"));
    assert!(rendered.contains("Playback priority"));
    assert!(rendered.contains("Lower latency"));
    assert!(rendered.contains("Fewer dropouts"));
    let (left, row) = (0..buffer.area.height)
        .find_map(|y| {
            (0..buffer.area.width)
                .find(|&x| view.hit_at(x, y) == Some(Hit::Field(Field::PlaybackPriority)))
                .map(|x| (x, y))
        })
        .expect("playback priority bar");
    let right = (left..buffer.area.width)
        .take_while(|&x| view.hit_at(x, row) == Some(Hit::Field(Field::PlaybackPriority)))
        .last()
        .unwrap();
    let (start, extent) = view.preference_offset(left).unwrap();
    let (end, _) = view.preference_offset(right).unwrap();
    assert_eq!((start, end), (0, extent));
    let expected = DaemonCommand::SetPeerAudioPreference {
        peer_id: snapshot.known_peers[0].id.clone(),
        field,
        value,
        owner: 1,
    };
    app.begin_pointer_preference(if value == 0 { end } else { start }, extent);
    app.move_pointer_preference(if value == 0 { start } else { end }, extent);
    assert!(app.take_commands().is_empty());
    app.finish_pointer_preference();
    assert_eq!(app.take_commands(), [expected.clone()]);

    let (mut app, _) = fixture();
    app.focus(Field::PlaybackPriority);
    key(
        &mut app,
        if value == 0 {
            KeyCode::Home
        } else {
            KeyCode::End
        },
    );
    key(&mut app, KeyCode::Enter);
    assert_eq!(app.take_commands(), [expected]);
}

#[test]
fn compact_playback_priority_keeps_both_endpoint_labels_in_view() {
    use crate::ui::{Hit, View};
    use ratatui::{backend::TestBackend, Terminal};

    let (mut app, _) = fixture();
    let field = Field::PlaybackPriority;
    let mut terminal = Terminal::new(TestBackend::new(38, 19)).unwrap();
    let mut view = View::new();
    let service = ServiceStatus::default();
    for _ in 0..app.fields().len() {
        terminal
            .draw(|frame| view.draw(frame, &mut app, &service))
            .unwrap();
        if app.focus == field {
            break;
        }
        key(&mut app, KeyCode::Tab);
    }
    assert_eq!(app.focus, field);
    let buffer = terminal.backend().buffer();
    let title = (0..buffer.area.height)
        .find(|&y| {
            (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
                .contains("Playback priority")
        })
        .expect("focused slider title");
    let bar = title + 1;
    let labels = bar + 1;
    assert!(labels < buffer.area.height);
    let labels_text = (0..buffer.area.width)
        .map(|x| buffer[(x, labels)].symbol())
        .collect::<String>();
    assert!(labels_text.contains("Lower latency"));
    assert!(labels_text.contains("Fewer dropouts"));
    let hit = Hit::Field(field);
    let hit_columns: Vec<_> = (0..buffer.area.width)
        .filter(|&x| view.hit_at(x, bar) == Some(hit))
        .collect();
    let left = *hit_columns.first().expect("slider track");
    let right = *hit_columns.last().unwrap();
    let (start, extent) = view.preference_offset(left).unwrap();
    assert_eq!(start, 0);
    assert_eq!(view.preference_offset(right), Some((extent, extent)));
    assert!((left..=right).all(|x| view.hit_at(x, labels) != Some(hit)));
}

#[test]
fn outgoing_codec_options_are_peer_bound_and_keep_each_codecs_options() {
    let (mut app, mut snapshot) = fixture();
    let peer = snapshot.known_peers[0].id.clone();
    assert!(!app.fields().contains(&Field::PeerOpusSignal));
    for (field, labels) in [
        (Field::PeerSendCodec, vec!["LC3", "Opus"]),
        (
            Field::PeerSendBitrate,
            vec![
                "Auto (adaptive)",
                "Economy · 32 kb/s",
                "Standard · 64 kb/s",
                "High · 96 kb/s",
                "Higher · 128 kb/s",
                "Maximum · 160 kb/s",
            ],
        ),
        (
            Field::PeerSendChannels,
            vec!["Auto", "Mono", "Prefer stereo"],
        ),
        (Field::PeerOpusSignal, vec!["Music", "Voice", "Auto"]),
    ] {
        app.activate(field);
        let Some(Overlay::Picker(picker)) = &app.overlay else {
            panic!("codec picker");
        };
        assert_eq!(
            picker
                .choices
                .iter()
                .map(|choice| choice.label.as_str())
                .collect::<Vec<_>>(),
            labels
        );
        key(&mut app, KeyCode::End);
        key(&mut app, KeyCode::Enter);
        let commands: [DaemonCommand; 1] = app.take_commands().try_into().unwrap();
        let [DaemonCommand::SetPeerCodecProfile {
            peer_id,
            preference,
            incoming: false,
            owner: 1,
        }] = commands
        else {
            panic!("codec command");
        };
        assert_eq!(peer_id, peer);
        // Simulate the daemon's acknowledged snapshot before the next edit.
        snapshot
            .saved_audio
            .entry(peer.clone())
            .or_default()
            .send_codec_preference = Some(preference);
        app.apply_snapshot(snapshot.clone());
    }
    let preference = app.peer_send_codec_preference().unwrap();
    assert_eq!(preference.codec, SendCodec::Opus);
    assert_eq!(preference.opus_bitrate_kbps, 160);
    assert_eq!(preference.opus_channels, SendChannels::Stereo);
    assert_eq!(preference.opus_signal, OpusSignal::Auto);
    assert!(app.fields().contains(&Field::PeerOpusSignal));
    assert_eq!(preference.lc3_bitrate_kbps, 0);
    assert_eq!(preference.lc3_channels, SendChannels::Auto);
    app.activate(Field::PeerSendCodec);
    key(&mut app, KeyCode::Home);
    key(&mut app, KeyCode::Enter);
    let commands = app.take_commands();
    assert!(
        matches!(commands.as_slice(), [DaemonCommand::SetPeerCodecProfile { preference: next, .. }]
        if next.codec == SendCodec::Lc3 && next.opus_bitrate_kbps == 160 && next.opus_channels == SendChannels::Stereo)
    );
    app.activate(Field::PeerSendCodec);
    key(&mut app, KeyCode::Esc);
    assert!(app.take_commands().is_empty());
    app.activate(Field::Home);
    app.activate(Field::SavedPeerAudio(1));
    assert_eq!(
        app.peer_send_codec_preference(),
        Some(SendCodecPreference::default())
    );
}

#[test]
fn outgoing_codec_picker_is_visible_and_usable_by_pointer_and_keyboard() {
    use crate::ui::{Hit, View};
    use ratatui::{backend::TestBackend, Terminal};
    for (width, height, pointer) in [(24, 12, true), (38, 19, false), (72, 24, true)] {
        let (mut app, snapshot) = fixture();
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        let mut view = View::new();
        for field in [
            Field::PeerSendCodec,
            Field::PeerSendBitrate,
            Field::PeerSendChannels,
        ] {
            for _ in 0..app.fields().len() {
                if app.focus == field {
                    break;
                }
                key(&mut app, KeyCode::Tab);
            }
            assert_eq!(app.focus, field);
            terminal
                .draw(|frame| view.draw(frame, &mut app, &ServiceStatus::default()))
                .unwrap();
            let point = (0..height)
                .find_map(|y| {
                    (0..width)
                        .find(|&x| view.hit_at(x, y) == Some(Hit::Field(field)))
                        .map(|x| (x, y))
                })
                .expect("focused codec control visible");
            if pointer {
                let Some(Hit::Field(hit)) = view.hit_at(point.0, point.1) else {
                    unreachable!()
                };
                app.activate(hit);
            } else {
                key(&mut app, KeyCode::Enter);
            }
            key(&mut app, KeyCode::End);
            terminal
                .draw(|frame| view.draw(frame, &mut app, &ServiceStatus::default()))
                .unwrap();
            let Some(Overlay::Picker(picker)) = &app.overlay else {
                panic!("picker");
            };
            let selected = picker.index;
            assert!((0..height)
                .any(|y| (0..width).any(|x| view.hit_at(x, y) == Some(Hit::Choice(selected)))));
            if pointer {
                app.choose(selected);
            } else {
                key(&mut app, KeyCode::Enter);
            }
            assert!(
                matches!(app.take_commands().as_slice(), [DaemonCommand::SetPeerCodecProfile {peer_id, ..}] if peer_id == &snapshot.known_peers[0].id)
            );
        }
    }
}

#[test]
fn rapid_codec_reopen_and_chained_edits_keep_latest_peer_intent() {
    let (mut app, mut snapshot) = fixture();
    let peer = snapshot.known_peers[0].id.clone();
    app.activate(Field::PeerSendCodec);
    app.choose(1);
    let first = app.take_actions().pop().unwrap();
    // Before an acknowledgement, the next picker must use the selected codec.
    app.activate(Field::PeerOpusSignal);
    app.choose(1);
    let second = app.take_actions().pop().unwrap();
    app.activate(Field::PeerOpusSignal);
    let Some(Overlay::Picker(picker)) = &app.overlay else {
        panic!("signal picker");
    };
    assert_eq!(picker.original, Some(1));
    assert_eq!(picker.index, 1);
    key(&mut app, KeyCode::End);
    // An older action reply and an old poll cannot erase the newer Voice choice.
    assert!(!app.finish_codec_edit(&first));
    if let DaemonCommand::SetPeerCodecProfile { preference, .. } = first.command {
        snapshot
            .saved_audio
            .entry(peer.clone())
            .or_default()
            .send_codec_preference = Some(preference);
    }
    app.apply_snapshot(snapshot.clone());
    let Some(Overlay::Picker(picker)) = &app.overlay else {
        panic!("signal picker");
    };
    assert_eq!(picker.original, Some(1));
    assert_eq!(picker.index, 2, "do not reset the user's keyboard cursor");
    assert!(app.finish_codec_edit(&second));
    if let DaemonCommand::SetPeerCodecProfile { preference, .. } = second.command {
        assert_eq!(preference.codec, SendCodec::Opus);
        snapshot
            .saved_audio
            .get_mut(&peer)
            .unwrap()
            .send_codec_preference = Some(preference);
    }
    app.apply_snapshot(snapshot.clone());
    let Some(Overlay::Picker(picker)) = &app.overlay else {
        panic!("signal picker");
    };
    assert_eq!((picker.original, picker.index), (Some(1), 2));
    key(&mut app, KeyCode::Esc);
    app.activate(Field::Home);
    app.activate(Field::SavedPeerAudio(1));
    assert_eq!(
        app.peer_send_codec_preference(),
        Some(SendCodecPreference::default())
    );
}

#[test]
fn codec_pointer_choice_then_enter_reopens_the_same_control_without_route_commands() {
    use crate::ui::{Hit, View};
    use ratatui::{backend::TestBackend, Terminal};
    for (width, height) in [(24, 19), (32, 19), (38, 19), (88, 30)] {
        let (mut app, _) = fixture();
        app.activate(Field::PeerSendCodec);
        app.choose(1);
        app.take_actions();
        app.activate(Field::PeerOpusSignal);
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        let mut view = View::new();
        terminal
            .draw(|frame| view.draw(frame, &mut app, &ServiceStatus::default()))
            .unwrap();
        let point = (0..height)
            .find_map(|y| {
                (0..width)
                    .find(|&x| view.hit_at(x, y) == Some(Hit::Choice(2)))
                    .map(|x| (x, y))
            })
            .unwrap();
        view.set_pointer(Some(point));
        crate::activate_pointer_hit(&mut app, &mut view, Hit::Choice(2));
        assert!(matches!(
            app.take_commands().as_slice(),
            [DaemonCommand::SetPeerCodecProfile { .. }]
        ));
        terminal
            .draw(|frame| view.draw(frame, &mut app, &ServiceStatus::default()))
            .unwrap();
        crate::dispatch_key(
            &mut app,
            &mut view,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        );
        assert!(app.take_commands().is_empty());
        let Some(Overlay::Picker(picker)) = &app.overlay else {
            panic!("reopen signal");
        };
        assert_eq!(picker.title, "Opus signal");
        assert_eq!(picker.original, Some(2));
    }
}

#[test]
fn outgoing_codec_controls_follow_each_peers_send_intent() {
    let (mut app, _) = fixture();
    assert!(app.fields().contains(&Field::PeerSendCodec));
    app.activate(Field::PeerSend);
    assert!(app.fields().contains(&Field::PeerSend));
    assert!(!app.fields().contains(&Field::PeerSendCodec));
    app.activate(Field::PeerSend);
    assert!(app.fields().contains(&Field::PeerSendCodec));
}

#[test]
fn failed_codec_edit_reconciles_open_picker_without_moving_cursor() {
    let (mut app, _) = fixture();
    app.activate(Field::PeerSendBitrate);
    app.choose(5);
    let action = app.take_actions().pop().unwrap();
    app.activate(Field::PeerSendBitrate);
    key(&mut app, KeyCode::Home);
    app.show_action_error(action, "Could not save codec settings".into());
    let Some(Overlay::Picker(picker)) = &app.overlay else {
        panic!("bitrate picker");
    };
    assert_eq!((picker.original, picker.index), (Some(0), 0));
    assert_eq!(
        app.peer_send_codec_preference().unwrap().lc3_bitrate_kbps,
        0
    );
}

#[test]
fn help_parked_codec_picker_revalidates_send_and_preserves_other_updated_options() {
    let (mut app, mut snapshot) = fixture();
    let peer = snapshot.known_peers[0].id.clone();
    app.activate(Field::PeerSendBitrate);
    app.help();
    snapshot
        .saved_audio
        .entry(peer.clone())
        .or_default()
        .send_codec_preference
        .as_mut().unwrap()
        .lc3_channels = SendChannels::Mono;
    app.apply_snapshot(snapshot.clone());
    app.close_overlay();
    app.choose(5);
    assert!(
        matches!(app.take_commands().as_slice(), [DaemonCommand::SetPeerCodecProfile { preference, .. }]
        if preference.lc3_channels == SendChannels::Mono && preference.lc3_bitrate_kbps == 160)
    );
    app.activate(Field::PeerSendBitrate);
    app.help();
    app.activate(Field::PeerSend);
    // Toggle feedback closes an invalid outgoing picker when Help returns.
    app.close_overlay();
    app.choose(0);
    assert!(!app
        .take_commands()
        .iter()
        .any(|command| matches!(command, DaemonCommand::SetPeerCodecProfile { .. })));
}

#[test]
fn stationary_pointer_does_not_retarget_after_a_codec_picker_disappears() {
    use crate::ui::{Hit, View};
    use ratatui::{backend::TestBackend, Terminal};
    let (mut app, mut snapshot) = fixture();
    let peer = snapshot.known_peers[0].id.clone();
    app.activate(Field::PeerSendBitrate);
    let mut terminal = Terminal::new(TestBackend::new(38, 19)).unwrap();
    let mut view = View::new();
    terminal
        .draw(|frame| view.draw(frame, &mut app, &ServiceStatus::default()))
        .unwrap();
    let original = snapshot.clone();
    let mut choices = Vec::new();
    for y in 0..19 {
        for x in 0..38 {
            if matches!(view.hit_at(x, y), Some(Hit::Choice(_))) {
                choices.push((x, y));
            }
        }
    }
    snapshot.saved_audio.entry(peer).or_default().direction = Direction::Receive;
    app.apply_snapshot(snapshot.clone());
    terminal
        .draw(|frame| view.draw(frame, &mut app, &ServiceStatus::default()))
        .unwrap();
    let point = choices
        .into_iter()
        .find(|&(x, y)| matches!(view.hit_at(x, y), Some(Hit::Field(_))))
        .expect("a former picker choice overlaps an unrelated page action");
    // Reproduce the real mouse event before the daemon removes the picker.
    app.apply_snapshot(original);
    app.activate(Field::PeerSendBitrate);
    terminal
        .draw(|frame| view.draw(frame, &mut app, &ServiceStatus::default()))
        .unwrap();
    assert!(matches!(
        view.hit_at(point.0, point.1),
        Some(Hit::Choice(_))
    ));
    view.set_pointer(Some(point));
    app.apply_snapshot(snapshot);
    terminal
        .draw(|frame| view.draw(frame, &mut app, &ServiceStatus::default()))
        .unwrap();
    assert!(app.overlay.is_none());
    assert!(
        view.hovered_hit().is_none(),
        "a stationary pointer must not acquire an unrelated action"
    );
    let fresh = (0..19)
        .find_map(|y| {
            (0..38)
                .find(|&x| view.hit_at(x, y) == Some(Hit::Field(Field::PeerSend)))
                .map(|x| (x, y))
        })
        .unwrap();
    view.set_pointer(Some(fresh));
    assert!(view.hovered_hit() == Some(Hit::Field(Field::PeerSend)));
}

#[test]
fn outgoing_quality_uses_auto_and_horizontal_keys_keep_peer_bound_choices() {
    let (mut app, snapshot) = fixture();
    assert_eq!(app.peer_send_codec_labels().unwrap().1, "Auto (adaptive)");
    for field in [
        Field::PeerSendCodec,
        Field::PeerSendBitrate,
        Field::PeerSendChannels,
        Field::PeerOpusSignal,
    ] {
        app.activate(field);
        let Some(Overlay::Picker(picker)) = &app.overlay else {
            panic!("codec picker");
        };
        let initial = picker.index;
        key(&mut app, KeyCode::Right);
        let Some(Overlay::Picker(picker)) = &app.overlay else {
            panic!("codec picker");
        };
        assert_eq!(picker.index, initial + 1);
        key(&mut app, KeyCode::Left);
        let Some(Overlay::Picker(picker)) = &app.overlay else {
            panic!("codec picker");
        };
        assert_eq!(picker.index, initial);
        key(&mut app, KeyCode::Right);
        key(&mut app, KeyCode::Enter);
        assert!(
            matches!(app.take_commands().as_slice(), [DaemonCommand::SetPeerCodecProfile { peer_id, .. }] if peer_id == &snapshot.known_peers[0].id)
        );
        app.activate(field);
        let Some(Overlay::Picker(picker)) = &app.overlay else {
            panic!("reopened codec picker");
        };
        assert_eq!(picker.index, initial + 1);
        key(&mut app, KeyCode::Esc);
    }
}

#[test]
fn incoming_codec_choices_are_independent_and_replaced_peer_owner_clears_drafts() {
    let (mut app, mut snapshot) = fixture();
    let peer = snapshot.known_peers[0].id.clone();
    snapshot
        .saved_audio
        .entry(peer.clone())
        .or_default()
        .direction = Direction::Duplex;
    connected_codec_peer(&mut snapshot);
    app.apply_snapshot(snapshot.clone());
    app.activate(Field::PeerAudio);
    app.activate(Field::PeerReceiveCodec);
    key(&mut app, KeyCode::Right);
    key(&mut app, KeyCode::Enter);
    let action = app.take_actions().pop().unwrap();
    assert!(
        matches!(&action.command, DaemonCommand::SetPeerCodecProfile { peer_id, incoming: true, owner: 1, preference } if peer_id == &peer && preference.codec == SendCodec::Opus)
    );
    assert_eq!(
        app.peer_codec_preference(true).unwrap().codec,
        SendCodec::Opus
    );
    assert_eq!(
        app.peer_codec_preference(false).unwrap().codec,
        SendCodec::Lc3
    );
    app.activate(Field::PeerReceiveBitrate);
    key(&mut app, KeyCode::End);
    key(&mut app, KeyCode::Enter);
    let newer = app.take_actions().pop().unwrap();
    assert!(!app.finish_codec_edit(&action));
    assert_eq!(
        app.peer_codec_preference(true).unwrap().opus_bitrate_kbps,
        160
    );
    snapshot.saved_preferences.get_mut(&peer).unwrap().owner = 3;
    app.apply_snapshot(snapshot);
    assert!(!app.finish_codec_edit(&newer));
    assert!(app.peer_incoming_codec_unset());
}

#[test]
fn incoming_codec_controls_remain_pointer_accessible_in_compact_and_full_layouts() {
    use crate::ui::{Hit, View};
    use ratatui::{backend::TestBackend, Terminal};
    for (width, height) in [(24, 12), (72, 24)] {
        let (mut app, mut snapshot) = fixture();
        let peer = snapshot.known_peers[0].id.clone();
        snapshot
            .saved_audio
            .entry(peer.clone())
            .or_default()
            .direction = Direction::Duplex;
        connected_codec_peer(&mut snapshot);
        app.apply_snapshot(snapshot);
        app.activate(Field::PeerAudio);
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        let mut view = View::new();
        for field in [
            Field::PeerReceiveCodec,
            Field::PeerReceiveBitrate,
            Field::PeerReceiveChannels,
            Field::PeerReceiveOpusSignal,
        ] {
            for _ in 0..app.fields().len() {
                if app.focus == field {
                    break;
                }
                key(&mut app, KeyCode::Tab);
            }
            assert_eq!(app.focus, field);
            terminal
                .draw(|frame| view.draw(frame, &mut app, &ServiceStatus::default()))
                .unwrap();
            assert!((0..height)
                .any(|y| (0..width).any(|x| view.hit_at(x, y) == Some(Hit::Field(field)))));
            app.activate(field);
            key(&mut app, KeyCode::End);
            terminal
                .draw(|frame| view.draw(frame, &mut app, &ServiceStatus::default()))
                .unwrap();
            let Some(Overlay::Picker(picker)) = &app.overlay else {
                panic!("incoming picker");
            };
            let selected = picker.index;
            assert!((0..height)
                .any(|y| (0..width).any(|x| view.hit_at(x, y) == Some(Hit::Choice(selected)))));
            app.choose(selected);
            assert!(
                matches!(app.take_commands().as_slice(), [DaemonCommand::SetPeerCodecProfile { peer_id, incoming: true, .. }] if peer_id == &peer)
            );
        }
    }
}

fn connected_codec_peer(snapshot: &mut DaemonSnapshot) {
    snapshot.direction = Direction::Duplex;
    snapshot.live = Some(Live {
        id: "codec-link".into(),
        session_id: "codec-session".into(),
        peer_name: "Phone".into(),
        peer: Some(snapshot.known_peers[0].clone()),
        stats: Stats {
            peer: Some("127.0.0.1:1234".parse().unwrap()),
            ..Default::default()
        },
        codec_profiles_supported: true,
        receive_latency: None,
        send_latency: None,
        media: MediaSnapshot::default(),
        media_action_status: MediaActionStatus::default(),
        route_notice: None,
        audio_error: None,
        phase: Phase::Running,
        dropped_frames: 0,
    });
}

#[test]
fn codec_picker_closes_when_saved_peer_owner_changes_and_unknown_writer_is_unavailable() {
    let (mut app, mut snapshot) = fixture();
    let peer = snapshot.known_peers[0].id.clone();
    app.activate(Field::PeerSendCodec);
    key(&mut app, KeyCode::Right);
    snapshot.saved_preferences.get_mut(&peer).unwrap().owner = 9;
    app.apply_snapshot(snapshot.clone());
    assert!(app.overlay.is_none());
    key(&mut app, KeyCode::Enter);
    assert!(app.take_commands().is_empty());
    key(&mut app, KeyCode::Esc);
    snapshot
        .saved_preferences
        .get_mut(&peer)
        .unwrap()
        .local_sender = None;
    app.apply_snapshot(snapshot.clone());
    assert!(app.peer_send_codec_preference().is_none());
    snapshot
        .saved_preferences
        .get_mut(&peer)
        .unwrap()
        .local_sender = Some(0);
    snapshot
        .saved_preferences
        .get_mut(&peer)
        .unwrap()
        .save_state = PeerPreferenceSaveState::Unavailable;
    app.apply_snapshot(snapshot);
    assert!(app.peer_send_codec_preference().is_none());
}

#[test]
fn incoming_profiles_require_connected_capability_but_not_recent_audio() {
    let (mut app, mut snapshot) = fixture();
    let peer = snapshot.known_peers[0].id.clone();
    snapshot.saved_audio.entry(peer).or_default().direction = Direction::Duplex;
    app.apply_snapshot(snapshot.clone());
    assert!(app.peer_incoming_codec_unset());
    assert!(app.peer_codec_labels(true).is_none());
    assert!(!app.peer_incoming_codec_editable());
    connected_codec_peer(&mut snapshot);
    snapshot.live.as_mut().unwrap().codec_profiles_supported = false;
    app.apply_snapshot(snapshot.clone());
    app.activate(Field::PeerAudio);
    assert!(!app.peer_incoming_codec_editable());
    snapshot.live.as_mut().unwrap().codec_profiles_supported = true;
    app.apply_snapshot(snapshot);
    assert!(app.peer_incoming_codec_editable());
    assert!(app.peer_receive_codec_status().is_none());
}

#[test]
fn synced_codec_change_closes_old_codec_specific_picker() {
    let (mut app, mut snapshot) = fixture();
    let peer = snapshot.known_peers[0].id.clone();
    app.activate(Field::PeerSendBitrate);
    key(&mut app, KeyCode::End);
    snapshot
        .saved_audio
        .entry(peer)
        .or_default()
        .send_codec_preference
        .as_mut().unwrap()
        .codec = SendCodec::Opus;
    app.apply_snapshot(snapshot);
    assert!(app.overlay.is_none());
    assert!(app.take_commands().is_empty());
}

#[test]
fn unset_outgoing_codec_shows_opus_and_can_select_explicit_lc3() {
    let (mut app, mut snapshot) = fixture();
    snapshot.saved_audio.clear();
    app.apply_snapshot(snapshot.clone());
    assert_eq!(app.peer_send_codec_preference(), Some(SendCodecPreference::preferred_default()));
    app.activate(Field::PeerSendCodec);
    let Some(Overlay::Picker(picker)) = &app.overlay else { panic!("codec picker"); };
    assert_eq!((picker.original, picker.index), (Some(1), 1));
    key(&mut app, KeyCode::Home);
    key(&mut app, KeyCode::Enter);
    assert!(matches!(app.take_commands().as_slice(), [DaemonCommand::SetPeerCodecProfile { incoming: false, preference, .. }] if preference.codec == SendCodec::Lc3));
    app.activate(Field::Home);
    app.activate(Field::SavedPeerAudio(1));
    assert_eq!(app.peer_send_codec_preference(), Some(SendCodecPreference::preferred_default()));
}

#[test]
fn unset_incoming_codec_uses_current_native_observation_and_keeps_saved_choice() {
    let (mut app, mut snapshot) = fixture();
    let peer = snapshot.known_peers[0].id.clone();
    snapshot.saved_audio.get_mut(&peer).unwrap().direction = Direction::Duplex;
    connected_codec_peer(&mut snapshot);
    snapshot.live.as_mut().unwrap().stats.rx_audio_encoding = Some(airbridge_core::ReceivedAudioEncoding {
        codec: SendCodec::Opus, channels: 2, bitrate_bps: None,
    });
    app.apply_snapshot(snapshot.clone());
    app.activate(Field::PeerAudio);
    assert_eq!(app.peer_codec_preference(true).unwrap().codec, SendCodec::Opus);
    app.activate(Field::PeerReceiveCodec);
    let Some(Overlay::Picker(picker)) = &app.overlay else { panic!("incoming picker"); };
    assert_eq!((picker.original, picker.index), (Some(1), 1));
    key(&mut app, KeyCode::Home);
    key(&mut app, KeyCode::Enter);
    assert!(matches!(app.take_commands().as_slice(), [DaemonCommand::SetPeerCodecProfile { incoming: true, preference, .. }] if preference.codec == SendCodec::Lc3));

    // An observed Opus stream cannot overwrite a positive saved LC3 register.
    app.codec_edits.clear();
    let view = snapshot.saved_preferences.get_mut(&peer).unwrap();
    view.desired = view.desired.edited_codec_profile(1, SendCodecPreference::default(), 0).unwrap();
    app.apply_snapshot(snapshot.clone());
    assert_eq!(app.peer_audio_device().unwrap().id, peer);
    assert_eq!(app.peer_codec_preference(true).unwrap().codec, SendCodec::Lc3);

    // An unpinned active view follows the live peer. Changing that target
    // closes its old picker/page; peer1's own observed Opus is legitimate.
    app.activate(Field::PeerReceiveCodec);
    assert!(matches!(app.overlay, Some(Overlay::Picker(_))));
    snapshot.saved_preferences.get_mut(&peer).unwrap().desired = AudioPreferences::default();
    snapshot.live.as_mut().unwrap().peer = Some(snapshot.known_peers[1].clone());
    app.apply_snapshot(snapshot.clone());
    assert_eq!(app.page, Page::Home);
    assert!(app.overlay.is_none());
    assert_eq!(app.peer_audio_device().unwrap().id, snapshot.known_peers[1].id);
    assert_eq!(app.peer_codec_preference(true).unwrap().codec, SendCodec::Opus);

    // Pin the selected link to peer0 before testing a different live peer's
    // observation. This is a cross-peer negative, not another retarget.
    snapshot.selected = Some(SelectedLink {
        id: "codec-link".into(),
        peer: snapshot.known_peers[0].clone(),
        audio_warning: None,
    });
    app.apply_snapshot(snapshot.clone());
    app.activate(Field::PeerAudio);
    assert_eq!(app.page, Page::PeerAudio);
    assert_eq!(app.peer_audio_device().unwrap().id, peer);
    assert!(app.peer_incoming_codec_unset());
    assert!(!app.peer_incoming_codec_editable());

    // A matching bound peer without an observed encoding retains the unresolved
    // picker; no codec is inferred from another stream.
    snapshot.live.as_mut().unwrap().peer = Some(snapshot.known_peers[0].clone());
    snapshot.live.as_mut().unwrap().stats.rx_audio_encoding = None;
    app.apply_snapshot(snapshot.clone());
    assert_eq!(app.peer_audio_device().unwrap().id, peer);
    assert!(app.peer_incoming_codec_unset());
    assert!(app.peer_incoming_codec_editable());

    {
        use crate::ui::View;
        use ratatui::{backend::TestBackend, Terminal};
        let mut terminal = Terminal::new(TestBackend::new(90, 50)).unwrap();
        let mut view = View::new();
        terminal.draw(|frame| view.draw(frame, &mut app, &ServiceStatus::default())).unwrap();
        let buffer = terminal.backend().buffer();
        let text = (0..buffer.area.height)
            .map(|y| (0..buffer.area.width).map(|x| buffer[(x,y)].symbol()).collect::<String>())
            .collect::<Vec<_>>().join("\n");
        assert!(text.contains("Peer default"));
        assert!(!text.contains("Incoming quality"));
        assert!(!text.contains("Incoming channels"));
    }
    assert!(!app.fields().contains(&Field::PeerReceiveBitrate));
    assert!(!app.fields().contains(&Field::PeerReceiveChannels));
    app.activate(Field::PeerReceiveBitrate);
    assert!(app.overlay.is_none());
    app.activate(Field::PeerReceiveCodec);
    let Some(Overlay::Picker(picker)) = &app.overlay else { panic!("unresolved picker"); };
    assert_eq!(picker.original, None);
    key(&mut app, KeyCode::Esc);
    assert!(app.take_commands().is_empty());
    app.activate(Field::PeerReceiveCodec);
    key(&mut app, KeyCode::Home);
    key(&mut app, KeyCode::Enter);
    assert!(matches!(app.take_commands().as_slice(),
        [DaemonCommand::SetPeerCodecProfile { incoming: true, preference, .. }] if preference.codec == SendCodec::Lc3));
    app.codec_edits.clear();

    // Even a remembered Opus observation is unavailable after unbinding.
    snapshot.live.as_mut().unwrap().stats.rx_audio_encoding = Some(airbridge_core::ReceivedAudioEncoding {
        codec: SendCodec::Opus, channels: 2, bitrate_bps: None,
    });
    snapshot.live.as_mut().unwrap().stats.peer = None;
    app.apply_snapshot(snapshot.clone());
    assert_eq!(app.peer_audio_device().unwrap().id, peer);
    assert!(app.peer_incoming_codec_unset());
    assert!(!app.peer_incoming_codec_editable());
    assert!(app.peer_receive_codec_status().is_none());

    let saved = SendCodecPreference { lc3_bitrate_kbps: 96, ..SendCodecPreference::default() };
    let view = snapshot.saved_preferences.get_mut(&peer).unwrap();
    view.desired = view.desired.edited_codec_profile(1, saved, 0).unwrap();
    app.apply_snapshot(snapshot);
    assert_eq!(app.peer_codec_preference(true), Some(saved));
    assert!(!app.peer_incoming_codec_editable());
}
