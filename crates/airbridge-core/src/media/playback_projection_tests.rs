use super::tests::player;
use super::*;

const EPOCH: [u8; 16] = [1; 16];
const PLAYER: u32 = 42;
const TICK: Duration = Duration::from_millis(10);

fn sender() -> (MediaState, Instant) {
    let sender = MediaState::default();
    sender.bind_peer(Some(EPOCH));
    replace_playback(&sender, MediaPlayback::Playing);
    // Snapshot replacement checks the wall clock. Keep its check before the
    // explicit ACK-based grace boundary even if the test runner pauses.
    (sender, Instant::now() + Duration::from_secs(3600))
}

fn replace_playback(sender: &MediaState, playback: MediaPlayback) {
    let mut row = player(PLAYER, "A");
    row.playback = playback;
    sender.data.lock().unwrap().replace_snapshot(vec![row]);
}

fn offer(
    sender: &MediaState,
    action: MediaAction,
    now: Instant,
    mut send: impl FnMut(u64) -> bool,
) -> u64 {
    let mut id = None;
    sender.transmit(EPOCH, now, |kind, body| {
        assert_eq!(kind, Kind::MediaCommand);
        assert_eq!(body[8..12], PLAYER.to_le_bytes());
        assert_eq!(body[12], action as u8);
        let command_id = u64::from_le_bytes(body[..8].try_into().unwrap());
        id = Some(command_id);
        send(command_id)
    });
    id.expect("command must be offered")
}

fn acknowledge_play(sender: &MediaState, previous: u64, now: Instant) {
    let play = offer(sender, MediaAction::Play, now, |_| true);
    assert!(play > previous);
    acknowledge(sender, play, now);
}

fn acknowledge(sender: &MediaState, id: u64, now: Instant) {
    reply(sender, id, MediaControlResult::Applied, now);
}

fn reply(sender: &MediaState, id: u64, result: MediaControlResult, now: Instant) {
    let mut ack = [result as u8; ACK_BYTES];
    ack[..8].copy_from_slice(&id.to_le_bytes());
    sender.receive_at(Kind::MediaAck, &ack, now);
}

fn provider_pauses(sender: &MediaState) {
    replace_playback(sender, MediaPlayback::Playing);
    replace_playback(sender, MediaPlayback::Paused);
}

fn assert_projection(sender: &MediaState, now: Instant, expected: MediaPlayback) {
    let data = sender.data.lock().unwrap();
    assert_eq!(data.remote.players[0].playback, MediaPlayback::Paused);
    assert_eq!(data.projected_media(now).players[0].playback, expected);
}

#[test]
fn refused_first_pause_does_not_delay_provider_pause_after_play_ack() {
    for replace_during_offer in [true, false] {
        let (sender, now) = sender();
        sender.request(PLAYER, MediaAction::Pause, now).unwrap();
        let press = now + TICK;
        let pause = offer(&sender, MediaAction::Pause, now, |_| {
            if replace_during_offer {
                sender.request(PLAYER, MediaAction::Play, press).unwrap();
            }
            false
        });
        if !replace_during_offer {
            sender.request(PLAYER, MediaAction::Play, press).unwrap();
        }
        let applied = press + TICK;
        acknowledge_play(&sender, pause, applied);
        provider_pauses(&sender);
        assert_projection(&sender, applied + TICK, MediaPlayback::Paused);
        assert_projection(&sender, applied + CONFIRMATION_GRACE, MediaPlayback::Paused);
    }
}

#[test]
fn accepted_pause_send_preserves_projection_even_if_its_retry_is_refused() {
    for retry_refuses in [false, true] {
        let (sender, now) = sender();
        sender.request(PLAYER, MediaAction::Pause, now).unwrap();
        let in_flight = if retry_refuses {
            now + COMMAND_RETRY
        } else {
            now
        };
        let first = retry_refuses.then(|| offer(&sender, MediaAction::Pause, now, |_| true));
        let press = in_flight + TICK;
        let pause = offer(&sender, MediaAction::Pause, in_flight, |_| {
            sender.request(PLAYER, MediaAction::Play, press).unwrap();
            !retry_refuses
        });
        if let Some(first) = first {
            assert_eq!(pause, first);
        }
        let applied = press + TICK;
        acknowledge_play(&sender, pause, applied);
        provider_pauses(&sender);
        assert_projection(&sender, applied + TICK, MediaPlayback::Playing);
        assert_projection(&sender, applied + CONFIRMATION_GRACE, MediaPlayback::Paused);
    }
}

#[test]
fn first_refusal_releases_an_already_acknowledged_projection() {
    let (sender, now) = sender();
    let observer = sender.start_media_event_observer();
    sender.set_media_observer_presentation(observer, true);
    let applied = now + TICK;
    sender.request(PLAYER, MediaAction::Pause, now).unwrap();
    offer(&sender, MediaAction::Pause, now, |pause| {
        sender.request(PLAYER, MediaAction::Play, applied).unwrap();
        replace_playback(&sender, MediaPlayback::Paused);
        acknowledge_play(&sender, pause, applied);
        provider_pauses(&sender);
        assert_projection(&sender, applied + TICK, MediaPlayback::Playing);
        assert!(
            sender
                .wait_media_events(observer, Some(Duration::ZERO))
                .unwrap()
                .media_changed
        );
        false
    });
    assert_projection(&sender, applied + TICK, MediaPlayback::Paused);
    assert!(
        sender
            .wait_media_events(observer, Some(Duration::ZERO))
            .unwrap()
            .media_changed
    );
}

#[test]
fn superseded_ack_preserves_accepted_evidence_without_applying_its_result_twice() {
    let (sender, now) = sender();
    let applied = now + TICK;
    sender.request(PLAYER, MediaAction::Pause, now).unwrap();
    offer(&sender, MediaAction::Pause, now, |pause| {
        sender.request(PLAYER, MediaAction::Play, applied).unwrap();
        acknowledge(&sender, pause, applied);
        acknowledge(&sender, pause, applied);
        assert_eq!(
            sender.data.lock().unwrap().status,
            MediaActionStatus::Pending
        );
        acknowledge_play(&sender, pause, applied);
        provider_pauses(&sender);
        false
    });
    assert_eq!(
        sender.data.lock().unwrap().status,
        MediaActionStatus::Applied
    );
    assert_projection(&sender, applied + TICK, MediaPlayback::Playing);
    assert_projection(&sender, applied + CONFIRMATION_GRACE, MediaPlayback::Paused);
}

#[test]
fn late_first_offer_completion_does_not_restore_a_removed_provider_projection() {
    let (sender, now) = sender();
    let applied = now + TICK;
    sender.request(PLAYER, MediaAction::Pause, now).unwrap();
    offer(&sender, MediaAction::Pause, now, |pause| {
        sender.request(PLAYER, MediaAction::Play, applied).unwrap();
        acknowledge_play(&sender, pause, applied);
        provider_pauses(&sender);
        assert_projection(&sender, applied + TICK, MediaPlayback::Playing);
        sender.data.lock().unwrap().replace_snapshot(Vec::new());
        replace_playback(&sender, MediaPlayback::Paused);
        true
    });
    assert_projection(&sender, applied + TICK, MediaPlayback::Paused);
}

#[test]
fn replacement_chain_resolves_each_pending_playback_offer_by_id() {
    for middle_accepted in [false, true] {
        let (sender, now) = sender();
        let applied = now + TICK * 3;
        sender.request(PLAYER, MediaAction::Pause, now).unwrap();
        offer(&sender, MediaAction::Pause, now, |first_pause| {
            sender
                .request(PLAYER, MediaAction::Play, now + TICK)
                .unwrap();
            offer(&sender, MediaAction::Play, now + TICK, |first_play| {
                assert!(first_play > first_pause);
                sender
                    .request(PLAYER, MediaAction::Pause, now + TICK * 2)
                    .unwrap();
                offer(
                    &sender,
                    MediaAction::Pause,
                    now + TICK * 2,
                    |second_pause| {
                        assert!(second_pause > first_play);
                        sender.request(PLAYER, MediaAction::Play, applied).unwrap();
                        acknowledge_play(&sender, second_pause, applied);
                        provider_pauses(&sender);
                        false
                    },
                );
                assert_projection(&sender, applied + TICK, MediaPlayback::Playing);
                middle_accepted
            });
            assert_projection(&sender, applied + TICK, MediaPlayback::Playing);
            false
        });
        let expected = if middle_accepted {
            MediaPlayback::Playing
        } else {
            MediaPlayback::Paused
        };
        assert_projection(&sender, applied + TICK, expected);
        assert_projection(&sender, applied + CONFIRMATION_GRACE, MediaPlayback::Paused);
    }
}

#[test]
fn refused_first_yielded_offer_does_not_extend_successor_confirmation() {
    let (sender, now) = sender();
    sender.request(PLAYER, MediaAction::PlayPause, now).unwrap();
    sender.request(PLAYER, MediaAction::PlayPause, now).unwrap();
    let yielded = now + COMMAND_TIMEOUT / 2;
    offer(&sender, MediaAction::Pause, now, |pause| {
        acknowledge_play(&sender, pause, yielded);
        provider_pauses(&sender);
        assert_projection(&sender, yielded + TICK, MediaPlayback::Playing);
        false
    });
    assert_projection(&sender, yielded + TICK, MediaPlayback::Paused);
    assert_eq!(
        sender.data.lock().unwrap().status,
        MediaActionStatus::TimedOut
    );
}

#[test]
fn yielded_replacement_preserves_uncertainty_from_its_predecessor() {
    for earlier_accepted in [true, false] {
        for admit_after_yield in [false, true] {
            let (sender, now) = sender();
            replace_playback(&sender, MediaPlayback::Paused);
            let replaced = now + TICK;
            sender.request(PLAYER, MediaAction::Play, now).unwrap();
            let original = offer(&sender, MediaAction::Play, now, |_| {
                sender
                    .request(PLAYER, MediaAction::Pause, replaced)
                    .unwrap();
                earlier_accepted
            });
            let yielded = replaced + COMMAND_TIMEOUT / 2;
            offer(&sender, MediaAction::Pause, replaced, |pause| {
                assert!(pause > original);
                if admit_after_yield {
                    sender.request(PLAYER, MediaAction::Next, replaced).unwrap();
                    let next = offer(&sender, MediaAction::Next, yielded, |_| true);
                    acknowledge(&sender, next, yielded);
                    sender.request(PLAYER, MediaAction::Play, yielded).unwrap();
                } else {
                    sender
                        .request(PLAYER, MediaAction::PlayPause, replaced)
                        .unwrap();
                }
                acknowledge_play(&sender, pause, yielded);
                provider_pauses(&sender);
                assert_projection(&sender, yielded + TICK, MediaPlayback::Playing);
                false
            });
            let expected = if earlier_accepted {
                MediaPlayback::Playing
            } else {
                MediaPlayback::Paused
            };
            assert_projection(&sender, yielded + TICK, expected);
            assert_projection(&sender, yielded + CONFIRMATION_GRACE, MediaPlayback::Paused);
            assert_eq!(
                sender.data.lock().unwrap().status,
                MediaActionStatus::TimedOut
            );
        }
    }
}

#[test]
fn failed_intermediate_preserves_accepted_predecessor_for_admitted_successors() {
    for next_is_queued in [true, false] {
        let (sender, now) = sender();
        replace_playback(&sender, MediaPlayback::Paused);
        sender.request(PLAYER, MediaAction::Play, now).unwrap();
        let original = offer(&sender, MediaAction::Play, now, |_| true);
        let replacement = now + TICK;
        sender
            .request(PLAYER, MediaAction::Pause, replacement)
            .unwrap();
        let pause = offer(&sender, MediaAction::Pause, replacement, |_| true);
        assert!(pause > original);
        if next_is_queued {
            sender
                .request(PLAYER, MediaAction::PlayPause, replacement)
                .unwrap();
        }
        reply(&sender, pause, MediaControlResult::Failed, replacement);
        if !next_is_queued {
            sender
                .request(PLAYER, MediaAction::Play, now + COMMAND_TIMEOUT - TICK)
                .unwrap();
        }
        let applied = if next_is_queued {
            replacement + TICK
        } else {
            now + COMMAND_TIMEOUT + TICK
        };
        acknowledge_play(&sender, pause, applied);
        provider_pauses(&sender);
        assert_projection(&sender, applied + TICK, MediaPlayback::Playing);
        assert_projection(&sender, applied + CONFIRMATION_GRACE, MediaPlayback::Paused);
        let expected = if next_is_queued {
            MediaActionStatus::Failed
        } else {
            MediaActionStatus::Applied
        };
        assert_eq!(sender.data.lock().unwrap().status, expected);
    }
}

#[test]
fn terminal_handoff_cannot_extend_the_original_admission_window() {
    let (sender, now) = sender();
    replace_playback(&sender, MediaPlayback::Paused);
    sender.request(PLAYER, MediaAction::Play, now).unwrap();
    offer(&sender, MediaAction::Play, now, |_| true);
    let replacement = now + TICK;
    sender
        .request(PLAYER, MediaAction::Pause, replacement)
        .unwrap();
    let pause = offer(&sender, MediaAction::Pause, replacement, |_| true);
    reply(&sender, pause, MediaControlResult::Failed, replacement);
    let expired = now + COMMAND_TIMEOUT;
    sender.request(PLAYER, MediaAction::Play, expired).unwrap();
    acknowledge_play(&sender, pause, expired);
    provider_pauses(&sender);
    assert_projection(&sender, expired + TICK, MediaPlayback::Paused);
}

#[test]
fn first_refusal_resolves_an_orphaned_offer_before_or_after_new_admission() {
    for admit_before_refusal in [true, false] {
        let (sender, now) = sender();
        replace_playback(&sender, MediaPlayback::Paused);
        sender.request(PLAYER, MediaAction::Play, now).unwrap();
        let replacement = now + TICK;
        let applied = replacement + TICK;
        let mut failed_pause = 0;
        offer(&sender, MediaAction::Play, now, |original| {
            sender
                .request(PLAYER, MediaAction::Pause, replacement)
                .unwrap();
            failed_pause = offer(&sender, MediaAction::Pause, replacement, |_| true);
            assert!(failed_pause > original);
            reply(
                &sender,
                failed_pause,
                MediaControlResult::Failed,
                replacement,
            );
            if admit_before_refusal {
                sender.request(PLAYER, MediaAction::Play, applied).unwrap();
                acknowledge_play(&sender, failed_pause, applied);
                provider_pauses(&sender);
                assert_projection(&sender, applied + TICK, MediaPlayback::Playing);
            }
            false
        });
        if !admit_before_refusal {
            sender.request(PLAYER, MediaAction::Play, applied).unwrap();
            acknowledge_play(&sender, failed_pause, applied);
            provider_pauses(&sender);
        }
        assert_projection(&sender, applied + TICK, MediaPlayback::Paused);
    }
}

#[test]
fn timing_out_a_refused_intermediate_keeps_prior_accepted_evidence() {
    let (sender, now) = sender();
    replace_playback(&sender, MediaPlayback::Paused);
    sender.request(PLAYER, MediaAction::Play, now).unwrap();
    offer(&sender, MediaAction::Play, now, |_| true);
    let replacement = now + TICK;
    sender
        .request(PLAYER, MediaAction::Pause, replacement)
        .unwrap();
    let pause = offer(&sender, MediaAction::Pause, replacement, |_| {
        sender
            .request(PLAYER, MediaAction::PlayPause, replacement)
            .unwrap();
        false
    });
    let yielded = replacement + COMMAND_TIMEOUT / 2;
    acknowledge_play(&sender, pause, yielded);
    provider_pauses(&sender);
    assert_projection(&sender, yielded + TICK, MediaPlayback::Playing);
    assert_projection(&sender, yielded + CONFIRMATION_GRACE, MediaPlayback::Paused);
    assert_eq!(
        sender.data.lock().unwrap().status,
        MediaActionStatus::TimedOut
    );
}

#[test]
fn cleared_provider_does_not_coalesce_or_confirm_a_request_for_its_replacement() {
    let (sender, now) = sender();
    sender.request(PLAYER, MediaAction::Pause, now).unwrap();
    offer(&sender, MediaAction::Pause, now, |old_pause| {
        sender.data.lock().unwrap().replace_snapshot(Vec::new());
        replace_playback(&sender, MediaPlayback::Playing);
        sender
            .request(PLAYER, MediaAction::Pause, now + TICK)
            .unwrap();
        assert!(
            sender.data.lock().unwrap().outgoing_id > old_pause,
            "re-added player must get a fresh command ID"
        );
        let settled = now + COMMAND_TIMEOUT / 2 + TICK;
        let pause = offer(&sender, MediaAction::Pause, settled, |_| true);
        assert!(pause > old_pause);
        acknowledge(&sender, pause, settled);
        replace_playback(&sender, MediaPlayback::Paused);
        replace_playback(&sender, MediaPlayback::Playing);
        acknowledge(&sender, old_pause, settled + TICK);
        let data = sender.data.lock().unwrap();
        assert_eq!(data.remote.players[0].playback, MediaPlayback::Playing);
        assert_eq!(
            data.projected_media(settled + TICK).players[0].playback,
            MediaPlayback::Playing
        );
        assert_eq!(data.status, MediaActionStatus::Applied);
        true
    });
}

// Append to playback_projection_tests.rs only on the reviewed combined pin.
#[test]
fn deferred_first_offer_settles_playback_uncertainty_after_media_lock_contention() {
    for (sent, acknowledged_before_callback) in [(false, false), (true, false), (false, true)] {
        let (sender, now) = sender();
        sender.request(PLAYER, MediaAction::Pause, now).unwrap();
        let mut held = None;
        let mut pause_id = None;
        let applied = now + TICK;
        sender.try_transmit(EPOCH, now, |kind, command| {
            assert_eq!(kind, Kind::MediaCommand);
            assert_eq!(command[12], MediaAction::Pause as u8);
            let id = u64::from_le_bytes(command[..8].try_into().unwrap());
            pause_id = Some(id);
            sender.request(PLAYER, MediaAction::Play, applied).unwrap();
            if acknowledged_before_callback {
                acknowledge(&sender, id, applied);
            }
            held = Some(sender.data.lock().unwrap());
            sent
        });
        assert_eq!(held.as_ref().unwrap().pending_offers.len(), 1);
        drop(held.take());
        sender.sender_wait_time(applied);
        assert!(sender.data.lock().unwrap().pending_offers.is_empty());
        let mut play_id = None;
        sender.try_transmit(EPOCH, applied, |kind, command| {
            assert_eq!(kind, Kind::MediaCommand);
            assert_eq!(command[12], MediaAction::Play as u8);
            play_id = Some(u64::from_le_bytes(command[..8].try_into().unwrap()));
            true
        });
        let play = play_id.unwrap();
        assert!(play > pause_id.unwrap());
        acknowledge(&sender, play, applied);
        provider_pauses(&sender);
        let expected = if sent || acknowledged_before_callback {
            MediaPlayback::Playing
        } else {
            MediaPlayback::Paused
        };
        assert_projection(&sender, applied + TICK, expected);
        assert_projection(&sender, applied + CONFIRMATION_GRACE, MediaPlayback::Paused);
    }
}
