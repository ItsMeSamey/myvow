use super::tests::{frames, player};
use super::*;

/// Both directions use the same virtual clock. Only selected application packets are dropped.
struct Link {
    publisher: MediaState,
    viewer: MediaState,
    now: Instant,
}

impl Link {
    fn new() -> Self {
        let publisher = MediaState::default();
        let viewer = MediaState::default();
        publisher.bind_peer(Some([1; 16]));
        viewer.bind_peer(Some([2; 16]));
        let sent = Instant::now();
        let now = sent + Duration::from_millis(12);
        for peer in [&publisher, &viewer] {
            peer.observe_link(sent, now, None);
        }
        Self {
            publisher,
            viewer,
            now,
        }
    }

    fn advance(&mut self, milliseconds: usize, mut deliver: impl FnMut(bool, Kind, &[u8]) -> bool) {
        for _ in 0..milliseconds {
            for (from_publisher, sender, receiver) in [
                (true, &self.publisher, &self.viewer),
                (false, &self.viewer, &self.publisher),
            ] {
                for (kind, body) in frames(sender, self.now) {
                    if deliver(from_publisher, kind, &body) {
                        receiver.receive_at(kind, &body, self.now);
                    }
                }
            }
            self.now += Duration::from_millis(1);
        }
    }

    fn establish(&mut self) -> u64 {
        let original = vec![player(7, "Original")];
        self.publisher.publish(original.clone()).unwrap();
        let mut confirmed = None;
        self.advance(120, |from_publisher, kind, body| {
            if !from_publisher && kind == Kind::MediaSnapshotReceipt && missing(body) == 0 {
                confirmed = Some(revision(body));
            }
            true
        });
        assert_eq!(self.players(), original);
        confirmed.expect("viewer confirmed the original revision")
    }

    fn players(&self) -> Vec<MediaPlayer> {
        self.viewer.data.lock().unwrap().remote.players.clone()
    }
}

fn revision(body: &[u8]) -> u64 {
    u64::from_le_bytes(body[..8].try_into().unwrap())
}

fn missing(body: &[u8]) -> u16 {
    assert_eq!(body.len(), 10);
    u16::from_le_bytes(body[8..].try_into().unwrap())
}

fn receipt(revision: u64, missing: u16) -> [u8; 10] {
    let mut bytes = [0; 10];
    bytes[..8].copy_from_slice(&revision.to_le_bytes());
    bytes[8..].copy_from_slice(&missing.to_le_bytes());
    bytes
}

#[test]
fn missing_part_receipt_repairs_only_the_hole_and_keeps_old_controls_visible() {
    let mut link = Link::new();
    let previous = link.establish();
    let current = vec![
        player(7, "New title"),
        player(8, "Second"),
        player(9, "Third"),
        player(10, "Fourth"),
    ];
    link.publisher.publish(current.clone()).unwrap();

    let mut lost = false;
    let mut hole = None;
    for _ in 0..200 {
        link.advance(1, |from_publisher, kind, body| {
            if from_publisher && kind == Kind::MediaSnapshot && body[8] == 1 && !lost {
                lost = true;
                return false;
            }
            if !from_publisher && kind == Kind::MediaSnapshotReceipt && missing(body) == 0b0010 {
                hole = Some(revision(body));
            }
            true
        });
        if hole.is_some() {
            break;
        }
    }
    assert!(lost);
    let revision = hole.expect("viewer identified the missing player");
    assert!(revision > previous);
    assert_eq!(link.players(), vec![player(7, "Original")]);

    let mut repaired = Vec::new();
    let mut confirmed = false;
    link.advance(250, |from_publisher, kind, body| {
        if from_publisher && kind == Kind::MediaSnapshot {
            repaired.push(body[8]);
        }
        if !from_publisher && kind == Kind::MediaSnapshotReceipt && missing(body) == 0 {
            assert_eq!(body, receipt(revision, 0));
            confirmed = true;
        }
        true
    });
    assert_eq!(repaired, [1]);
    assert!(confirmed);
    assert_eq!(link.players(), current);

    // A delayed partial receipt for a completed revision must not restart repairs.
    for _ in 0..2 {
        link.publisher
            .receive_at(Kind::MediaSnapshotReceipt, &receipt(revision, 2), link.now);
    }
    link.advance(950, |from_publisher, kind, _| {
        assert!(!(from_publisher && kind == Kind::MediaSnapshot));
        true
    });
}

#[test]
fn lost_empty_snapshot_or_completion_receipt_converges_before_periodic_refresh() {
    for drop_snapshot in [true, false] {
        let mut link = Link::new();
        let previous = link.establish();
        link.publisher.publish(Vec::new()).unwrap();
        let mut dropped = false;
        let mut sent = 0;
        let mut complete = false;
        link.advance(300, |from_publisher, kind, body| {
            if from_publisher && kind == Kind::MediaSnapshot {
                assert!(revision(body) > previous);
                assert_eq!(&body[8..], &[0, 0]);
                sent += 1;
                if drop_snapshot && !dropped {
                    dropped = true;
                    return false;
                }
            } else if !from_publisher
                && kind == Kind::MediaSnapshotReceipt
                && revision(body) > previous
            {
                assert_eq!(missing(body), 0);
                if !drop_snapshot && !dropped {
                    dropped = true;
                    return false;
                }
                complete = true;
            }
            true
        });
        assert!(dropped && complete);
        assert_eq!(sent, 2);
        assert!(link.players().is_empty());
    }
}

#[test]
fn old_receipts_cannot_complete_a_new_revision_after_its_loss_report_is_dropped() {
    let mut link = Link::new();
    let old = link.establish();
    let latest = vec![player(7, "New"), player(8, "Second"), player(9, "Third")];
    link.publisher.publish(latest.clone()).unwrap();
    let mut lost_part = false;
    let mut lost_receipt = false;
    for _ in 0..160 {
        link.advance(1, |from_publisher, kind, body| {
            if from_publisher && kind == Kind::MediaSnapshot && body[8] == 1 && !lost_part {
                lost_part = true;
                return false;
            }
            if !from_publisher && kind == Kind::MediaSnapshotReceipt && missing(body) == 2 {
                lost_receipt = true;
                return false;
            }
            true
        });
        if lost_receipt {
            break;
        }
    }
    assert!(lost_part && lost_receipt);
    assert_eq!(link.players(), vec![player(7, "Original")]);
    for stale in [receipt(old, 0), receipt(old, 1), receipt(old, 0)] {
        link.publisher
            .receive_at(Kind::MediaSnapshotReceipt, &stale, link.now);
    }
    let mut resumed = Vec::new();
    let mut confirm = false;
    link.advance(400, |from_publisher, kind, body| {
        if from_publisher && kind == Kind::MediaSnapshot {
            assert!(revision(body) > old);
            resumed.push(body[8]);
        }
        if !from_publisher && kind == Kind::MediaSnapshotReceipt && missing(body) == 0 {
            confirm = true;
        }
        true
    });
    assert!(confirm);
    assert_eq!(link.players(), latest);
    assert!(resumed.contains(&1) && resumed.len() <= 2, "{resumed:?}");
}

#[test]
fn weak_link_paces_a_full_sixteen_player_revision_and_repairs_its_top_bit() {
    let mut link = Link::new();
    link.establish();
    link.publisher
        .observe_link(link.now - Duration::from_millis(12), link.now, Some(180));
    let latest: Vec<_> = (1..=MAX_MEDIA_PLAYERS as u32)
        .map(|id| player(id, "Playing"))
        .collect();
    link.publisher.publish(latest.clone()).unwrap();

    let mut first_batch_times = Vec::new();
    let mut hole = false;
    let mut complete = false;
    let mut after_hole = Vec::new();
    for step in 0..3_000 {
        link.advance(1, |from_publisher, kind, body| {
            if from_publisher && kind == Kind::MediaSnapshot {
                let index = usize::from(body[8]);
                if index == first_batch_times.len() {
                    first_batch_times.push(step);
                    if index == MAX_MEDIA_PLAYERS - 1 {
                        return false;
                    }
                } else if hole {
                    after_hole.push(index);
                }
            } else if !from_publisher && kind == Kind::MediaSnapshotReceipt {
                match missing(body) {
                    0x8000 => hole = true,
                    0 => complete = true,
                    _ => {}
                }
            }
            true
        });
        if complete {
            break;
        }
    }
    assert_eq!(first_batch_times.len(), MAX_MEDIA_PLAYERS);
    assert!(
        first_batch_times
            .windows(2)
            .all(|parts| parts[1] - parts[0] >= 20),
        "{first_batch_times:?}"
    );
    assert!(hole && complete);
    assert_eq!(after_hole.last(), Some(&(MAX_MEDIA_PLAYERS - 1)));
    assert!(after_hole.len() <= 2, "{after_hole:?}");
    assert_eq!(link.players(), latest);
}

#[test]
fn position_churn_finishes_the_inflight_revision_and_player_removal_preempts_repair() {
    let mut link = Link::new();
    link.establish();
    let initial = vec![player(7, "Current"), player(8, "Other"), player(9, "Third")];
    let mut latest = initial.clone();
    link.publisher.publish(initial.clone()).unwrap();
    let mut dropped = false;
    for step in 0..200 {
        if step > 0 {
            latest[0].position_ms = Some(11_000 + step);
            link.publisher.publish(latest.clone()).unwrap();
        }
        link.advance(1, |from_publisher, kind, body| {
            if from_publisher && kind == Kind::MediaSnapshot && body[8] == 1 && !dropped {
                dropped = true;
                return false;
            }
            true
        });
        if link.players() == initial {
            break;
        }
    }
    assert!(dropped);
    assert_eq!(link.players(), initial);
    assert_ne!(latest, initial);
    link.advance(180, |_, _, _| true);
    assert_eq!(link.players(), latest);

    latest[0].position_ms = Some(12_000);
    link.publisher.publish(latest).unwrap();
    let mut in_flight = None;
    link.advance(55, |from_publisher, kind, body| {
        if from_publisher && kind == Kind::MediaSnapshot {
            in_flight = Some(revision(body));
            return body[8] == 0;
        }
        true
    });
    let abandoned = in_flight.expect("revision entered repair");
    let permitted = vec![player(7, "Remaining")];
    link.publisher.publish(permitted.clone()).unwrap();
    link.advance(150, |from_publisher, kind, body| {
        if from_publisher && kind == Kind::MediaSnapshot {
            assert!(revision(body) > abandoned);
            assert_eq!(body[9], 1);
        }
        true
    });
    assert_eq!(link.players(), permitted);
}

#[test]
fn confirmed_one_player_updates_and_duplicate_receipts_obey_weak_link_spacing() {
    let mut link = Link::new();
    link.establish();
    let sent = link.now - Duration::from_millis(12);
    for peer in [&link.publisher, &link.viewer] {
        peer.observe_link(sent, link.now, Some(180));
    }
    let mut times = Vec::new();
    let mut latest = Vec::new();
    let mut final_part = Vec::new();
    for step in 0..165 {
        let mut player = player(7, "Changing position");
        player.position_ms = Some(11_001 + step);
        latest = vec![player];
        link.publisher.publish(latest.clone()).unwrap();
        link.advance(1, |from_publisher, kind, body| {
            if from_publisher && kind == Kind::MediaSnapshot {
                times.push(step);
                final_part = body.to_vec();
            }
            true
        });
    }
    link.advance(80, |from_publisher, kind, body| {
        if from_publisher && kind == Kind::MediaSnapshot {
            final_part = body.to_vec();
        }
        true
    });
    assert_eq!(link.players(), latest);
    assert!(times.len() >= 3);
    assert!(
        times.windows(2).all(|pair| pair[1] - pair[0] >= 40),
        "{times:?}"
    );

    let mut replies = Vec::new();
    for step in 0..120 {
        link.viewer
            .receive_at(Kind::MediaSnapshot, &final_part, link.now);
        link.advance(1, |from_publisher, kind, body| {
            if !from_publisher && kind == Kind::MediaSnapshotReceipt {
                assert_eq!(body, receipt(revision(&final_part), 0));
                replies.push(step);
            }
            true
        });
    }
    assert!(!replies.is_empty());
    assert!(
        replies.windows(2).all(|pair| pair[1] - pair[0] >= 40),
        "{replies:?}"
    );
}

#[test]
fn repeated_loss_of_two_parts_uses_one_paced_bitmap_to_repair_both_again() {
    let mut link = Link::new();
    link.establish();
    let original = link.players();
    let latest: Vec<_> = (7..13).map(|id| player(id, "Updated")).collect();
    link.publisher.publish(latest.clone()).unwrap();
    let holes = (1 << 1) | (1 << 4);
    let mut attempts = [0; 6];
    let mut first_bitmap: Option<(u64, Vec<u8>)> = None;
    let mut repeated_at = None;
    let mut first_repairs = Vec::new();
    let mut final_repairs = Vec::new();
    let mut complete = false;
    for step in 0..320 {
        // While the first repair pass is running, repeatedly deliver copies of its
        // receipt, including just after the last scheduled repair left the sender.
        if let Some((first, bytes)) = &first_bitmap {
            if step - first <= 25 {
                for _ in 0..5 {
                    link.publisher
                        .receive_at(Kind::MediaSnapshotReceipt, bytes, link.now);
                }
            }
        }
        link.advance(1, |from_publisher, kind, body| {
            if from_publisher && kind == Kind::MediaSnapshot {
                let index = usize::from(body[8]);
                attempts[index] += 1;
                if attempts[index] > 1 {
                    assert!(matches!(index, 1 | 4), "unexpected repair of {index}");
                }
                if index == 1 || index == 4 {
                    if repeated_at.is_some() {
                        final_repairs.push((index, step));
                        return true;
                    }
                    if let Some((first, _)) = &first_bitmap {
                        if step - first <= 25 {
                            first_repairs.push(index);
                        }
                    }
                    // Lose both holes from the initial and first repair passes. Hold any
                    // subsequent solitary probe until the receiver repeats its own bitmap.
                    return false;
                }
            } else if !from_publisher && kind == Kind::MediaSnapshotReceipt {
                if missing(body) == holes {
                    if first_bitmap.is_none() {
                        first_bitmap = Some((step, body.to_vec()));
                        return true;
                    }
                    if repeated_at.is_none() && attempts[1] >= 2 && attempts[4] >= 2 {
                        repeated_at = Some(step);
                        return true;
                    }
                    return false;
                }
                complete = missing(body) == 0;
            }
            true
        });
        if complete {
            break;
        }
        assert_eq!(link.players(), original);
    }
    assert_eq!(first_repairs, [1, 4]);
    let repeated = repeated_at.expect("receiver repeated its unchanged hole bitmap");
    assert!(repeated - first_bitmap.unwrap().0 >= 30);
    assert!(complete);
    assert_eq!(link.players(), latest);
    let [(first, at), (second, next)] = final_repairs.as_slice() else {
        panic!("expected a single two-part repair pass, got {final_repairs:?}");
    };
    assert_ne!(first, second);
    assert!((8..=20).contains(&(next - at)), "{final_repairs:?}");
}

#[test]
fn silent_link_backs_off_single_part_probes_and_repeated_partial_receipts() {
    let mut link = Link::new();
    link.establish();
    let old = link.players();
    let latest: Vec<_> = (7..13).map(|id| player(id, "Updated")).collect();
    link.publisher.publish(latest).unwrap();
    let mut initial_parts = Vec::new();
    let mut probes = Vec::new();
    let mut reports = Vec::new();
    for ms in 0..12_000 {
        // Keep the known 12ms link estimate current while only the media exchange is stalled.
        if ms % 350 == 0 {
            let sent = link.now - Duration::from_millis(12);
            for peer in [&link.publisher, &link.viewer] {
                peer.observe_link(sent, link.now, None);
            }
        }
        link.advance(1, |from_publisher, kind, body| {
            if from_publisher && kind == Kind::MediaSnapshot {
                if initial_parts.len() < 6 {
                    initial_parts.push(body[8]);
                    return initial_parts.len() == 1;
                }
                probes.push(ms);
                return false;
            }
            if !from_publisher && kind == Kind::MediaSnapshotReceipt {
                assert_eq!(missing(body), 0b11_1110);
                reports.push(ms);
                return false;
            }
            true
        });
    }
    assert_eq!(initial_parts, [0, 1, 2, 3, 4, 5]);
    for stream in [&probes, &reports] {
        assert!((3..=14).contains(&stream.len()), "{stream:?}");
        assert!(
            stream.windows(2).all(|times| times[1] - times[0] >= 30),
            "{stream:?}"
        );
        assert!(
            stream.iter().filter(|&&ms| ms >= 9_000).count() <= 2,
            "{stream:?}"
        );
    }
    assert_eq!(link.players(), old);
}

#[test]
fn acknowledged_titles_stay_off_the_wire_across_playback_and_loss() {
    let mut link = Link::new();
    let title = "Distinctive old track";
    let next_title = "Distinctive new track";
    let other_title = "Other player's song";
    let mut rows = vec![player(7, title), player(9, other_title)];
    rows[0].artist = Some("Artist".into());
    link.publisher.publish(rows.clone()).unwrap();
    let mut titles = [0; 3];
    let mut count = |body: &[u8]| {
        for (total, text) in titles.iter_mut().zip([title, next_title, other_title]) {
            *total += body
                .windows(text.len())
                .filter(|s| *s == text.as_bytes())
                .count();
        }
    };
    link.advance(300, |tx, _, b| {
        if tx {
            count(b)
        }
        true
    });
    for peer in [&link.publisher, &link.viewer] {
        peer.receive_at(Kind::ArtworkCapability, &[0], link.now);
    }
    link.advance(300, |tx, _, b| {
        if tx {
            count(b)
        }
        true
    });
    assert_eq!(link.players(), rows);
    let mut lost_state = false;
    for (position, playback) in [
        (12000, MediaPlayback::Playing),
        (12300, MediaPlayback::Paused),
        (4200, MediaPlayback::Paused),
        (4200, MediaPlayback::Playing),
    ] {
        let current = rows.iter_mut().find(|p| p.id == 7).unwrap();
        current.position_ms = Some(position);
        current.playback = playback;
        rows.reverse();
        link.publisher.publish(rows.clone()).unwrap();
        link.advance(450, |tx, kind, b| {
            if tx {
                count(b);
                if kind == Kind::MediaSnapshotState {
                    assert_eq!(b.len(), STATE_BYTES);
                    if !lost_state {
                        lost_state = true;
                        return false;
                    }
                }
            }
            true
        });
        assert_eq!(link.players(), rows);
    }
    assert!(lost_state);
    rows[0].title = Some(next_title.into());
    rows[0].seek_token = Some(404);
    link.publisher.publish(rows.clone()).unwrap();
    let mut lost_title = false;
    link.advance(600, |tx, _, b| {
        if tx {
            count(b);
            if !lost_title
                && b.windows(next_title.len())
                    .any(|s| s == next_title.as_bytes())
            {
                lost_title = true;
                return false;
            }
        }
        true
    });
    assert!(lost_title);
    assert_eq!(link.players(), rows);
    assert_eq!(titles, [1, 2, 1]);
    link.viewer.bind_peer(Some([3; 16]));
    link.publisher.refresh_after_peer_reauthentication();
    let mut fresh = 0;
    link.advance(500, |tx, _, b| {
        if tx
            && b.windows(next_title.len())
                .any(|s| s == next_title.as_bytes())
        {
            fresh += 1;
        }
        true
    });
    assert_eq!(fresh, 1);
    assert_eq!(link.players(), rows);
}

#[test]
fn changed_seek_tokens_reuse_acknowledged_title_and_artist() {
    let mut link = Link::new();
    let mut row = player(7, "Recurring title");
    row.artist = Some("Recurring artist".into());
    for peer in [&link.publisher, &link.viewer] {
        peer.receive_at(Kind::ArtworkCapability, &[0], link.now);
    }
    link.publisher.publish(vec![row.clone()]).unwrap();
    link.advance(300, |_, _, _| true);
    assert_eq!(link.players(), [row.clone()]);

    // Retiring or restoring seek permission, and moving to another same-label
    // track with a new native identity, all change the token independently of text.
    for token in [None, Some(404), Some(405)] {
        row.seek_token = token;
        link.publisher.publish(vec![row.clone()]).unwrap();
        let mut states = 0;
        link.advance(300, |tx, kind, body| {
            if tx {
                assert!(!matches!(
                    kind,
                    Kind::MediaSnapshot | Kind::MediaSnapshotArtist
                ));
                if kind == Kind::MediaSnapshotState {
                    states += 1;
                    assert_eq!(body.len(), STATE_BYTES);
                    assert_eq!(
                        &body[STATE_BYTES - 4..],
                        &token.unwrap_or_default().to_le_bytes()
                    );
                    for text in ["Recurring title", "Recurring artist"] {
                        assert!(!body.windows(text.len()).any(|part| part == text.as_bytes()));
                    }
                }
            }
            true
        });
        assert_eq!(states, 1);
        assert_eq!(link.players(), [row.clone()]);
    }
}

#[test]
fn artist_capable_legacy_receiver_recovers_after_ignoring_compact_probe() {
    let mut link = Link::new();
    let mut rows = vec![player(8, "Legacy track")];
    link.publisher.publish(rows.clone()).unwrap();
    link.advance(200, |_, _, _| true);
    link.publisher
        .receive_at(Kind::ArtworkCapability, &[0], link.now);
    let mut probes = 0;
    let mut ordinary = 0;
    for pos in [2100, 3200, 4300] {
        rows[0].position_ms = Some(pos);
        link.publisher.publish(rows.clone()).unwrap();
        link.advance(500, |tx, kind, _| {
            if matches!(kind, Kind::MediaStateCapability | Kind::MediaItemCapability) {
                return false;
            }
            if tx && kind == Kind::MediaSnapshotState {
                probes += 1;
                return false;
            }
            if tx && kind == Kind::MediaSnapshot {
                ordinary += 1;
            }
            true
        });
        assert_eq!(link.players(), rows);
    }
    assert_eq!((probes, ordinary), (1, 3));
}

#[test]
fn artwork_recovers_after_asymmetric_authenticated_rebind() {
    const IMAGE: &[u8] = include_bytes!("test-cover.jpg");
    fn advance(
        link: &mut Link,
        milliseconds: usize,
        mut deliver: impl FnMut(bool, Kind, &[u8]) -> bool,
    ) {
        for _ in 0..milliseconds {
            link.advance(1, &mut deliver);
            for (from_publisher, sender, receiver) in [
                (true, &link.publisher, &link.viewer),
                (false, &link.viewer, &link.publisher),
            ] {
                let epoch = sender.data.lock().unwrap().dedup_epoch.unwrap();
                sender.transmit_artwork(epoch, link.now, |kind, body| {
                    if deliver(from_publisher, kind, body) {
                        receiver.receive_at(kind, body, link.now);
                    }
                    true
                });
            }
        }
    }

    let mut link = Link::new();
    let mut track = player(7, "Reauthenticated track");
    track.artist = Some("Generated artist".into());
    link.publisher.publish(vec![track.clone()]).unwrap();
    {
        let mut publisher = link.publisher.data.lock().unwrap();
        let revision = publisher.snapshot_id;
        publisher
            .artwork
            .publish(track.id, Some(IMAGE), revision)
            .unwrap();
    }
    let mut wire_generation = 0;
    let mut final_receipt = Vec::new();
    advance(&mut link, 150, |from_publisher, kind, body| {
        if from_publisher && kind == Kind::Artwork {
            wire_generation = revision(&body[4..12]);
        }
        if !from_publisher
            && kind == Kind::ArtworkReceipt
            && usize::from(u16::from_le_bytes(body[12..14].try_into().unwrap())) == IMAGE.len()
        {
            final_receipt = body.to_vec();
        }
        true
    });
    assert!(wire_generation > 0);
    assert!(!final_receipt.is_empty());
    let before = link
        .viewer
        .data
        .lock()
        .unwrap()
        .artwork
        .complete_generation(track.id);
    assert!(before > 0);

    // A healthy viewer's duplicate announcement and progress update do not
    // retire its acknowledged image or send another copy.
    link.publisher
        .receive_at(Kind::ArtworkCapability, &[0], link.now);
    track.playback = MediaPlayback::Paused;
    track.position_ms = Some(12_000);
    link.publisher.publish(vec![track.clone()]).unwrap();
    advance(&mut link, 500, |_, kind, _| {
        assert_ne!(kind, Kind::Artwork);
        true
    });
    assert_eq!(link.players(), [track.clone()]);
    assert_eq!(
        link.viewer
            .data
            .lock()
            .unwrap()
            .artwork
            .complete_generation(track.id),
        before
    );

    // The joiner expires and rebinds to the same host epoch. The host stays
    // bound to the joiner's unchanged epoch and refreshes after a new Confirm.
    link.viewer.bind_peer(None);
    link.viewer.bind_peer(Some([2; 16]));
    link.publisher.refresh_after_peer_reauthentication();
    assert!(!link
        .publisher
        .receive_at(Kind::ArtworkReceipt, &final_receipt, link.now));
    let expected_revision = link.publisher.data.lock().unwrap().snapshot_id;
    advance(&mut link, 40, |from_publisher, kind, _| {
        assert_ne!(
            kind,
            Kind::Artwork,
            "image must wait for the fresh snapshot receipt"
        );
        from_publisher || kind != Kind::MediaSnapshotReceipt
    });
    let mut restored_chunks = 0;
    advance(&mut link, 500, |from_publisher, kind, body| {
        if from_publisher && kind == Kind::Artwork {
            assert!(revision(&body[4..12]) > wire_generation);
            assert_eq!(revision(&body[12..20]), expected_revision);
            restored_chunks += 1;
        }
        true
    });
    assert_eq!(
        restored_chunks, 2,
        "fresh viewer did not recover its acknowledged cover"
    );
    assert_eq!(link.players(), [track.clone()]);
    let restored = link
        .viewer
        .data
        .lock()
        .unwrap()
        .artwork
        .complete_generation(track.id);
    assert!(restored > before);

    // Even if a local snapshot refresh is simulated with a retained viewer,
    // a replayed JPEG does not flash or change its presentation generation.
    link.publisher.refresh_after_peer_reauthentication();
    advance(&mut link, 500, |_, _, _| true);
    let viewer = link.viewer.data.lock().unwrap();
    assert_eq!(viewer.artwork.get(track.id).as_deref(), Some(IMAGE));
    assert_eq!(viewer.artwork.complete_generation(track.id), restored);
}

#[derive(Default)]
struct ItemTraffic {
    chunks: Vec<Vec<u8>>,
    full_rows: usize,
    compact: usize,
    titles: usize,
    dropped_scope: Option<Vec<u8>>,
}

impl Link {
    fn item_traffic(&mut self, title: &str, legacy: bool, drop_scoped: bool) -> ItemTraffic {
        let mut traffic = ItemTraffic::default();
        for _ in 0..700 {
            for (tx, sender, receiver, epoch) in [
                (true, &self.publisher, &self.viewer, [1; 16]),
                (false, &self.viewer, &self.publisher, [2; 16]),
            ] {
                let mut batch = frames(sender, self.now);
                sender.transmit_artwork(epoch, self.now, |kind, body| {
                    batch.push((kind, body.to_vec()));
                    true
                });
                for (kind, body) in batch {
                    if legacy
                        && matches!(
                            kind,
                            Kind::MediaItemCapability
                                | Kind::MediaItemSnapshot
                                | Kind::MediaItemState
                        )
                    {
                        assert_eq!(
                            kind,
                            Kind::MediaItemCapability,
                            "sent a scoped row to a legacy receiver"
                        );
                        continue;
                    }
                    if tx {
                        let inner = if kind == Kind::MediaItemSnapshot {
                            crate::wire::item_snapshot(&body).unwrap().0
                        } else {
                            kind
                        };
                        match inner {
                            Kind::Artwork => traffic.chunks.push(body.clone()),
                            Kind::MediaSnapshot | Kind::MediaSnapshotArtist => {
                                traffic.full_rows += 1
                            }
                            Kind::MediaSnapshotState => traffic.compact += 1,
                            Kind::MediaItemState => {
                                assert_eq!(body.len(), STATE_BYTES);
                                traffic.compact += 1;
                            }
                            _ => (),
                        }
                        traffic.titles +=
                            usize::from(body.windows(title.len()).any(|p| p == title.as_bytes()));
                        if kind == Kind::MediaItemState
                            && drop_scoped
                            && traffic.dropped_scope.is_none()
                        {
                            traffic.dropped_scope = Some(body);
                            continue;
                        }
                    }
                    receiver.receive_at(kind, &body, self.now);
                }
            }
            self.now += Duration::from_millis(1);
        }
        traffic
    }
}

#[test]
fn confirmed_item_keeps_one_cover_across_seek_loss_return_and_reordered_rows() {
    const IMAGE: &[u8] = include_bytes!("test-cover.jpg");
    let mut link = Link::new();
    let title = "Synthetic same-label track";
    let mut row = player(7, title);
    row.artist = Some("Same artist".into());
    // Negotiate before baselining, as a live session with an idle player would.
    link.item_traffic(title, false, false);
    link.publisher
        .publish_with_items(vec![row.clone()], &[(7, 1)])
        .unwrap();
    {
        let mut data = link.publisher.data.lock().unwrap();
        let rev = data.snapshot_id;
        data.artwork.publish(7, Some(IMAGE), rev).unwrap();
    }
    let initial = link.item_traffic(title, false, false);
    assert_eq!(initial.titles, 1);
    assert_eq!(
        initial.chunks.len(),
        IMAGE.len().div_ceil(MAX_SNAPSHOT_BYTES - artwork::HEADER)
    );
    let read = |link: &Link| {
        let data = link.viewer.data.lock().unwrap();
        (data.artwork.complete_generation(7), data.artwork.get(7))
    };
    let (generation, bytes) = read(&link);
    assert_ne!(generation, 0);
    assert_eq!(bytes.as_deref(), Some(IMAGE));
    let mut delayed = None;
    for (position, token) in [
        (None, None),
        (Some(17000), Some(89)),
        (Some(18000), Some(89)),
    ] {
        row.position_ms = position;
        row.seek_token = token;
        link.publisher
            .publish_with_items(vec![row.clone()], &[(7, 1)])
            .unwrap();
        let sent = link.item_traffic(title, false, delayed.is_none());
        assert_eq!((sent.chunks.len(), sent.titles, sent.full_rows), (0, 0, 0));
        assert!(sent.compact >= 1);
        delayed = delayed.or(sent.dropped_scope);
        assert_eq!(link.players(), [row.clone()]);
        assert_eq!(read(&link), (generation, bytes.clone()));
    }
    // Reuse all public row fields, including the current seek token. Only
    // the confirmed platform item serial distinguishes these tracks.
    assert!(link
        .publisher
        .publish_with_items(vec![row.clone()], &[(7, 2)])
        .unwrap());
    let replaced = link.item_traffic(title, false, false);
    assert_eq!(
        (replaced.titles, replaced.compact, replaced.chunks.len()),
        (0, 1, 0)
    );
    assert_eq!(read(&link), (0, None));
    link.viewer
        .receive_at(Kind::MediaItemState, &delayed.unwrap(), link.now);
    for stale in initial.chunks {
        link.viewer.receive_at(Kind::Artwork, &stale, link.now);
    }
    assert_eq!(read(&link), (0, None));
}

#[test]
fn maximum_item_row_restores_after_resync_and_empty_snapshot_retires_scope() {
    let mut link = Link::new();
    link.item_traffic("Synthetic placeholder", false, false);
    let mut row = player(7, &"T".repeat(MAX_TITLE_BYTES));
    row.name = "N".repeat(MAX_NAME_BYTES);
    row.artist = Some("A".repeat(MAX_ARTIST_BYTES));
    let title = row.title.as_deref().unwrap();
    link.publisher
        .publish_with_items(vec![row.clone()], &[(7, u64::MAX)])
        .unwrap();
    let mut first = None;
    link.advance(300, |tx, kind, body| {
        if tx && kind == Kind::MediaItemSnapshot {
            first = Some(body.to_vec());
        }
        true
    });
    let full = first.unwrap();
    assert_eq!(full.len(), MAX_MEDIA_PACKET_BYTES);
    assert_eq!(
        crate::wire::item_snapshot(&full).unwrap().0,
        Kind::MediaSnapshotArtist
    );
    assert_eq!(link.players(), [row.clone()]);
    link.viewer.bind_peer(Some([2; 16]));
    link.publisher.refresh_after_peer_reauthentication();
    assert_eq!(link.item_traffic(title, false, false).titles, 1);
    assert_eq!(link.players(), [row.clone()]);
    assert_eq!(
        link.viewer
            .data
            .lock()
            .unwrap()
            .snapshots
            .remote_items
            .get(&7),
        Some(&u64::MAX)
    );
    link.publisher.publish_with_items(Vec::new(), &[]).unwrap();
    link.item_traffic(title, false, false);
    assert!(link.players().is_empty());
    assert!(link
        .viewer
        .data
        .lock()
        .unwrap()
        .snapshots
        .remote_items
        .is_empty());
    link.viewer
        .receive_at(Kind::MediaItemSnapshot, &full, link.now);
    assert!(link.players().is_empty());
}

#[test]
fn receiver_without_item_support_recovers_cover_after_seek_retirement() {
    const IMAGE: &[u8] = include_bytes!("test-cover.jpg");
    let mut link = Link::new();
    let title = "Legacy receiver";
    link.item_traffic(title, true, false);
    let mut row = player(7, title);
    link.publisher
        .publish_with_items(vec![row.clone()], &[(7, 1)])
        .unwrap();
    {
        let mut data = link.publisher.data.lock().unwrap();
        let revision = data.snapshot_id;
        data.artwork.publish(7, Some(IMAGE), revision).unwrap();
    }
    let initial = link.item_traffic(title, true, false);
    assert_eq!(initial.chunks.len(), 2);
    row.seek_token = None;
    row.position_ms = None;
    link.publisher
        .publish_with_items(vec![row.clone()], &[(7, 1)])
        .unwrap();
    let restored = link.item_traffic(title, true, false);
    assert_eq!(
        (restored.titles, restored.compact, restored.chunks.len()),
        (0, 1, 2)
    );
    let data = link.viewer.data.lock().unwrap();
    assert_eq!(data.artwork.get(7).as_deref(), Some(IMAGE));
    assert_eq!(data.remote.players, [row]);
    assert!(data.snapshots.remote_items.is_empty());
}

#[test]
fn lost_item_capability_recovers_without_needing_a_new_title() {
    let mut link = Link::new();
    for side in [&link.publisher, &link.viewer] {
        side.receive_at(Kind::ArtworkCapability, &[0], link.now);
    }
    let row = player(7, "Held item");
    link.publisher
        .publish_with_items(vec![row.clone()], &[(7, 369)])
        .unwrap();
    let mut requests = 0;
    let mut dropped_reply = false;
    link.advance(4000, |tx, kind, body| {
        if kind != Kind::MediaItemCapability {
            return true;
        }
        if tx && body == [0] {
            requests += 1;
            return requests > 1;
        }
        if !tx && body.is_empty() {
            if requests < 2 {
                return false;
            }
            if !dropped_reply {
                dropped_reply = true;
                return false;
            }
        }
        true
    });
    assert!(requests >= 3 && dropped_reply);
    let data = link.viewer.data.lock().unwrap();
    assert_eq!(data.remote.players, [row]);
    assert_eq!(data.snapshots.remote_items.get(&7), Some(&369));
}

#[test]
fn incomplete_or_malformed_item_rows_cannot_replace_the_committed_scope() {
    let mut link = Link::new();
    link.item_traffic("placeholder", false, false);
    let rows = vec![player(7, "Indistinguishable"), player(8, "Other")];
    link.publisher
        .publish_with_items(rows.clone(), &[(7, 11), (8, 12)])
        .unwrap();
    link.item_traffic("Indistinguishable", false, false);
    link.publisher
        .publish_with_items(rows, &[(7, 21), (8, 22)])
        .unwrap();
    let mut second = None;
    link.advance(130, |tx, kind, body| {
        if tx && kind == Kind::MediaItemSnapshot && body[8] == 1 {
            second = Some(body.to_vec());
            return false;
        }
        true
    });
    let scopes = || {
        link.viewer
            .data
            .lock()
            .unwrap()
            .snapshots
            .remote_items
            .clone()
    };
    assert_eq!(scopes(), [(7, 11), (8, 12)].into());
    let second = second.unwrap();
    for flag in [0, 1] {
        let mut bad = second.clone();
        let len = bad.len();
        if flag == 0 {
            bad[len - 8..].fill(0);
        } else {
            bad[len - 9] = Kind::MediaItemSnapshot as u8;
        }
        assert!(!link
            .viewer
            .receive_at(Kind::MediaItemSnapshot, &bad, link.now));
        assert_eq!(scopes(), [(7, 11), (8, 12)].into());
    }
    assert!(link
        .viewer
        .receive_at(Kind::MediaItemSnapshot, &second, link.now));
    assert_eq!(scopes(), [(7, 21), (8, 22)].into());
}
