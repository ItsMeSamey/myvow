use super::*;

const MAX_PROBE_INTERVAL: Duration = Duration::from_secs(3);
const MAX_REPEAT_REPAIR_PARTS: u32 = 4;

fn retry_interval(base: Duration, backoff: u32) -> Duration {
    base.saturating_mul(1 << backoff.min(8))
        .min(MAX_PROBE_INTERVAL)
}

#[derive(Default)]
pub(super) struct SnapshotDelivery {
    pub(super) artist_supported: bool,
    pub(super) local_items: ItemScopes,
    pub(super) remote_items: ItemScopes,
    pub(super) item_supported: bool,
    pub(super) advertise_items: bool,
    item_probe: Option<(Instant, u8)>,
    // The last revision fully acknowledged by this binding, including its text format.
    confirmed: Option<(u64, Arc<[MediaPlayer]>, bool)>,
    confirmed_items: ItemScopes,
    pub(super) state_supported: Option<bool>,
    pub(super) advertise_state: bool,
    batch: Option<Batch>,
    last_sent: Option<Instant>,
    received: Option<(u64, usize)>,
    last_complete_receipt: Option<Instant>,
    partial: Option<Partial>,
    receipt_due: Option<Instant>,
}

struct Batch {
    items: ItemScopes,
    revision: u64,
    artist_supported: bool,
    state_sent: u16,
    full_sent: u16,
    players: Arc<[MediaPlayer]>,
    first_pass: u16,
    repair: u16,
    reported_missing: Option<u16>,
    probe_index: usize,
    probes: u32,
    last_pass_end: Option<Instant>,
    repeated_repairs: u32,
}

impl Batch {
    fn player_packet(
        &self,
        index: usize,
        kind: Kind,
        mut body: [u8; MAX_MEDIA_PACKET_BYTES],
        len: usize,
    ) -> Packet {
        if let Some(item) = self
            .players
            .get(index)
            .and_then(|p| self.items.get(&p.id))
            .filter(|&&item| item != 0)
        {
            body[len] = kind as u8;
            body[len + 1..len + 9].copy_from_slice(&item.to_le_bytes());
            return Packet {
                kind: Kind::MediaItemSnapshot,
                body,
                len: len + 9,
            };
        }
        Packet { kind, body, len }
    }

    // Rotate small repair passes so repeated losses of a subset give every hole a turn.
    fn select_missing(&mut self, missing: u16, limit: u32) -> u16 {
        let mut selected = 0u16;
        for _ in 0..u16::BITS {
            let bit = 1 << self.probe_index;
            self.probe_index = (self.probe_index + 1) % u16::BITS as usize;
            selected |= missing & bit;
            if selected.count_ones() >= limit {
                break;
            }
        }
        selected
    }
}

struct Partial {
    items: ItemScopes,
    revision: u64,
    players: Vec<Option<MediaPlayer>>,
    missing: u16,
    last_report: Option<Instant>,
    repeated_reports: u32,
}

impl Partial {
    fn report_retry_at(&self, pacing: MediaPacing) -> Option<Instant> {
        // Give the requested parts time to arrive before asking for the same holes.
        let grace = pacing.probe + pacing.part * self.missing.count_ones();
        Some(self.last_report? + retry_interval(grace, self.repeated_reports))
    }
}

fn player_mask(count: usize) -> u16 {
    // The only part in an empty revision is its header.
    u16::MAX >> (u16::BITS as usize - count.max(1))
}

impl SnapshotDelivery {
    pub(super) fn publish(&mut self, players: &[MediaPlayer]) {
        if self.batch.as_ref().is_some_and(|batch| {
            batch.reported_missing == Some(0)
                || batch
                    .players
                    .iter()
                    .any(|old| !players.iter().any(|p| p.id == old.id))
        }) {
            // Never send a removed player's metadata. Otherwise finish repairing the
            // advertised revision so frequent position updates cannot starve the viewer.
            if self
                .batch
                .as_ref()
                .is_some_and(|batch| batch.reported_missing != Some(0))
            {
                // A revoked in-flight revision may already be installed by the receiver.
                self.confirmed = None;
                self.confirmed_items.clear();
            }
            self.batch = None;
        }
    }

    pub(super) fn refresh(&mut self) {
        self.batch = None;
        self.confirmed = None;
        self.confirmed_items.clear();
        self.last_sent = None;
    }

    fn part_due(&self, now: Instant, pacing: MediaPacing) -> Option<Instant> {
        let Some(batch) = &self.batch else {
            // Rapid single-player revisions can each be confirmed within one RTT.
            // Preserve the weak-link spacing across revisions, including an early revocation.
            let due = self
                .last_sent
                .filter(|_| pacing.part > PART_INTERVAL)
                .map_or(now, |sent| sent + pacing.part);
            return Some(due);
        };
        if batch.reported_missing == Some(0) {
            return None;
        }
        let delay = if batch.first_pass != 0 || batch.repair != 0 {
            pacing.part
        } else {
            // A single part produces an immediate completion receipt, even for an empty list.
            let base = if batch.players.len() <= 1 {
                pacing.command.max(pacing.part)
            } else {
                pacing.probe
            };
            retry_interval(base, batch.probes)
        };
        Some(self.last_sent.map_or(now, |sent| sent + delay))
    }

    fn item_probe_due(&self, now: Instant) -> Option<Instant> {
        (self.artist_supported && !self.item_supported && !self.local_items.is_empty())
            .then(|| self.item_probe.map_or(now, |(due, _)| due))
    }

    pub(super) fn item_capability(&mut self, now: Instant) -> Option<Packet> {
        if std::mem::take(&mut self.advertise_items) {
            return Some(Packet::short(Kind::MediaItemCapability, []));
        }
        if self.item_probe_due(now).is_some_and(|due| due <= now) {
            // Only probe an artwork-capable peer while we have a real local item.
            // A legacy peer gets one small solicitation per minute after backoff.
            let step = self.item_probe.map_or(0, |(_, step)| step);
            let delay = Duration::from_secs((1u64 << step).min(60));
            self.item_probe = Some((now + delay, (step + 1).min(6)));
            return Some(Packet::short(Kind::MediaItemCapability, [0]));
        }
        None
    }

    pub(super) fn deadline(&self, now: Instant, pacing: MediaPacing) -> Option<Instant> {
        self.part_due(now, pacing)
            .into_iter()
            .chain((self.advertise_state || self.advertise_items).then_some(now))
            .chain(self.item_probe_due(now))
            .chain(self.receipt_deadline(pacing))
            .min()
    }

    fn receipt_deadline(&self, pacing: MediaPacing) -> Option<Instant> {
        self.receipt_due
            .or_else(|| self.partial.as_ref()?.report_retry_at(pacing))
    }

    pub(super) fn part(
        &mut self,
        now: Instant,
        pacing: MediaPacing,
        revision: u64,
        local: &Arc<[MediaPlayer]>,
    ) -> Option<Packet> {
        if self.part_due(now, pacing).is_none_or(|due| now < due) {
            return None;
        }
        let batch = self.batch.get_or_insert_with(|| Batch {
            items: if self.item_supported {
                self.local_items.clone()
            } else {
                ItemScopes::new()
            },
            revision,
            players: Arc::clone(local),
            artist_supported: self.artist_supported,
            state_sent: 0,
            full_sent: 0,
            first_pass: player_mask(local.len()),
            repair: 0,
            reported_missing: None,
            probe_index: 0,
            probes: 0,
            last_pass_end: None,
            repeated_repairs: 0,
        });
        let sending_pass = batch.first_pass != 0 || batch.repair != 0;
        let index = if batch.first_pass != 0 {
            let index = batch.first_pass.trailing_zeros() as usize;
            batch.first_pass &= !(1 << index);
            index
        } else if batch.repair != 0 {
            let index = batch.repair.trailing_zeros() as usize;
            batch.repair &= !(1 << index);
            index
        } else {
            // A single ordinary part elicits the latest receipt, even if the first pass
            // or the receipt was entirely lost. Rotation gives each missing part a turn.
            let mask = batch
                .reported_missing
                .unwrap_or_else(|| player_mask(batch.players.len()));
            batch.probes = (batch.probes + 1).min(8);
            batch.select_missing(mask, 1).trailing_zeros() as usize
        };
        if sending_pass && batch.first_pass == 0 && batch.repair == 0 {
            batch.last_pass_end = Some(now);
        }
        let mut buffer = [0; MAX_MEDIA_PACKET_BYTES];
        buffer[..8].copy_from_slice(&batch.revision.to_le_bytes());
        buffer[8] = index as u8;
        buffer[9] = batch.players.len() as u8;
        self.last_sent = Some(now);
        let bit = 1 << index;
        // Probe the compact format only after the older artist capability was seen.
        // Older peers ignore it and receive an ordinary record on the next repair.
        if self.artist_supported
            && self.state_supported != Some(false)
            && (batch.state_sent & bit == 0 || self.state_supported == Some(true))
        {
            if let (Some((base, previous, had_artist)), Some(player)) =
                (&self.confirmed, batch.players.get(index))
            {
                if let Some(old) = previous.iter().find(|old| {
                    old.id == player.id
                        && old.name == player.name
                        && old.title == player.title
                        && old.artist == player.artist
                }) {
                    buffer[SNAPSHOT_HEADER..SNAPSHOT_HEADER + 8]
                        .copy_from_slice(&base.to_le_bytes());
                    let header = &mut buffer[SNAPSHOT_HEADER + 8..STATE_BYTES];
                    encode_player_header(player, header);
                    // An initial legacy snapshot may have omitted this artist.
                    let artist = if !had_artist {
                        old.artist.as_deref().unwrap_or("")
                    } else {
                        ""
                    };
                    header[6] = artist.len() as u8;
                    let len = STATE_BYTES + artist.len();
                    buffer[STATE_BYTES..len].copy_from_slice(artist.as_bytes());
                    batch.state_sent |= bit;
                    if batch.items.get(&player.id).is_some_and(|item| {
                        *item != 0 && self.confirmed_items.get(&player.id) == Some(item)
                    }) {
                        return Some(Packet {
                            kind: Kind::MediaItemState,
                            body: buffer,
                            len,
                        });
                    }
                    return Some(batch.player_packet(index, Kind::MediaSnapshotState, buffer, len));
                }
            }
        }
        batch.full_sent |= bit;
        let mut length = SNAPSHOT_HEADER
            + batch.players.get(index).map_or(0, |player| {
                encode_player(player, &mut buffer[SNAPSHOT_HEADER..])
            });
        let mut kind = Kind::MediaSnapshot;
        if let Some(artist) = batch
            .players
            .get(index)
            .and_then(|p| p.artist.as_deref())
            .filter(|_| batch.artist_supported)
        {
            let end = length + artist.len();
            buffer[length..end].copy_from_slice(artist.as_bytes());
            length = end;
            kind = Kind::MediaSnapshotArtist;
        }
        Some(batch.player_packet(index, kind, buffer, length))
    }

    pub(super) fn ingest_receipt(
        &mut self,
        now: Instant,
        pacing: MediaPacing,
        body: &[u8],
        latest_local_revision: u64,
    ) -> bool {
        let Ok(bytes) = <&[u8; SNAPSHOT_RECEIPT_BYTES]>::try_from(body) else {
            return false;
        };
        let revision = u64::from_le_bytes(bytes[..8].try_into().unwrap());
        let missing = u16::from_le_bytes(bytes[8..].try_into().unwrap());
        let Some(batch) = &mut self.batch else {
            return false;
        };
        if revision != batch.revision || missing & !player_mask(batch.players.len()) != 0 {
            return false;
        }
        if let Some(previous) = batch.reported_missing {
            // Reordered feedback cannot reintroduce an already delivered part.
            if missing & !previous != 0 || previous == 0 {
                return false;
            }
            if previous == missing {
                // A later report can request a small pass even if every repair was lost.
                let grace = retry_interval(pacing.probe, batch.repeated_repairs);
                if batch.first_pass != 0
                    || batch.repair != 0
                    || batch.last_pass_end.is_none_or(|sent| now < sent + grace)
                {
                    return false;
                }
                batch.repair = batch.select_missing(missing, MAX_REPEAT_REPAIR_PARTS);
                batch.repeated_repairs = (batch.repeated_repairs + 1).min(8);
                return true;
            }
        }
        if missing == 0 {
            self.confirmed = Some((revision, Arc::clone(&batch.players), batch.artist_supported));
            self.confirmed_items.clone_from(&batch.items);
            if batch.state_sent != 0 && self.state_supported.is_none() {
                self.state_supported = Some(batch.state_sent & !batch.full_sent != 0);
            }
        }
        if missing == 0 && revision != latest_local_revision {
            self.batch = None;
            return true;
        }
        batch.reported_missing = Some(missing);
        batch.repair = missing & !batch.first_pass;
        batch.probes = 0;
        batch.repeated_repairs = 0;
        true
    }

    pub(super) fn receipt(
        &mut self,
        now: Instant,
        pacing: MediaPacing,
    ) -> Option<[u8; SNAPSHOT_RECEIPT_BYTES]> {
        if self.receipt_deadline(pacing).is_none_or(|due| now < due) {
            return None;
        }
        self.receipt_due = None;
        let (revision, missing) = if let Some(partial) = &mut self.partial {
            if partial.last_report.replace(now).is_some() {
                partial.repeated_reports = (partial.repeated_reports + 1).min(8);
            }
            (partial.revision, partial.missing)
        } else {
            self.last_complete_receipt = Some(now);
            (self.received?.0, 0)
        };
        let mut bytes = [0; SNAPSHOT_RECEIPT_BYTES];
        bytes[..8].copy_from_slice(&revision.to_le_bytes());
        bytes[8..].copy_from_slice(&missing.to_le_bytes());
        Some(bytes)
    }

    pub(super) fn ingest_part(
        &mut self,
        now: Instant,
        pacing: MediaPacing,
        kind: Kind,
        body: &[u8],
        previous: &[MediaPlayer],
    ) -> (bool, Option<Vec<MediaPlayer>>) {
        let inherit_item = kind == Kind::MediaItemState;
        let (kind, body, mut item) = if kind == Kind::MediaItemSnapshot {
            let Some((inner, row, item)) = crate::wire::item_snapshot(body) else {
                return (false, None);
            };
            (inner, row, Some(item))
        } else if inherit_item {
            (Kind::MediaSnapshotState, body, None)
        } else {
            (kind, body, None)
        };
        let Some((header, record)) = body.split_at_checked(SNAPSHOT_HEADER) else {
            return (false, None);
        };
        let revision = u64::from_le_bytes(header[..8].try_into().unwrap());
        let index = usize::from(header[8]);
        let count = usize::from(header[9]);
        if count > MAX_MEDIA_PLAYERS
            || index >= count.max(1)
            || self.received.is_some_and(|(last, _)| revision < last)
            || self.partial.as_ref().is_some_and(|partial| {
                revision < partial.revision
                    || (revision == partial.revision && count != partial.players.len())
            })
        {
            return (false, None);
        }
        let player = if count == 0 && record.is_empty() && kind == Kind::MediaSnapshot {
            None
        } else if kind == Kind::MediaSnapshotState && count > 0 {
            let Some((prefix, artist)) = record.split_at_checked(8 + PLAYER_HEADER) else {
                return (false, None);
            };
            let base = u64::from_le_bytes(prefix[..8].try_into().unwrap());
            let header = &prefix[8..];
            let id = u32::from_le_bytes(header[..4].try_into().unwrap());
            let Some(old) = previous.iter().find(|p| p.id == id) else {
                return (false, None);
            };
            let Some((last, _)) = self.received else {
                return (false, None);
            };
            if base >= revision
                || (last != base && last != revision)
                || header[7] != 0
                || artist.len() != usize::from(header[6])
                || artist.len() > MAX_ARTIST_BYTES
            {
                return (false, None);
            }
            if inherit_item {
                let Some(&scope) = self.remote_items.get(&id).filter(|&&scope| scope != 0) else {
                    return (false, None);
                };
                item = Some(scope);
            }
            let artist = if artist.is_empty() {
                old.artist.as_deref().unwrap_or("")
            } else {
                let Ok(artist) = std::str::from_utf8(artist) else {
                    return (false, None);
                };
                if !artist.chars().all(printable) {
                    return (false, None);
                }
                artist
            };
            let Some(player) = decode_player_fields(
                header,
                &old.name,
                old.title.as_deref().unwrap_or(""),
                artist,
            ) else {
                return (false, None);
            };
            Some(player)
        } else if let Some(player) = decode_player(record, kind).filter(|_| count > 0) {
            Some(player)
        } else {
            return (false, None);
        };
        if let Some((last, published_count)) = self.received {
            if revision == last {
                if count != published_count {
                    return (false, None);
                }
                if self.receipt_due.is_some() {
                    return (false, None);
                }
                // Coalesce a burst of late duplicates into one receipt. A solicitation
                // after the normal probe interval still gets its reply immediately.
                self.receipt_due = Some(
                    self.last_complete_receipt
                        .map_or(now, |sent| now.max(sent + pacing.part)),
                );
                return (true, None);
            }
        }
        let completed = if let Some(player) = player {
            if self
                .partial
                .as_ref()
                .is_none_or(|partial| partial.revision != revision)
            {
                self.partial = Some(Partial {
                    revision,
                    players: vec![None; count],
                    items: ItemScopes::new(),
                    missing: player_mask(count),
                    last_report: None,
                    repeated_reports: 0,
                });
            }
            let partial = self.partial.as_mut().unwrap();
            if partial.players[index].is_some() {
                // The incomplete receiver already has a timer for these holes.
                return (false, None);
            }
            if partial
                .players
                .iter()
                .flatten()
                .any(|previous| previous.id == player.id)
            {
                return (false, None);
            }
            if let Some(item) = item {
                partial.items.insert(player.id, item);
            }
            partial.players[index] = Some(player);
            partial.missing &= !(1 << index);
            partial.last_report = None;
            partial.repeated_reports = 0;
            if partial.missing != 0 {
                self.receipt_due = Some(now + pacing.part * 2);
                return (true, None);
            }
            let partial = self.partial.take().unwrap();
            self.remote_items = partial.items;
            partial.players.into_iter().flatten().collect()
        } else {
            self.partial = None;
            self.remote_items.clear();
            Vec::new()
        };
        // An old sender may fall back to full rows after losing both our capability
        // and its first compact receipt. Renew the advertisement with each full revision.
        if self.artist_supported && kind != Kind::MediaSnapshotState {
            self.advertise_state = true;
            self.advertise_items = true;
        }
        self.received = Some((revision, count));
        self.last_complete_receipt = None;
        self.receipt_due = Some(now);
        (true, Some(completed))
    }
}
