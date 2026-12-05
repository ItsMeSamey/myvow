//! An optional JPEG channel. Stop-and-wait delivery bounds work on weak links.
//! Every chunk identifies a player, a snapshot revision, and an image generation.
use super::*;
use std::collections::BTreeMap;

pub const MAX_MEDIA_ARTWORK_BYTES: usize = 24 * 1024;
pub const MAX_MEDIA_ARTWORK_EDGE: usize = 192;
pub(crate) const HEADER: usize = 24;
const CHUNK: usize = MAX_SNAPSHOT_BYTES - HEADER;
pub(crate) const RECEIPT: usize = 14;
const SPACING: Duration = Duration::from_millis(15);
const RETRY: Duration = Duration::from_millis(250);
const MAX_RETRY_STEP: u8 = 5;
const TRANSFER_LIMIT: Duration = Duration::from_secs(90);
const CAPABILITY_PROBE: Duration = Duration::from_secs(15);

pub(super) fn same_track(a: &MediaPlayer, b: &MediaPlayer) -> bool {
    a.id == b.id && a.title == b.title && a.artist == b.artist && a.seek_token == b.seek_token
}

// A platform item serial proves continuity independently of control availability.
// When either endpoint lacks that proof, retain the original strict check.
fn same_item(a: &MediaPlayer, b: &MediaPlayer, old: &ItemScopes, next: &ItemScopes) -> bool {
    match (old.get(&a.id), next.get(&b.id)) {
        (Some(left), Some(right)) => {
            a.id == b.id && left == right && a.title == b.title && a.artist == b.artist
        }
        (None, None) => same_track(a, b),
        _ => false,
    }
}

struct Outgoing {
    bytes: Arc<[u8]>,
    generation: u64,
    first_revision: u64,
    offset: usize,
    tries: u8,
    due: Option<Instant>,
    expires: Option<Instant>,
}

impl Outgoing {
    fn restart(&mut self, revision: u64, now: Instant) {
        self.first_revision = revision;
        self.due = Some(now);
        self.expires = Some(now);
        self.tries = 0;
    }
}

#[derive(Default)]
struct Incoming {
    first_revision: u64,
    generation: u64,
    total: usize,
    partial: Vec<u8>,
    expires: Option<Instant>,
    complete: Option<Arc<[u8]>>,
    complete_generation: u64,
    finished: bool,
}

#[derive(Default)]
pub(super) struct Artwork {
    outgoing: BTreeMap<u32, Outgoing>,
    incoming: BTreeMap<u32, Incoming>,
    receipts: BTreeMap<u32, [u8; RECEIPT]>,
    generation: u64,
    completed_images: u64,
    confirmed: Option<u64>,
    received: u64,
    received_items: ItemScopes,
    paced: Option<Instant>,
    pub(super) capable: bool,
    announce: Option<(Instant, u8)>,
    capability_confirmed: bool,
    next_probe: Option<Instant>,
}

impl Artwork {
    pub(super) fn publish(
        &mut self,
        id: u32,
        bytes: Option<&[u8]>,
        revision: u64,
    ) -> io::Result<bool> {
        if bytes.is_some_and(|b| !jpeg::bounded_jpeg(b)) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Invalid artwork JPEG",
            ));
        }
        let bytes = bytes.unwrap_or_default();
        if self.outgoing.get(&id).map_or(&[][..], |o| o.bytes.as_ref()) == bytes {
            return Ok(false);
        }
        self.generation = next_id(self.generation)?;
        self.outgoing.insert(
            id,
            Outgoing {
                bytes: bytes.into(),
                generation: self.generation,
                first_revision: revision,
                offset: 0,
                tries: 0,
                due: Some(Instant::now()),
                expires: None,
            },
        );
        Ok(true)
    }

    pub(super) fn local_changed(
        &mut self,
        old: &[MediaPlayer],
        next: &[MediaPlayer],
        old_items: &ItemScopes,
        next_items: &ItemScopes,
        peer_scopes: bool,
        revision: u64,
    ) -> io::Result<()> {
        self.outgoing
            .retain(|id, _| next.iter().any(|p| p.id == *id));
        for previous in old {
            let Some(current) = next.iter().find(|p| p.id == previous.id) else {
                continue;
            };
            let Some(out) = self.outgoing.get_mut(&previous.id) else {
                continue;
            };
            if same_item(previous, current, old_items, next_items) {
                if !peer_scopes && !same_track(previous, current) {
                    // Older receivers discard on seek retirement. Restore the
                    // verified local bytes without reacquiring source artwork.
                    out.restart(revision, Instant::now());
                }
            } else if !peer_scopes && same_track(previous, current) {
                // Two distinct source items can have identical visible labels.
                // An older receiver needs an explicit clear even if the next
                // source supplies no replacement image.
                self.publish(previous.id, None, revision)?;
            } else {
                self.outgoing.remove(&previous.id);
            }
        }
        Ok(())
    }

    pub(super) fn replay_scoped(&mut self, items: &ItemScopes, revision: u64, now: Instant) {
        for id in items.keys() {
            if let Some(out) = self.outgoing.get_mut(id) {
                out.restart(revision, now);
            }
        }
    }

    pub(super) fn bound(&mut self, now: Instant) {
        self.incoming.clear();
        self.received_items.clear();
        self.receipts.clear();
        self.confirmed = None;
        self.paced = None;
        self.capable = false;
        self.capability_confirmed = false;
        self.announce = Some((now, 0));
        self.next_probe = Some(now + CAPABILITY_PROBE);
        self.outgoing.retain(|_, o| !o.bytes.is_empty());
        for o in self.outgoing.values_mut() {
            o.offset = 0;
            o.tries = 0;
            o.expires = None;
            o.due = Some(now);
        }
    }

    pub(super) fn peer_reauthenticated(&mut self, revision: u64, now: Instant) {
        self.confirmed = None;
        self.outgoing.retain(|_, o| !o.bytes.is_empty());
        if !self.outgoing.is_empty() {
            self.capability_confirmed = false;
            self.announce = Some((now, 0));
        }
        for outgoing in self.outgoing.values_mut() {
            outgoing.restart(revision, now);
        }
    }

    pub(super) fn capability(&mut self, ack: bool, now: Instant) -> bool {
        self.capable = true;
        if ack {
            self.capability_confirmed = true;
            self.announce = None;
        } else {
            self.announce = Some((now, 3));
        }
        true
    }

    pub(super) fn require_artist_revision(&mut self, revision: u64) {
        // The initial legacy snapshot can already be acknowledged. Its rows
        // omit the artist; wait for the negotiated track identity before any
        // artwork chunk, including covers published before the peer joined.
        for outgoing in self.outgoing.values_mut() {
            outgoing.first_revision = revision;
        }
    }

    pub(super) fn confirmed(&mut self, revision: u64) {
        self.confirmed = Some(self.confirmed.unwrap_or(0).max(revision));
    }

    #[cfg(test)]
    pub(super) fn snapshot(&mut self, revision: u64, old: &[MediaPlayer], next: &[MediaPlayer]) {
        self.snapshot_with_items(revision, old, next, &ItemScopes::new());
    }

    pub(super) fn snapshot_with_items(
        &mut self,
        revision: u64,
        old: &[MediaPlayer],
        next: &[MediaPlayer],
        items: &ItemScopes,
    ) -> bool {
        self.received = revision;
        let mut cleared = false;
        self.incoming.retain(|id, incoming| {
            let keep = old.iter().find(|p| p.id == *id).is_some_and(|o| {
                next.iter()
                    .any(|p| p.id == *id && same_item(o, p, &self.received_items, items))
            });
            cleared |= !keep && incoming.complete.is_some();
            keep
        });
        if &self.received_items != items {
            self.received_items.clone_from(items);
        }
        self.receipts.retain(|id, _| self.incoming.contains_key(id));
        for p in next {
            self.incoming.entry(p.id).or_insert_with(|| Incoming {
                first_revision: revision,
                ..Default::default()
            });
        }
        cleared
    }

    pub(super) fn get(&self, id: u32) -> Option<Arc<[u8]>> {
        self.incoming.get(&id)?.complete.clone()
    }

    pub(super) fn complete_generation(&self, id: u32) -> u64 {
        self.incoming.get(&id).map_or(0, |r| r.complete_generation)
    }

    fn capability_probe(&self) -> Option<Instant> {
        self.next_probe.filter(|_| {
            !self.capability_confirmed
                && self
                    .outgoing
                    .values()
                    .any(|o| !o.bytes.is_empty() && o.due.is_some())
        })
    }

    pub(super) fn deadline(&self, now: Instant) -> Option<Instant> {
        let out = self.confirmed.filter(|_| self.capable).and_then(|rev| {
            self.outgoing
                .values()
                .filter(|o| rev >= o.first_revision)
                .filter_map(|o| o.due)
                .min()
        });
        let due = out
            .into_iter()
            .chain(self.announce.map(|a| a.0))
            .chain(self.capability_probe())
            .chain((!self.receipts.is_empty()).then_some(now))
            .min()?;
        Some(due.max(self.paced.unwrap_or(now)))
    }

    pub(super) fn transmit(&mut self, now: Instant, send: impl FnOnce(Packet) -> bool) {
        if self.deadline(now).is_none_or(|due| due > now) {
            return;
        }
        // Pace a refused local handoff without counting it as loss on the wire.
        self.paced = Some(now + SPACING);
        if let Some((_, tries)) = self.announce.filter(|(due, _)| *due <= now) {
            if send(Packet::short(
                Kind::ArtworkCapability,
                [u8::from(tries == 3)],
            )) {
                self.announce = (tries < 2).then_some((now + Duration::from_secs(1), tries + 1));
                self.next_probe = Some(now + CAPABILITY_PROBE);
            }
            return;
        }
        if let Some((&id, &receipt)) = self.receipts.first_key_value() {
            if send(Packet::short(Kind::ArtworkReceipt, receipt)) {
                self.receipts.remove(&id);
            }
            return;
        }
        if self.capability_probe().is_some_and(|due| due <= now) {
            if send(Packet::short(Kind::ArtworkCapability, [0])) {
                self.next_probe = Some(now + CAPABILITY_PROBE);
            }
            return;
        }
        let Some(revision) = self.confirmed else {
            return;
        };
        let Some((&id, o)) = self
            .outgoing
            .iter_mut()
            .filter(|(_, o)| revision >= o.first_revision && o.due.is_some_and(|d| d <= now))
            .min_by_key(|(_, o)| o.due)
        else {
            return;
        };
        // A fresh generation restarts any expired partial image, including on
        // old receivers, and prevents a delayed receipt from advancing it.
        let restart = o.expires.is_some_and(|expiry| now >= expiry);
        let (generation, offset, tries) = if restart {
            let Ok(generation) = next_id(self.generation) else {
                o.due = None;
                return;
            };
            (generation, 0, 0)
        } else {
            (o.generation, o.offset, o.tries)
        };
        let mut body = [0; MAX_MEDIA_PACKET_BYTES];
        body[..4].copy_from_slice(&id.to_le_bytes());
        body[4..12].copy_from_slice(&generation.to_le_bytes());
        body[12..20].copy_from_slice(&revision.to_le_bytes());
        body[20..22].copy_from_slice(&(o.bytes.len() as u16).to_le_bytes());
        body[22..24].copy_from_slice(&(offset as u16).to_le_bytes());
        let chunk = &o.bytes[offset..(offset + CHUNK).min(o.bytes.len())];
        body[HEADER..HEADER + chunk.len()].copy_from_slice(chunk);
        if send(Packet {
            kind: Kind::Artwork,
            body,
            len: HEADER + chunk.len(),
        }) {
            if restart {
                self.generation = generation;
                o.generation = generation;
                o.offset = offset;
                o.expires = None;
            }
            o.expires.get_or_insert(now + TRANSFER_LIMIT);
            o.tries = (tries + 1).min(MAX_RETRY_STEP);
            o.due = Some(now + RETRY * u32::from(o.tries));
        } else {
            o.due = Some(now + SPACING);
        }
    }

    pub(super) fn receipt(&mut self, b: &[u8], now: Instant) -> bool {
        if b.len() != RECEIPT {
            return false;
        }
        let id = u32::from_le_bytes(b[..4].try_into().unwrap());
        let Some(o) = self.outgoing.get_mut(&id) else {
            return false;
        };
        let next = usize::from(u16::from_le_bytes(b[12..].try_into().unwrap()));
        if o.tries == 0
            || b[4..12] != o.generation.to_le_bytes()
            || next != (o.offset + CHUNK).min(o.bytes.len())
        {
            return false;
        }
        o.offset = next;
        o.tries = 0;
        o.due = (next < o.bytes.len()).then_some(now);
        o.expires = o.due.map(|_| now + TRANSFER_LIMIT);
        self.capability_confirmed = true;
        true
    }

    pub(super) fn ingest(&mut self, b: &[u8], now: Instant) -> (bool, bool) {
        if !self.capable || !(HEADER..=MAX_SNAPSHOT_BYTES).contains(&b.len()) {
            return (false, false);
        }
        let id = u32::from_le_bytes(b[..4].try_into().unwrap());
        let Some(r) = self.incoming.get_mut(&id) else {
            return (false, false);
        };
        let generation = u64::from_le_bytes(b[4..12].try_into().unwrap());
        let revision = u64::from_le_bytes(b[12..20].try_into().unwrap());
        let total = usize::from(u16::from_le_bytes(b[20..22].try_into().unwrap()));
        let offset = usize::from(u16::from_le_bytes(b[22..24].try_into().unwrap()));
        let chunk = &b[HEADER..];
        if !(r.first_revision..=self.received).contains(&revision)
            || generation == 0
            || generation < r.generation
            || total > MAX_MEDIA_ARTWORK_BYTES
            || offset > total
            || (offset == total && total != 0)
            || chunk.len() != CHUNK.min(total - offset)
            || offset % CHUNK != 0
        {
            return (false, false);
        }
        let mut changed = false;
        if generation > r.generation {
            if offset != 0 {
                return (false, false);
            }
            let complete = r.complete.take();
            changed = total == 0 && complete.is_some();
            *r = Incoming {
                first_revision: r.first_revision,
                generation,
                total,
                expires: Some(now + TRANSFER_LIMIT),
                complete: if total == 0 { None } else { complete },
                complete_generation: if total == 0 { 0 } else { r.complete_generation },
                ..Default::default()
            };
            self.receipts.remove(&id);
        }
        if !r.finished && r.expires.is_some_and(|expiry| now >= expiry) {
            r.partial = Vec::new();
            return (false, changed);
        }
        if total != r.total {
            return (false, false);
        }
        if !r.finished && offset == r.partial.len() {
            r.partial.extend_from_slice(chunk);
            r.expires = Some(now + TRANSFER_LIMIT);
            if r.partial.len() == total {
                r.finished = true;
                if r.complete.as_deref() != Some(r.partial.as_slice())
                    && jpeg::bounded_jpeg(&r.partial)
                {
                    // Local generations survive peer changes. A new sender can
                    // legitimately start its own transfer sequence at one.
                    self.completed_images = self
                        .completed_images
                        .checked_add(1)
                        .expect("artwork generation exhausted");
                    r.complete_generation = self.completed_images;
                    r.complete = Some(std::mem::take(&mut r.partial).into());
                    changed = true;
                } else {
                    r.partial = Vec::new();
                }
            }
        }
        let next = if r.finished { total } else { r.partial.len() };
        if next != offset + chunk.len() {
            return (false, changed);
        }
        let mut receipt = [0; RECEIPT];
        receipt[..12].copy_from_slice(&b[..12]);
        receipt[12..].copy_from_slice(&(next as u16).to_le_bytes());
        self.receipts.insert(id, receipt);
        (true, changed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::tests::player;
    const IMAGE: &[u8] = include_bytes!("test-cover.jpg");

    fn packet(artwork: &mut Artwork, now: Instant) -> Option<Packet> {
        let mut packet = None;
        artwork.transmit(now, |sent| {
            packet = Some(sent);
            true
        });
        packet
    }

    fn ingest(rx: &mut Artwork, sent: &Packet, now: Instant) -> (bool, bool) {
        assert_eq!(sent.kind, Kind::Artwork);
        rx.ingest(&sent.body[..sent.len], now)
    }

    fn receive_receipt(tx: &mut Artwork, sent: &Packet, now: Instant) -> bool {
        assert_eq!(sent.kind, Kind::ArtworkReceipt);
        tx.receipt(&sent.body[..sent.len], now)
    }

    fn transfer(image: &[u8]) -> (Artwork, Artwork) {
        let mut tx = Artwork::default();
        let mut rx = Artwork::default();
        let now = Instant::now();
        tx.capability(true, now);
        rx.capability(true, now);
        rx.snapshot(10, &[], &[player(3, "Track")]);
        tx.publish(3, Some(image), 10).unwrap();
        tx.confirmed(10);
        (tx, rx)
    }

    #[test]
    fn artwork_recovers_after_five_lost_final_chunks() {
        let (mut tx, mut rx) = transfer(IMAGE);
        let mut now = Instant::now();
        let first = packet(&mut tx, now).unwrap();
        assert_eq!(ingest(&mut rx, &first, now), (true, false));
        let ack = packet(&mut rx, now).unwrap();
        assert!(receive_receipt(&mut tx, &ack, now));
        now += SPACING;
        for step in 1..=MAX_RETRY_STEP {
            let dropped = packet(&mut tx, now).unwrap();
            assert_eq!(dropped.body[22..24], (CHUNK as u16).to_le_bytes());
            assert!(rx.get(3).is_none());
            assert!(packet(&mut tx, now + RETRY * u32::from(step) - SPACING).is_none());
            now += RETRY * u32::from(step);
        }
        let last = packet(&mut tx, now).unwrap();
        assert_eq!(ingest(&mut rx, &last, now), (true, true));
        assert_eq!(rx.get(3).as_deref(), Some(IMAGE));
    }

    #[test]
    fn artwork_restarts_after_expiry_and_keeps_a_completed_cover_on_replay() {
        let (mut tx, mut rx) = transfer(IMAGE);
        let start = Instant::now();
        let first = packet(&mut tx, start).unwrap();
        assert_eq!(ingest(&mut rx, &first, start), (true, false));
        let delayed_ack = packet(&mut rx, start).unwrap();
        assert!(receive_receipt(&mut tx, &delayed_ack, start));
        let dropped = packet(&mut tx, start + SPACING).unwrap();
        let expired = start + TRANSFER_LIMIT;
        assert_eq!(ingest(&mut rx, &dropped, expired), (false, false));
        let first = packet(&mut tx, expired).unwrap();
        assert_ne!(&first.body[4..12], &dropped.body[4..12]);
        assert!(!receive_receipt(&mut tx, &delayed_ack, expired));
        assert_eq!(ingest(&mut rx, &first, expired), (true, false));
        let ack = packet(&mut rx, expired).unwrap();
        assert!(receive_receipt(&mut tx, &ack, expired));
        let last = packet(&mut tx, expired + SPACING).unwrap();
        assert_eq!(ingest(&mut rx, &last, expired + SPACING), (true, true));
        let generation = rx.complete_generation(3);
        // The last receipt never reaches the sender. A fresh wire generation
        // retries the same image without changing what the receiver displays.
        let expired = expired + TRANSFER_LIMIT;
        let replay = packet(&mut tx, expired).unwrap();
        assert_eq!(ingest(&mut rx, &replay, expired), (true, false));
        assert_eq!(rx.get(3).as_deref(), Some(IMAGE));
        let ack = packet(&mut rx, expired).unwrap();
        assert!(receive_receipt(&mut tx, &ack, expired));
        let replay_end = packet(&mut tx, expired + SPACING).unwrap();
        assert_eq!(
            ingest(&mut rx, &replay_end, expired + SPACING),
            (true, false)
        );
        assert_eq!(rx.complete_generation(3), generation);
        tx.publish(3, None, 10).unwrap();
        let clear = packet(&mut tx, expired + SPACING * 2).unwrap();
        assert_eq!(ingest(&mut rx, &clear, expired + SPACING * 2), (true, true));
        assert!(rx.get(3).is_none());
        assert_eq!(rx.complete_generation(3), 0);
    }

    #[test]
    fn advertised_artwork_retries_lost_capability_after_initial_burst() {
        let mut tx = Artwork::default();
        let mut rx = Artwork::default();
        tx.publish(3, Some(IMAGE), 10).unwrap();
        let start = Instant::now();
        tx.bound(start);
        rx.bound(start);
        tx.confirmed(10);
        for n in 0..3 {
            let now = start + Duration::from_secs(n);
            assert_eq!(packet(&mut tx, now).unwrap().kind, Kind::ArtworkCapability);
            assert_eq!(packet(&mut rx, now).unwrap().kind, Kind::ArtworkCapability);
        }
        let probe = start + Duration::from_secs(2) + CAPABILITY_PROBE;
        assert!(packet(&mut tx, probe - SPACING).is_none());
        assert!(packet(&mut rx, probe).is_none());
        assert_eq!(packet(&mut tx, probe).unwrap().body[0], 0);
        rx.capability(false, probe);
        assert_eq!(packet(&mut rx, probe).unwrap().body[0], 1);
        tx.capability(true, probe);
        assert_eq!(
            packet(&mut tx, probe + SPACING).unwrap().kind,
            Kind::Artwork
        );
        assert!(tx.capability_probe().is_none());
    }

    #[test]
    fn maximum_artwork_completes_under_seeded_chunk_and_receipt_loss() {
        // Pad the synthetic cover with a valid JPEG comment segment.
        let comment = MAX_MEDIA_ARTWORK_BYTES - IMAGE.len() - 2;
        let mut image = IMAGE[..2].to_vec();
        image.extend([0xff, 0xfe]);
        image.extend((comment as u16).to_be_bytes());
        image.resize(comment + 4, 0);
        image.extend(&IMAGE[2..]);
        assert_eq!(image.len(), MAX_MEDIA_ARTWORK_BYTES);
        for loss in [5, 15, 30] {
            let (mut tx, mut rx) = transfer(&image);
            let start = Instant::now();
            let mut now = start;
            let mut seed = 0x5c37_d203u32;
            let mut drop_packet = || {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                (seed >> 16) % 100 < loss
            };
            while rx.get(3).is_none() {
                let chunk = packet(&mut tx, now).unwrap();
                if !drop_packet() {
                    assert!(ingest(&mut rx, &chunk, now).0);
                    let ack = packet(&mut rx, now).unwrap();
                    if !drop_packet() {
                        assert!(receive_receipt(&mut tx, &ack, now));
                    }
                }
                if rx.get(3).is_none() {
                    now = tx.deadline(now).unwrap();
                    assert!(now - start < Duration::from_secs(180), "{loss}% loss");
                }
            }
            assert_eq!(rx.get(3).as_deref(), Some(image.as_slice()));
        }
    }

    // Refusing a chunk can move its due time, but cannot commit a wire attempt.
    fn refused_chunk(tx: &mut Artwork, id: u32, now: Instant) -> Packet {
        let state = |o: &Outgoing| {
            (
                o.bytes.clone(),
                o.first_revision,
                o.generation,
                o.offset,
                o.tries,
                o.expires,
            )
        };
        let before = state(&tx.outgoing[&id]);
        let generation = tx.generation;
        let mut attempted = None;
        tx.transmit(now, |chunk| {
            assert_eq!(chunk.kind, Kind::Artwork);
            assert_eq!(chunk.body[..4], id.to_le_bytes());
            attempted = Some(chunk);
            false
        });
        assert_eq!(state(&tx.outgoing[&id]), before);
        assert_eq!(tx.generation, generation);
        assert_eq!(tx.paced, Some(now + SPACING));
        attempted.unwrap()
    }

    #[test]
    fn refused_single_cover_retries_the_same_chunk_at_the_next_pacing_slot() {
        let (mut tx, mut rx) = transfer(IMAGE);
        let now = Instant::now();
        let refused = refused_chunk(&mut tx, 3, now);
        assert_eq!(tx.deadline(now), Some(now + SPACING));
        assert!(packet(&mut tx, now + SPACING - Duration::from_nanos(1)).is_none());
        let retried = packet(&mut tx, now + SPACING).unwrap();
        assert_eq!(&retried.body[..retried.len], &refused.body[..refused.len]);
        assert_eq!(ingest(&mut rx, &retried, now + SPACING), (true, false));
    }

    #[test]
    fn refused_cover_yields_to_an_overdue_peer_and_restarts_only_after_acceptance() {
        for (a, b) in [(3u32, 7u32), (7, 3)] {
            let mut tx = Artwork::default();
            let mut rx = Artwork::default();
            let rows = [player(a, "First"), player(b, "Second")];
            rx.snapshot(10, &[], &rows);
            tx.publish(a, Some(IMAGE), 10).unwrap();
            tx.publish(b, Some(IMAGE), 10).unwrap();
            let start = Instant::now();
            tx.capability(true, start);
            rx.capability(true, start);
            tx.confirmed(10);
            // Distinct scheduler deadlines, independent of clock resolution and player ID.
            tx.outgoing.get_mut(&a).unwrap().due = Some(start);
            tx.outgoing.get_mut(&b).unwrap().due = Some(start + SPACING);
            let first = packet(&mut tx, start).unwrap();
            assert_eq!(ingest(&mut rx, &first, start), (true, false));
            let old_ack = packet(&mut rx, start).unwrap();
            assert!(receive_receipt(&mut tx, &old_ack, start));

            let expiry = tx.outgoing[&a].expires.unwrap();
            let now = expiry - SPACING - SPACING / 2;
            let refused = refused_chunk(&mut tx, a, now);
            assert_eq!(refused.body[4..12], first.body[4..12]);
            assert_eq!(refused.body[22..24], (CHUNK as u16).to_le_bytes());
            let next = now + SPACING;
            assert!(next < expiry);
            let other = packet(&mut tx, next).unwrap();
            assert_eq!(other.body[..4], b.to_le_bytes());
            assert_eq!(ingest(&mut rx, &other, next), (true, false));
            let other_ack = packet(&mut rx, next).unwrap();

            let now = next + SPACING;
            assert!(now > expiry);
            let proposed = refused_chunk(&mut tx, a, now);
            assert_ne!(proposed.body[4..12], first.body[4..12]);
            assert_eq!(proposed.body[22..24], 0u16.to_le_bytes());
            let now = now + SPACING;
            let accepted = packet(&mut tx, now).unwrap();
            assert_eq!(
                &accepted.body[..accepted.len],
                &proposed.body[..proposed.len]
            );
            assert_eq!(tx.generation.to_le_bytes(), accepted.body[4..12]);
            assert!(!receive_receipt(&mut tx, &old_ack, now));
            assert_eq!(ingest(&mut rx, &accepted, now), (true, false));
            let ack = packet(&mut rx, now).unwrap();
            assert!(receive_receipt(&mut tx, &ack, now));

            let mut now = now + SPACING;
            for id in [a, b] {
                if id == b {
                    assert!(receive_receipt(&mut tx, &other_ack, now));
                }
                let last = packet(&mut tx, now).unwrap();
                assert_eq!(last.body[..4], id.to_le_bytes());
                assert_eq!(ingest(&mut rx, &last, now), (true, true));
                let final_ack = packet(&mut rx, now).unwrap();
                assert!(receive_receipt(&mut tx, &final_ack, now));
                assert!(!receive_receipt(&mut tx, &final_ack, now));
                assert_eq!(rx.get(id).as_deref(), Some(IMAGE));
                now += SPACING;
            }
            assert_eq!(tx.deadline(now), None);
        }
    }

    #[test]
    fn local_backpressure_preserves_artwork_capability_chunks_and_receipts() {
        fn refuse(artwork: &mut Artwork, now: Instant, kind: Kind) {
            let mut attempted = false;
            artwork.transmit(now, |packet| {
                attempted = true;
                assert_eq!(packet.kind, kind);
                false
            });
            assert!(attempted);
            artwork.transmit(now, |_| panic!("local retry bypassed pacing"));
        }

        let now = Instant::now();
        let mut tx = Artwork::default();
        let mut rx = Artwork::default();
        tx.bound(now);
        for n in 0..6 {
            refuse(&mut tx, now + SPACING * n, Kind::ArtworkCapability);
        }
        let now = now + SPACING * 6;
        let capability = packet(&mut tx, now).unwrap();
        assert_eq!(capability.kind, Kind::ArtworkCapability);
        assert_eq!(&capability.body[..capability.len], &[0]);
        assert_eq!(tx.announce, Some((now + Duration::from_secs(1), 1)));
        tx.capability(true, now);
        rx.capability(true, now);

        let row = player(3, "Generated cover");
        rx.snapshot(10, &[], std::slice::from_ref(&row));
        tx.publish(3, Some(IMAGE), 10).unwrap();
        tx.confirmed(10);

        let now = Instant::now().max(now + SPACING);
        for n in 0..6 {
            refuse(&mut tx, now + SPACING * n, Kind::Artwork);
        }
        assert_eq!(tx.outgoing[&3].tries, 0);
        let mut now = now + SPACING * 6;
        while rx.get(row.id).is_none() {
            let chunk = packet(&mut tx, now).unwrap();
            assert_eq!(tx.outgoing[&3].tries, 1);
            assert!(rx.ingest(&chunk.body[..chunk.len], now).0);

            for n in 0..6 {
                refuse(&mut rx, now + SPACING * n, Kind::ArtworkReceipt);
            }
            now += SPACING * 6;
            let receipt = packet(&mut rx, now).unwrap();
            assert!(rx.receipts.is_empty());
            assert!(tx.receipt(&receipt.body[..receipt.len], now));
            now += SPACING;
        }
        assert_eq!(&*rx.get(row.id).unwrap(), IMAGE);
        assert!(packet(&mut tx, now).is_none());
    }

    #[test]
    fn artwork_reorders_drops_and_rejects_superseded_tracks() {
        let now = Instant::now();
        let mut tx = Artwork::default();
        let mut rx = Artwork::default();
        let a = player(3, "A");
        let b = player(3, "B");
        rx.snapshot(10, &[], std::slice::from_ref(&a));
        tx.publish(3, Some(IMAGE), 10).unwrap();
        tx.confirmed(10);
        assert!(packet(&mut tx, now).is_none()); // A legacy endpoint never receives bytes.
        tx.capable = true;
        rx.capable = true;
        let now = Instant::now();
        let first = packet(&mut tx, now).unwrap();
        let first = &first.body[..first.len];
        let mut wrong_offset = first.to_vec();
        wrong_offset[22..24].copy_from_slice(&(CHUNK as u16).to_le_bytes());
        assert_eq!(rx.ingest(&wrong_offset, now), (false, false));
        assert_eq!(rx.ingest(first, now), (true, false));
        assert!(rx.get(3).is_none());
        assert!(packet(&mut tx, now + SPACING).is_none());
        let retry = packet(&mut tx, now + RETRY).unwrap();
        assert_eq!(first, &retry.body[..retry.len]);
        assert_eq!(rx.ingest(first, now), (true, false));
        let ack = packet(&mut rx, now + RETRY).unwrap();
        assert!(tx.receipt(&ack.body[..ack.len], now + RETRY));
        let last = packet(&mut tx, now + RETRY + SPACING).unwrap();
        let last = &last.body[..last.len];
        let mut expired = Artwork {
            capable: true,
            ..Default::default()
        };
        expired.snapshot(10, &[], std::slice::from_ref(&a));
        assert_eq!(expired.ingest(first, now), (true, false));
        assert_eq!(expired.ingest(last, now + TRANSFER_LIMIT), (false, false));
        assert!(expired.get(3).is_none());
        assert_eq!(rx.ingest(last, now), (true, true));
        assert_eq!(&*rx.get(3).unwrap(), IMAGE);
        assert_eq!(rx.ingest(last, now), (true, false));
        rx.snapshot(11, std::slice::from_ref(&a), std::slice::from_ref(&b));
        rx.snapshot(12, &[b], std::slice::from_ref(&a));
        assert_eq!(rx.ingest(first, now), (false, false));
        assert_eq!(rx.ingest(last, now), (false, false));
        assert!(rx.get(3).is_none());
        tx.publish(3, None, 12).unwrap();
        tx.confirmed(12);
        let clear = packet(&mut tx, now + RETRY + 2 * SPACING).unwrap();
        assert_eq!(rx.ingest(&clear.body[..clear.len], now), (true, false));
        rx.bound(now);
        assert!(rx.get(3).is_none());
    }
}
