use super::tests::{frames, player};
use super::*;

fn sender_with_long_rtt() -> (MediaState, Instant) {
    let state = MediaState::default();
    state.bind_peer(Some([1; 16]));
    let probe = Instant::now();
    let now = probe + Duration::from_secs(1);
    state.observe_link(probe, now, None);
    // Settle the empty local publication so wait_time measures command work.
    let [(kind, snapshot)] = frames(&state, now).try_into().unwrap();
    assert_eq!(kind, Kind::MediaSnapshot);
    let mut receipt = [0; SNAPSHOT_RECEIPT_BYTES];
    receipt[..8].copy_from_slice(&snapshot[..8]);
    assert!(state.receive_at(Kind::MediaSnapshotReceipt, &receipt, now));
    state.data.lock().unwrap().replace_snapshot(vec![player(42, "A"), player(43, "B")]);
    (state, now)
}

fn host() -> MediaState {
    let host = MediaState::default();
    host.bind_peer(Some([2; 16]));
    host.publish(vec![player(42, "A")]).unwrap();
    host
}

fn offer(state: &MediaState, at: Instant, accept: bool) -> Vec<u8> {
    let mut bytes = None;
    state.transmit([1; 16], at, |kind, payload| {
        assert_eq!(kind, Kind::MediaCommand);
        assert!(bytes.replace(payload.to_vec()).is_none());
        accept
    });
    bytes.expect("command due")
}

fn applied(sender: &MediaState, bytes: &[u8], at: Instant) {
    let mut ack = [0; ACK_BYTES];
    ack[..8].copy_from_slice(&bytes[..8]);
    ack[8] = MediaControlResult::Applied as u8;
    sender.receive_at(Kind::MediaAck, &ack, at);
}

#[test]
fn a_locally_refused_next_retries_the_same_bytes_after_a_bounded_delay() {
    let (sender, now) = sender_with_long_rtt();
    let host = host();
    sender.request(42, MediaAction::Next, now).unwrap();
    let refused = offer(&sender, now, false);
    assert_eq!(sender.wait_time(now), Duration::from_millis(85));
    let retry = now + Duration::from_millis(85);
    assert!(frames(&sender, retry - Duration::from_nanos(1)).is_empty());
    assert!(host.take(now).is_none());
    let accepted = offer(&sender, retry, true);
    assert_eq!(accepted, refused);
    assert_eq!(sender.wait_time(retry), (COMMAND_TIMEOUT - (retry - now)) / 2);
    for _ in 0..2 {
        host.receive_at(Kind::MediaCommand, &accepted, retry);
    }
    let action = host.take(retry).unwrap();
    assert_eq!((action.player_id, action.action), (42, MediaAction::Next));
    assert!(host.complete_at(action.request_id, MediaControlResult::Applied, retry));
    assert!(host.take(retry).is_none());
    let [(kind, ack)] = frames(&host, retry).try_into().unwrap();
    assert_eq!(kind, Kind::MediaAck);
    sender.receive_at(kind, &ack, retry);
    assert_eq!(sender.data.lock().unwrap().status, MediaActionStatus::Applied);
}

#[test]
fn accepted_command_or_ack_loss_keeps_the_long_rtt_schedule_and_one_claim() {
    for lost_command in [false, true] {
        let (sender, now) = sender_with_long_rtt();
        let host = host();
        sender.request(42, MediaAction::Next, now).unwrap();
        let bytes = offer(&sender, now, true);
        if !lost_command {
            host.receive_at(Kind::MediaCommand, &bytes, now);
            let action = host.take(now).unwrap();
            assert!(host.complete_at(action.request_id, MediaControlResult::Applied, now));
            let [(lost, _)] = frames(&host, now).try_into().unwrap();
            assert_eq!(lost, Kind::MediaAck);
        }
        let retry = now + Duration::from_millis(1500);
        assert_eq!(sender.wait_time(now), retry - now);
        assert!(frames(&sender, retry - Duration::from_nanos(1)).is_empty());
        let copy = offer(&sender, retry, true);
        assert_eq!(copy, bytes);
        host.receive_at(Kind::MediaCommand, &copy, retry);
        if lost_command {
            let action = host.take(retry).unwrap();
            assert!(host.complete_at(action.request_id, MediaControlResult::Applied, retry));
        }
        assert!(host.take(retry).is_none());
        let [(kind, ack)] = frames(&host, retry).try_into().unwrap();
        assert_eq!(kind, Kind::MediaAck);
        sender.receive_at(kind, &ack, retry);
        assert_eq!(sender.data.lock().unwrap().status, MediaActionStatus::Applied);
    }
}

#[test]
fn persistent_refusals_yield_to_other_players_and_to_the_next_ordered_action() {
    let (sender, now) = sender_with_long_rtt();
    sender.request(42, MediaAction::Next, now).unwrap();
    sender.request(42, MediaAction::SeekForward, now).unwrap();
    sender.request(43, MediaAction::Next, now).unwrap();
    let first = offer(&sender, now, false);
    let other = offer(&sender, now, true);
    assert_eq!(&other[8..12], &43u32.to_le_bytes());
    applied(&sender, &other, now);

    for index in 1..=17 {
        let due = now + COMMAND_RETRY * index;
        assert!(frames(&sender, due - Duration::from_nanos(1)).is_empty());
        assert_eq!(offer(&sender, due, false), first);
        assert!(frames(&sender, due).is_empty());
    }
    let handover = now + COMMAND_TIMEOUT / 2;
    assert!(frames(&sender, handover - Duration::from_nanos(1)).is_empty());
    let next = offer(&sender, handover, false);
    assert_eq!(next[12], MediaAction::SeekForward as u8);
    assert_ne!(&next[..8], &first[..8]);
    assert!(sender.data.lock().unwrap().waiting_for_ack.is_empty());
    for index in 1..=17 {
        let due = handover + COMMAND_RETRY * index;
        assert!(frames(&sender, due - Duration::from_nanos(1)).is_empty());
        assert_eq!(offer(&sender, due, false), next);
        assert!(frames(&sender, due).is_empty());
    }
    let expiry = now + COMMAND_TIMEOUT;
    assert!(frames(&sender, expiry).is_empty());
    assert!(frames(&sender, expiry + COMMAND_RETRY).is_empty());
    let data = sender.data.lock().unwrap();
    assert!(data.outbound.is_empty() && data.waiting_for_ack.is_empty());
    assert_eq!(data.status, MediaActionStatus::TimedOut);
}

#[test]
fn an_earlier_accepted_offer_still_accepts_its_ack_during_or_after_a_refusal() {
    for during in [false, true] {
        let (sender, now) = sender_with_long_rtt();
        sender.request(42, MediaAction::Pause, now).unwrap();
        let bytes = offer(&sender, now, true);
        let retry = now + COMMAND_TIMEOUT / 2;
        sender.transmit([1; 16], retry, |kind, copy| {
            assert_eq!((kind, copy), (Kind::MediaCommand, bytes.as_slice()));
            if during {
                applied(&sender, &bytes, retry);
            }
            false
        });
        if !during {
            assert_eq!(sender.wait_time(retry), COMMAND_RETRY);
            let snapshot = sender.data.lock().unwrap().projected_media(retry);
            assert_eq!(snapshot.players[0].playback, MediaPlayback::Paused);
            applied(&sender, &bytes, retry + COMMAND_RETRY / 2);
        }
        assert!(frames(&sender, retry + COMMAND_RETRY).is_empty());
        assert_eq!(sender.data.lock().unwrap().status, MediaActionStatus::Applied);
    }
}

#[test]
fn replacement_or_immediate_ack_inside_the_callback_cannot_rearm_the_old_action() {
    for replace in [true, false] {
        let (sender, now) = sender_with_long_rtt();
        sender.request(42, MediaAction::Pause, now).unwrap();
        let mut old_id = [0; 8];
        sender.transmit([1; 16], now, |kind, old| {
            assert_eq!((kind, old[12]), (Kind::MediaCommand, MediaAction::Pause as u8));
            old_id.copy_from_slice(&old[..8]);
            if replace {
                sender.request(42, MediaAction::Play, now).unwrap();
                false
            } else {
                applied(&sender, old, now);
                true
            }
        });
        if replace {
            let new = offer(&sender, now, true);
            assert_eq!(new[12], MediaAction::Play as u8);
            assert_ne!(&old_id[..], &new[..8]);
            applied(&sender, &new, now);
        }
        assert!(frames(&sender, now + COMMAND_RETRY).is_empty());
        assert_eq!(sender.data.lock().unwrap().status, MediaActionStatus::Applied);
    }
}

#[test]
fn a_first_refusal_after_its_lane_yields_leaves_no_phantom_reply() {
    let (sender, now) = sender_with_long_rtt();
    sender.request(42, MediaAction::Next, now).unwrap();
    sender.request(42, MediaAction::SeekForward, now).unwrap();
    let yielded = now + COMMAND_TIMEOUT / 2;
    sender.transmit([1; 16], now, |_, old| {
        let successor = offer(&sender, yielded, true);
        assert_eq!(successor[12], MediaAction::SeekForward as u8);
        assert_ne!(&old[..8], &successor[..8]);
        applied(&sender, &successor, yielded);
        false
    });
    let data = sender.data.lock().unwrap();
    assert!(data.waiting_for_ack.is_empty() && data.outbound.is_empty());
    assert_eq!(data.status, MediaActionStatus::TimedOut);
}

#[test]
fn an_in_flight_offer_cannot_repeat_or_overwrite_a_newer_link_sample() {
    let (sender, now) = sender_with_long_rtt();
    sender.request(42, MediaAction::Next, now).unwrap();
    let nested_turn = now + Duration::from_millis(40);
    sender.transmit([1; 16], now, |_, _| {
        let observed = now + Duration::from_millis(10);
        sender.observe_link(now, observed, None);
        assert!(sender.wait_time(observed) > Duration::ZERO);
        assert!(frames(&sender, nested_turn).is_empty());
        true
    });
    assert_eq!(sender.data.lock().unwrap().outbound[0].retry_at(), now + Duration::from_millis(28));
    assert_eq!(sender.wait_time(nested_turn), Duration::ZERO);
}
