mod artwork_diagnostics;
mod dispatch;
pub(crate) mod desktop_bus;
pub(crate) mod remote;
pub(crate) mod remote_artwork;
pub(crate) mod remote_helper;
mod signals;

use artwork_diagnostics::{Acquisition, Decode};
use signals::{ScanWait, ScanWake};
use std::{
    cmp::Reverse,
    collections::{hash_map::Entry, HashMap, HashSet},
    io::{self, Read},
    os::fd::AsRawFd,
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, Weak,
    },
    thread,
    time::{Duration, Instant},
};

use airbridge_core::{
    MediaAction, MediaControlResult, MediaPlayback, MediaPlayer, MediaSeek, Session,
    MAX_MEDIA_PLAYERS, MEDIA_SEEK_SECONDS,
};
use serde::Deserialize;
use serde_json::Value;

use crate::media_art::{LocalArtwork, LocalArtworkKey, Thumbnail};

const MPRIS: &str = "org.mpris.MediaPlayer2";
const PLAYER: &str = "org.mpris.MediaPlayer2.Player";
const OBJECT: &str = "/org/mpris/MediaPlayer2";
const OWNER_PREFIX: &str = "org.mpris.MediaPlayer2.";
const NO_TRACK: &str = "/org/mpris/MediaPlayer2/TrackList/NoTrack";
const MAX_OWNERS_TO_CHECK: usize = 32;
const MAX_BUS_REPLY: usize = 128 * 1024;
const BUS_TIMEOUT: Duration = Duration::from_millis(250);
const QUERY_RETRY_DELAY: Duration = Duration::from_millis(40);
const SCAN_BUDGET: Duration = Duration::from_secs(1);
const RESCAN: Duration = Duration::from_millis(1400);
const TRACK_LIST_TIMEOUT: Duration = Duration::from_millis(75);
const ARTWORK_TIMEOUT_RETRY: Duration = Duration::from_secs(2);
const ARTWORK_RETRY: Duration = Duration::from_secs(30);
// Allow one full missed scan and another opportunity to read the player.
const OBSERVATION_GRACE: Duration = (RESCAN.saturating_add(SCAN_BUDGET)).saturating_mul(2);
const ACTION_POLL: Duration = Duration::from_millis(80);
const MAX_SEEK_TIME_MS: u64 = u32::MAX as u64 - 1;

/// Owns MPRIS work for one authenticated audio link without keeping that link alive.
pub struct LocalMedia {
    stopped: Arc<AtomicBool>,
    scanner: ScanWake,
}

impl LocalMedia {
    pub fn start(session: &Arc<Session>) -> io::Result<Self> {
        let session = Arc::downgrade(session);
        let stopped = Arc::new(AtomicBool::new(false));
        let cache = Arc::<Mutex<Vec<RegisteredPlayer>>>::default();
        let (scanner, receiver) = ScanWake::pair()?;
        {
            let session = session.clone();
            let stopped = Arc::clone(&stopped);
            let cache = Arc::clone(&cache);
            thread::Builder::new()
                .name("vow-mpris-scan".into())
                .spawn(move || scan(session, &stopped, &cache, &mut ScanWait::new(receiver)))?;
        }
        {
            let stopped = Arc::clone(&stopped);
            let scanner = scanner.clone();
            thread::Builder::new()
                .name("vow-mpris-control".into())
                .spawn(move || control(session, &stopped, &cache, &scanner))
        }
        .inspect_err(|_| {
            stopped.store(true, Ordering::Release);
            scanner.notify();
        })?;
        Ok(Self { stopped, scanner })
    }
}

impl Drop for LocalMedia {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        self.scanner.notify();
    }
}

fn scan(
    session: Weak<Session>,
    stopped: &AtomicBool,
    cache: &Mutex<Vec<RegisteredPlayer>>,
    wake: &mut ScanWait,
) {
    let mut players = Players::default();
    let mut announced = false;
    while !stopped.load(Ordering::Acquire) {
        let Some(link) = session.upgrade() else {
            break;
        };
        let started = Instant::now();
        if link.stats().peer.is_none() {
            players.active.clear();
            players.artwork.clear();
            players.artwork_diagnostics.record(Acquisition::default());
            players.resume_at = 0;
            players.list_retry = QueryRetry::default();
            players.owner_retries.clear();
            cache.lock().unwrap().clear();
            announced = false;
            drop(link);
            wake.subscribe(false);
            wake.wait(started, ACTION_POLL);
            continue;
        }
        if !announced {
            // Advertise support even on an empty bus.
            let _ = link.publish_media(Vec::new());
            announced = true;
        }
        drop(link);
        wake.subscribe(true);
        if players
            .discover(stopped, cache, list_players, player_properties)
            .is_err()
        {
            players.list_failed(Instant::now());
        }
        if !stopped.load(Ordering::Acquire) {
            if let Some(link) = session.upgrade() {
                if link.stats().peer.is_some() {
                    players.refresh_action_cache(cache, Instant::now());
                    players.publish(&link, stopped);
                }
            }
        }
        wake.wait(started, RESCAN);
    }
    players.artwork_diagnostics.record(Acquisition::default());
}

fn control(
    session: Weak<Session>,
    stopped: &AtomicBool,
    cache: &Mutex<Vec<RegisteredPlayer>>,
    scanner: &ScanWake,
) {
    dispatch::run(stopped, |busy| {
        let link = session.upgrade()?;
        let Some(peer) = link.stats().peer else {
            thread::park_timeout(ACTION_POLL);
            return None;
        };
        let action = if busy.is_empty() {
            link.wait_for_media_control(ACTION_POLL)?
        } else {
            let mut excluded: Vec<_> = busy.iter().map(|key| key.id).collect();
            for player in cache.lock().unwrap().iter() {
                if busy.iter().any(|key| key.owner.as_deref() == Some(player.owner.as_str())) {
                    excluded.push(player.state.id);
                }
            }
            link.take_media_controls_excluding(&excluded).into_iter().next()?
        };
        let player = cache.lock().unwrap().iter()
            .find(|player| player.state.id == action.player_id).cloned();
        let key = dispatch::Key {
            id: action.player_id,
            owner: player.as_ref().map(|player| player.owner.clone()),
        };
        let completion_link = Arc::clone(&link);
        Some(dispatch::Work {
            key,
            execute: Box::new(move || {
                let Some(player) = player else { return MediaControlResult::Unavailable };
                let current = |live: &MediaPlayer, require_confirmed: bool| {
                    !stopped.load(Ordering::Acquire)
                        && link.stats().peer == Some(peer)
                        && cache.lock().unwrap().iter().any(|current| {
                            (!require_confirmed || current.confirmed)
                                && current.permits_revalidated(&player, action.action, live)
                        })
                };
                if !current(&player.state, false) {
                    return MediaControlResult::Unavailable;
                }
                player.control(action.action, action.seek, player_properties, still_owns_name,
                    current, |arguments| player.invoke(arguments))
            }),
            complete: Box::new(move |result| {
                completion_link.complete_media_control(action.request_id, result);
                scanner.notify();
            }),
        })
    }, || session.strong_count() == 0);
}

#[derive(Deserialize)]
struct BusEntry {
    name: String,
    connection: Option<String>,
}

impl BusEntry {
    fn owner(&self) -> Option<&str> {
        let suffix = self.name.strip_prefix(OWNER_PREFIX)?;
        if suffix.starts_with("VOWRemote.") {
            return None;
        }
        let owner = self.connection.as_deref()?;
        let unique = owner.strip_prefix(':')?;
        (!suffix.is_empty()
            && !unique.is_empty()
            && owner.len() <= 255
            && unique
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_-.".contains(&byte)))
        .then_some(owner)
    }
}

#[derive(Clone)]
struct RegisteredPlayer {
    owner: String,
    service: String,
    confirmed: bool,
    observed_at: Instant,
    position_observed_at: Instant,
    state: MediaPlayer,
    track: Option<String>,
    item: Option<PublishedItem>,
    seekable_track: Option<SeekableTrack>,
    source_artwork: Option<Arc<ArtworkTrack>>,
    has_track_list: bool,
    root_checked_at: Instant,
    track_list_checked_at: Option<Instant>,
}

#[derive(Clone, PartialEq, Eq)]
struct SeekableTrack {
    path: String,
    title: Option<String>,
    duration_us: u64,
}

#[derive(Default)]
struct QueryRetry {
    retry_after: Option<Instant>,
}

impl QueryRetry {
    fn read<T>(
        &mut self,
        stopped: &AtomicBool,
        deadline: Instant,
        mut query: impl FnMut(Instant) -> io::Result<T>,
        on_failure: impl FnOnce(),
    ) -> io::Result<T> {
        if stopped.load(Ordering::Acquire) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        if self.retry_after.is_some_and(|next| Instant::now() < next) {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        let mut result = query(deadline);
        if result.is_err() {
            on_failure();
            if self.retry_after.is_none() {
                thread::sleep(QUERY_RETRY_DELAY);
                if stopped.load(Ordering::Acquire) {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                // Give the failed call one full opportunity even at the end of the scan.
                result = query(Instant::now() + BUS_TIMEOUT);
            }
        }
        self.retry_after = result.is_err().then(|| Instant::now() + RESCAN);
        result
    }
}

#[derive(Default)]
struct Players {
    artwork: HashMap<u32, ArtworkPublication>,
    artwork_diagnostics: Acquisition,
    last_id: u32,
    last_seek_token: u32,
    last_item_serial: u64,
    resume_at: usize,
    list_retry: QueryRetry,
    owner_retries: HashMap<String, QueryRetry>,
    #[cfg(test)]
    root_properties: Option<Box<dyn FnMut(&str, Instant) -> Option<Value> + Send>>,
    active: Vec<RegisteredPlayer>,
}

#[derive(Clone, PartialEq, Eq)]
struct ItemIdentity {
    path: Option<String>,
    title: Option<String>,
    artists: Value,
    url: Option<String>,
}

#[derive(Clone)]
struct PublishedItem {
    identity: ItemIdentity,
    serial: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ArtworkItem {
    Identified(u64),
    Unknown(Option<u32>),
}

#[derive(PartialEq, Eq)]
struct ArtworkTrack {
    path: Option<String>,
    title: Option<String>,
    artists: Value,
    url: Option<String>,
    uri: String,
}

struct ArtworkPublication {
    track: Arc<ArtworkTrack>,
    item: ArtworkItem,
    source: LocalArtworkKey,
    retry_after: Option<Instant>,
    decode: Decode,
}

#[derive(Debug, PartialEq, Eq)]
enum ArtworkUpdate {
    Keep,
    Acquire,
    Replace,
}

impl ArtworkPublication {
    fn update(
        &self,
        track: Option<&Arc<ArtworkTrack>>,
        item: ArtworkItem,
        source: Option<&LocalArtworkKey>,
        now: Instant,
    ) -> ArtworkUpdate {
        if track != Some(&self.track) || item != self.item {
            return ArtworkUpdate::Replace;
        }
        // A failed local open is not an authoritative source removal. Keep the
        // published cover and retry acquisition on the next ordinary scan.
        let Some(source) = source else {
            return ArtworkUpdate::Keep;
        };
        if source != &self.source {
            let same_file = matches!(
                (&self.source, source),
                (
                    LocalArtworkKey::File { path: previous, .. },
                    LocalArtworkKey::File { path: current, .. },
                ) if previous == current
            );
            if same_file && matches!(item, ArtworkItem::Identified(serial) if serial != 0) {
                // Revalidate a rewritten cache file for the same item without
                // withdrawing its last confirmed cover while decoding or retrying.
                return ArtworkUpdate::Acquire;
            }
            return ArtworkUpdate::Replace;
        }
        if self.retry_after.is_some_and(|retry| now >= retry) {
            ArtworkUpdate::Acquire
        } else {
            ArtworkUpdate::Keep
        }
    }
}

impl Players {
    fn publish(&mut self, link: &Session, stopped: &AtomicBool) {
        self.publish_with(
            Instant::now,
            || !stopped.load(Ordering::Acquire) && link.stats().peer.is_some(),
            |players, items| link.publish_media_with_items(players, items),
            |id, bytes| link.publish_media_artwork(id, bytes),
            LocalArtwork::thumbnail,
            |player, track| {
                // Re-read metadata with its own budget after the decoder has finished.
                let verify_by = Instant::now() + BUS_TIMEOUT * 2;
                let current = player_properties(&player.owner, verify_by)
                    .ok()
                    .and_then(|reply| {
                        resolve_artwork(&reply, player.has_track_list, &player.owner, verify_by)
                    });
                current.as_ref() == Some(track)
                    && still_owns_name(&player.service, &player.owner, verify_by)
            },
        );
    }

    fn publish_with(
        &mut self,
        now: impl Fn() -> Instant,
        linked: impl Fn() -> bool,
        publish_players: impl FnOnce(Vec<MediaPlayer>, &[(u32, u64)]) -> io::Result<()>,
        mut publish_cover: impl FnMut(u32, Option<&[u8]>) -> io::Result<()>,
        mut thumbnail: impl FnMut(LocalArtwork) -> (LocalArtworkKey, Thumbnail),
        current_artwork: impl Fn(&RegisteredPlayer, &ArtworkTrack) -> bool,
    ) {
        self.artwork
            .retain(|id, _| self.active.iter().any(|player| player.state.id == *id));
        let mut acquisition = Acquisition::default();
        let mut pending = Vec::new();
        for player in &self.active {
            if !player.confirmed {
                continue;
            }
            let id = player.state.id;
            let track = player.source_artwork.as_ref();
            let source = acquisition.source(track.map(|track| track.uri.as_str()));
            let item = player.artwork_item();
            if let Some(previous) = self.artwork.get(&id) {
                match previous.update(
                    track,
                    item,
                    source.as_ref().map(LocalArtwork::key),
                    now(),
                ) {
                    ArtworkUpdate::Keep => {
                        acquisition.decoded(previous.decode);
                        continue;
                    }
                    ArtworkUpdate::Acquire => {}
                    ArtworkUpdate::Replace => {
                        if publish_cover(id, None).is_err() {
                            continue;
                        }
                        self.artwork.remove(&id);
                    }
                }
            }
            if let (Some(track), Some(source)) = (track, source) {
                pending.push((player, Arc::clone(track), item, source));
            }
        }

        let items: Vec<_> = self
            .active
            .iter()
            .filter_map(|player| {
                player
                    .item
                    .as_ref()
                    .map(|item| (player.state.id, item.serial))
            })
            .collect();
        if publish_players(self.snapshot(), &items).is_err() {
            self.artwork_diagnostics.record(acquisition);
            return;
        }
        let deadline = now() + Duration::from_millis(400);
        for (player, track, item, source) in pending {
            if !linked() {
                break;
            }
            if now() >= deadline {
                if let Some(previous) = self.artwork.get(&player.state.id) {
                    acquisition.decoded(previous.decode);
                }
                continue;
            }
            let (source, thumbnail) = thumbnail(source);
            let (decode, retry_after) = match thumbnail {
                Thumbnail::Jpeg(bytes) => {
                    if !linked() {
                        break;
                    }
                    if !current_artwork(player, &track)
                        || !linked()
                        || publish_cover(player.state.id, Some(&bytes)).is_err()
                    {
                        // Signal-driven rescans may arrive while verification is unavailable.
                        // Back off only for this exact registration, track and source key.
                        (Decode::Produced, Some(now() + RESCAN))
                    } else {
                        (Decode::Submitted, None)
                    }
                }
                Thumbnail::TimedOut => (
                    Decode::TimedOut,
                    Some(now() + ARTWORK_TIMEOUT_RETRY),
                ),
                Thumbnail::Unavailable => (Decode::Failed, Some(now() + ARTWORK_RETRY)),
            };
            acquisition.decoded(decode);
            self.artwork.insert(
                player.state.id,
                ArtworkPublication {
                    track,
                    item,
                    source,
                    retry_after,
                    decode,
                },
            );
        }
        self.artwork_diagnostics.record(acquisition);
    }

    fn snapshot(&self) -> Vec<MediaPlayer> {
        self.active
            .iter()
            .map(|player| player.state.clone())
            .collect()
    }

    fn list_failed(&mut self, now: Instant) {
        for player in &mut self.active {
            player.confirmed = false;
        }
        self.expire(now);
    }

    fn refresh_action_cache(&self, cache: &Mutex<Vec<RegisteredPlayer>>, now: Instant) {
        // Presentation may outlive a failed provider read. Command ownership may not.
        let mut cache = cache.lock().unwrap();
        cache.clear();
        cache.extend(self.active.iter().filter(|player| {
            now.duration_since(player.observed_at) < OBSERVATION_GRACE
        }).cloned());
    }

    fn expire(&mut self, now: Instant) {
        // Only successful absence may remove a displayed identity. Failed reads
        // retain at most MAX_MEDIA_PLAYERS existing rows, without extending their
        // observation timestamps, command leases or playing/seek presentation.
        for player in &mut self.active {
            if now.duration_since(player.observed_at) >= OBSERVATION_GRACE {
                player.confirmed = false;
                player.state.playback = MediaPlayback::Unknown;
                player.state.can_play = false;
                player.state.can_pause = false;
                player.state.can_next = false;
                player.state.can_previous = false;
                player.state.can_seek_backward = false;
                player.state.can_seek_forward = false;
                player.state.can_rewind = false;
                player.state.can_fast_forward = false;
                player.state.position_ms = None;
                player.state.seek_token = None;
                player.seekable_track = None;
            }
            if now.duration_since(player.position_observed_at) >= OBSERVATION_GRACE {
                player.state.position_ms = None;
                player.state.seek_token = None;
                player.seekable_track = None;
            }
        }
    }

    fn discover(
        &mut self,
        stopped: &AtomicBool,
        cache: &Mutex<Vec<RegisteredPlayer>>,
        list: impl FnMut(Instant) -> io::Result<Vec<BusEntry>>,
        mut properties: impl FnMut(&str, Instant) -> io::Result<Value>,
    ) -> io::Result<()> {
        let started = Instant::now();
        let deadline = started + SCAN_BUDGET;
        let mut entries: Vec<BusEntry> = self.list_retry.read(stopped, deadline, list, || {
            for player in cache.lock().unwrap().iter_mut() {
                player.confirmed = false;
            }
        })?;
        entries.sort_unstable_by(|left, right| left.name.cmp(&right.name));
        let mut listed = HashMap::new();
        let mut candidates = Vec::new();
        for entry in &entries {
            if let Some(owner) = entry.owner() {
                if let Entry::Vacant(slot) = listed.entry(owner) {
                    slot.insert(candidates.len());
                    candidates.push((entry, owner));
                }
            }
        }
        self.owner_retries
            .retain(|owner, _| listed.contains_key(owner.as_str()));
        cache
            .lock()
            .unwrap()
            .retain(|player| listed.contains_key(player.owner.as_str()));
        let mut checked = HashSet::new();
        let mut discovered = Vec::new();
        // If slow owners exhaust the budget, start with the first unexamined owner next time.
        let first = std::mem::take(&mut self.resume_at).min(candidates.len());
        let mut order: Vec<_> = (first..candidates.len()).chain(0..first).collect();
        // Refresh known responsive players before spending time on unresponsive or new owners.
        order.sort_by_cached_key(|&index| {
            Reverse(
                self.active
                    .iter()
                    .find(|p| p.owner == candidates[index].1)
                    .map(|p| p.observed_at),
            )
        });
        for (attempt, index) in order.into_iter().enumerate() {
            if discovered.len() == MAX_MEDIA_PLAYERS {
                break;
            }
            if attempt == MAX_OWNERS_TO_CHECK || Instant::now() >= deadline {
                self.resume_at = index;
                break;
            }
            let (entry, owner) = candidates[index];
            if stopped.load(Ordering::Acquire) {
                return Err(io::Error::from(io::ErrorKind::Interrupted));
            }
            let mut retry = self.owner_retries.remove(owner).unwrap_or_default();
            let result = retry.read(
                stopped,
                deadline,
                |until| {
                    let reply = properties(owner, until)?;
                    if let Err(error) = validate_properties(&reply) {
                        if let Some(previous) = self.active.iter_mut().find(|p| p.owner == owner) {
                            previous.withdraw_disabled(&reply);
                        }
                        if let Some(cached) =
                            cache.lock().unwrap().iter_mut().find(|p| p.owner == owner)
                        {
                            cached.withdraw_disabled(&reply);
                        }
                        return Err(error);
                    }
                    Ok(reply)
                },
                || {
                    if let Some(player) = cache
                        .lock()
                        .unwrap()
                        .iter_mut()
                        .find(|player| player.owner == owner)
                    {
                        player.confirmed = false;
                    }
                },
            );
            if retry.retry_after.is_some() {
                self.owner_retries.insert(owner.to_owned(), retry);
            }
            let Ok(properties) = result else {
                if Instant::now() >= deadline {
                    self.resume_at = index;
                    break;
                }
                continue;
            };
            checked.insert(owner);
            let Some(mut state) = player_state(&properties, &entry.name) else {
                cache.lock().unwrap().retain(|player| player.owner != owner);
                continue;
            };
            let previous = self.active.iter().find(|player| player.owner == owner);
            let mut has_track_list = previous.is_some_and(|old| old.has_track_list);
            let mut root_checked_at = previous.map(|old| old.root_checked_at);
            if let Some(previous) = previous {
                state.id = previous.state.id;
                state.name.clone_from(&previous.state.name);
            } else {
                self.last_id = self.last_id.checked_add(1).ok_or_else(|| {
                    io::Error::other("VOW exhausted media identifiers for this link")
                })?;
                state.id = self.last_id;
            }
            if root_checked_at.is_none_or(|at| at.elapsed() >= ARTWORK_RETRY) {
                root_checked_at = Some(started);
                #[allow(unused_labels)]
                let root = 'query_root: {
                    #[cfg(test)]
                    if let Some(read) = self.root_properties.as_mut() {
                        break 'query_root read(owner, deadline);
                    }
                    busctl(
                    &[
                        "call",
                        owner,
                        OBJECT,
                        "org.freedesktop.DBus.Properties",
                        "GetAll",
                        "s",
                        MPRIS,
                    ],
                    deadline,
                )
                .ok()
                .and_then(|reply| serde_json::from_slice::<Value>(&reply).ok())
                };
                let root = root.as_ref().map(|reply| &reply["data"][0]);
                if let Some(root) = root {
                    has_track_list = capability(root, "HasTrackList") == Some(true);
                }
                if let Some(identity) = root
                    .and_then(|properties| properties["Identity"]["data"].as_str())
                    .map(str::trim)
                    .filter(|identity| !identity.is_empty())
                {
                    state.name = identity.to_owned();
                }
            }
            let track = track_id(&properties);
            let item = publish_item(
                &mut self.last_item_serial,
                previous.filter(|old| old.service == entry.name),
                item_identity(&properties),
            )?;
            let metadata = seek_track_metadata(&properties, track.as_deref());
            let mut position_observed_at = started;
            let seekable_track = if let Some(position) = position_us(&properties) {
                metadata.filter(|track| position <= track.duration_us)
            } else if let Some(old) = previous.filter(|old| {
                metadata.is_some()
                    && old.seekable_track == metadata
                    && started.duration_since(old.position_observed_at) < OBSERVATION_GRACE
            }) {
                // Only the position is uncertain. Apply this scan's playback and capabilities.
                state.position_ms = old.state.position_ms;
                position_observed_at = old.position_observed_at;
                metadata
            } else {
                None
            };
            state.seek_token =
                seek_token(&mut self.last_seek_token, previous, seekable_track.as_ref());
            // Signal-driven scans may arrive frequently. Query the optional interface at
            // most once per normal rescan, even if the track changed during that interval.
            let mut track_list_checked_at = previous.and_then(|p| p.track_list_checked_at);
            let cached_fallback = || {
                previous
                    .filter(|old| old.service == entry.name && old.track_list_checked_at.is_some())
                    .and_then(|old| old.source_artwork.as_ref())
                    .filter(|art| art.as_ref() == &artwork_with_uri(&properties, &art.uri))
                    .cloned()
            };
            let direct = artwork_track(&properties);
            let source_artwork = if direct.is_some() || !has_track_list || track.is_none() {
                track_list_checked_at = None;
                direct.map(Arc::new)
            } else if track_list_checked_at.is_some_and(|at| at.elapsed() < RESCAN) {
                cached_fallback()
            } else {
                track_list_checked_at = Some(Instant::now());
                match track_list_artwork(&properties, owner, deadline) {
                    Ok(artwork) => artwork.map(Arc::new),
                    Err(_) => cached_fallback(),
                }
            };
            let registration = RegisteredPlayer {
                owner: owner.to_owned(),
                service: entry.name.clone(),
                confirmed: true,
                observed_at: started,
                position_observed_at,
                state,
                track,
                item,
                seekable_track,
                source_artwork,
                has_track_list,
                root_checked_at: root_checked_at.unwrap_or(started),
                track_list_checked_at,
            };
            if let Some(previous) = cache
                .lock()
                .unwrap()
                .iter_mut()
                .find(|player| player.owner == owner)
            {
                previous.clone_from(&registration);
            }
            discovered.push(registration);
        }
        self.reconcile(&listed, &checked, &discovered, Instant::now());
        Ok(())
    }

    fn reconcile(
        &mut self,
        listed: &HashMap<&str, usize>,
        checked: &HashSet<&str>,
        confirmed: &[RegisteredPlayer],
        now: Instant,
    ) {
        // A listed owner with an inconclusive GetAll retains its bounded display
        // row. expire() makes an old row inert; it never renews command ownership.
        self.active.retain(|player| {
            listed.contains_key(player.owner.as_str())
                && !checked.contains(player.owner.as_str())
        });
        // Inert rows must never displace a still-recent command owner when a
        // newly confirmed player needs a slot. Restore visual order below.
        self.active.sort_by_key(|player| now.duration_since(player.observed_at) >= OBSERVATION_GRACE);
        self.active.truncate(MAX_MEDIA_PLAYERS - confirmed.len());
        for retained in &mut self.active {
            retained.confirmed = false;
        }
        self.active.extend_from_slice(confirmed);
        // A slow scan can reach the position deadline while reading the other owners.
        self.expire(now);
        self.active
            .sort_unstable_by_key(|player| listed[player.owner.as_str()]);
    }
}

impl RegisteredPlayer {
    fn artwork_item(&self) -> ArtworkItem {
        self.item
            .as_ref()
            .map_or(ArtworkItem::Unknown(self.state.seek_token), |item| {
                ArtworkItem::Identified(item.serial)
            })
    }

    fn withdraw_disabled(&mut self, reply: &Value) {
        let properties = &reply["data"][0];
        let disabled = |name| {
            capability(properties, "CanControl") == Some(false)
                || capability(properties, name) == Some(false)
        };
        self.state.can_play &= !disabled("CanPlay");
        self.state.can_pause &= !disabled("CanPause");
        self.state.can_next &= !disabled("CanGoNext");
        self.state.can_previous &= !disabled("CanGoPrevious");
        if disabled("CanSeek") {
            self.state.can_seek_forward = false;
            self.state.can_seek_backward = false;
            self.state.seek_token = None;
            self.seekable_track = None;
        }
    }

    fn permits_revalidated(
        &self,
        original: &Self,
        action: MediaAction,
        live: &MediaPlayer,
    ) -> bool {
        if self.state.id != original.state.id
            || self.owner != original.owner
            || self.service != original.service
        {
            return false;
        }
        if !self.state.supports(action) {
            return false;
        }
        if self.observed_at == original.observed_at {
            return true;
        }
        // A scan may finish during GetAll. Honor a newer withdrawal or track change.
        match action {
            MediaAction::SeekTo | MediaAction::SeekBackward | MediaAction::SeekForward => {
                self.track == original.track
                    && self.state.title == original.state.title
                    && self.state.seek_token == original.state.seek_token
                    && self.seekable_track == original.seekable_track
            }
            MediaAction::PlayPause => {
                transport_method(&self.state, action) == transport_method(live, action)
            }
            _ => true,
        }
    }

    fn control(
        &self,
        action: MediaAction,
        absolute: Option<MediaSeek>,
        mut properties: impl FnMut(&str, Instant) -> io::Result<Value>,
        owns: impl FnOnce(&str, &str, Instant) -> bool,
        current: impl Fn(&MediaPlayer, bool) -> bool,
        invoke: impl FnOnce(&[&str]) -> MediaControlResult,
    ) -> MediaControlResult {
        let unavailable = MediaControlResult::Unavailable;
        if (action == MediaAction::SeekTo) != absolute.is_some() {
            return unavailable;
        }
        // A cached confirmed clone can age out between scans too. Apply the
        // same lease before the fast path, not only before provider revalidation.
        if self.observed_at.elapsed() >= OBSERVATION_GRACE {
            return unavailable;
        }
        let relative = matches!(action, MediaAction::SeekForward | MediaAction::SeekBackward);
        let track_bound = action == MediaAction::SeekTo || (relative && self.track.is_some());
        if self.confirmed && !track_bound {
            if !self.state.supports(action) || !current(&self.state, true) {
                return unavailable;
            }
            if relative {
                let offset = MEDIA_SEEK_SECONDS as i64 * 1_000_000;
                let offset = if action == MediaAction::SeekForward {
                    offset
                } else {
                    -offset
                };
                return invoke(&["Seek", "x", &offset.to_string()]);
            }
            return transport_method(&self.state, action)
                .map_or(unavailable, |method| invoke(&[method]));
        }
        let mut read = || {
            let reply = properties(&self.owner, Instant::now() + BUS_TIMEOUT)?;
            validate_properties(&reply)?;
            let values = &reply["data"][0];
            if track_bound
                && capability(values, "CanControl") == Some(true)
                && capability(values, "CanSeek") == Some(true)
                && position_us(&reply).is_none()
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Missing or invalid track position",
                ));
            }
            Ok(reply)
        };
        let reply = match read() {
            Ok(reply) => reply,
            Err(_) if current(&self.state, false) => match read() {
                Ok(reply) => reply,
                Err(_) => return unavailable,
            },
            Err(_) => return unavailable,
        };
        let Some(state) = player_state(&reply, &self.service) else {
            return unavailable;
        };
        let method = transport_method(&state, action);
        let seek = match action {
            MediaAction::SeekTo => absolute.and_then(|seek| self.absolute_target(&reply, seek)),
            MediaAction::SeekForward | MediaAction::SeekBackward if state.supports(action) => {
                self.relative_target(&reply, action == MediaAction::SeekForward)
            }
            _ => None,
        };
        // A connection may still answer GetAll after releasing its well-known name.
        if (method.is_none() && seek.is_none())
            || !owns(&self.service, &self.owner, Instant::now() + BUS_TIMEOUT)
            || self.observed_at.elapsed() >= OBSERVATION_GRACE
            || !current(&state, false)
        {
            return unavailable;
        }
        if let Some((track, position)) = seek {
            invoke(&["SetPosition", "ox", &track, &position.to_string()])
        } else if let Some(method) = method {
            invoke(&[method])
        } else {
            unavailable
        }
    }

    fn matching_track(&self, reply: &Value) -> Option<SeekableTrack> {
        let track = track_id(reply)?;
        let live = seekable_track(reply, Some(&track))?;
        (self.seekable_track.as_ref() == Some(&live)).then_some(live)
    }

    fn relative_target(&self, reply: &Value, forward: bool) -> Option<(String, u64)> {
        let properties = &reply["data"][0];
        let metadata = &properties["Metadata"]["data"];
        let path = track_id(reply)?;
        if self.track.as_deref() != Some(&path)
            || metadata["mpris:trackid"]["type"] != "o"
            || self.state.title != track_title(properties)
        {
            return None;
        }
        // Streams may have a track ID and current position without a known length.
        let duration = match metadata.get("mpris:length") {
            None => None,
            Some(length) if length["type"] == "x" => {
                Some(microseconds(&length["data"])?).filter(|&n| n > 0)
            }
            _ => return None,
        };
        if self
            .seekable_track
            .as_ref()
            .is_some_and(|old| Some(old.duration_us) != duration)
            || self
                .state
                .duration_ms
                .is_some_and(|ms| Some(ms) != duration.map(|us| us / 1000))
        {
            return None;
        }
        let position = position_us(reply)?;
        if duration.is_some_and(|end| position > end) {
            return None;
        }
        let offset = MEDIA_SEEK_SECONDS * 1_000_000;
        let target = if forward {
            position.saturating_add(offset)
        } else {
            position.saturating_sub(offset)
        };
        Some((
            path,
            target.min(duration.map_or(i64::MAX as u64, |end| end - 1)),
        ))
    }

    fn absolute_target(&self, reply: &Value, seek: MediaSeek) -> Option<(String, u64)> {
        if seek.track_token == 0 || self.state.seek_token != Some(seek.track_token) {
            return None;
        }
        let live = self.matching_track(reply)?;
        if seek.position_ms > live.duration_us / 1_000 {
            return None;
        }
        let target = (seek.position_ms * 1_000).min(live.duration_us - 1);
        Some((live.path, target))
    }

    fn invoke(&self, arguments: &[&str]) -> MediaControlResult {
        let mut command = vec!["call", &self.owner, OBJECT, PLAYER];
        command.extend_from_slice(arguments);
        match busctl(&command, Instant::now() + BUS_TIMEOUT) {
            Ok(_) => MediaControlResult::Applied,
            Err(_) => MediaControlResult::Failed,
        }
    }
}

fn transport_method(state: &MediaPlayer, action: MediaAction) -> Option<&'static str> {
    if !state.supports(action) {
        return None;
    }
    match action {
        MediaAction::Play => Some("Play"),
        MediaAction::Pause => Some("Pause"),
        MediaAction::PlayPause if state.playback == MediaPlayback::Playing => Some("Pause"),
        MediaAction::PlayPause => Some("Play"),
        MediaAction::Next => Some("Next"),
        MediaAction::Previous => Some("Previous"),
        _ => None,
    }
}

fn still_owns_name(service: &str, owner: &str, deadline: Instant) -> bool {
    let Ok(reply) = busctl(
        &[
            "call",
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "GetNameOwner",
            "s",
            service,
        ],
        deadline,
    ) else {
        return false;
    };
    serde_json::from_slice::<Value>(&reply)
        .is_ok_and(|value| value["data"][0].as_str() == Some(owner))
}

fn seek_token(
    last: &mut u32,
    previous: Option<&RegisteredPlayer>,
    track: Option<&SeekableTrack>,
) -> Option<u32> {
    let track = track?;
    if let Some(token) = previous
        .filter(|player| player.seekable_track.as_ref() == Some(track))
        .and_then(|player| player.state.seek_token)
    {
        return Some(token);
    }
    *last = last.checked_add(1)?;
    Some(*last)
}

fn list_players(deadline: Instant) -> io::Result<Vec<BusEntry>> {
    let reply = busctl(&["--acquired", "list"], deadline)?;
    Ok(serde_json::from_slice(&reply)?)
}

fn player_properties(owner: &str, deadline: Instant) -> io::Result<Value> {
    let reply = busctl(
        &[
            "call",
            owner,
            OBJECT,
            "org.freedesktop.DBus.Properties",
            "GetAll",
            "s",
            PLAYER,
        ],
        deadline,
    )?;
    Ok(serde_json::from_slice(&reply)?)
}

fn capability(properties: &Value, name: &str) -> Option<bool> {
    let value = &properties[name];
    (value["type"] == "b")
        .then(|| value["data"].as_bool())
        .flatten()
}

fn validate_properties(reply: &Value) -> io::Result<()> {
    let properties = &reply["data"][0];
    let status = &properties["PlaybackStatus"];
    if status["type"] == "s" && status["data"] == "Stopped" {
        if capability(properties, "CanControl") == Some(false)
            || capability(properties, "CanPlay") == Some(false)
        {
            return Ok(());
        }
        // A stopped source disappears only after its track or ability to resume is withdrawn.
        // A missing Metadata property leaves the current track unknown.
        let metadata = &properties["Metadata"];
        if metadata["type"] != "a{sv}" {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Incomplete MPRIS track metadata",
            ));
        }
        let entry = &metadata["data"]["mpris:trackid"];
        if metadata["data"]
            .as_object()
            .is_some_and(|items| items.is_empty())
            || (entry["type"] == "o" && entry["data"] == NO_TRACK)
        {
            return Ok(());
        }
        if entry["type"] != "o" || track_path(entry).is_none() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Incomplete MPRIS track ID",
            ));
        }
    }
    let complete = match capability(properties, "CanControl") {
        Some(false) => true,
        Some(true) => [
            "CanPlay",
            "CanPause",
            "CanGoNext",
            "CanGoPrevious",
            "CanSeek",
        ]
        .iter()
        .all(|name| capability(properties, name).is_some()),
        None => false,
    };
    if !complete
        || status["type"] != "s"
        || !matches!(
            status["data"].as_str(),
            Some("Playing" | "Paused" | "Stopped")
        )
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Incomplete MPRIS playback status or capabilities",
        ));
    }
    Ok(())
}

fn resolve_artwork(
    reply: &Value,
    has_track_list: bool,
    owner: &str,
    deadline: Instant,
) -> Option<ArtworkTrack> {
    artwork_track(reply).or_else(|| {
        if has_track_list {
            track_list_artwork(reply, owner, deadline).ok().flatten()
        } else {
            None
        }
    })
}

fn track_list_artwork(
    reply: &Value,
    owner: &str,
    deadline: Instant,
) -> io::Result<Option<ArtworkTrack>> {
    let metadata = &reply["data"][0]["Metadata"]["data"];
    let id = &metadata["mpris:trackid"];
    if id["type"] != "o" {
        return Ok(None);
    }
    let Some(path) = track_path(id).filter(|path| *path != NO_TRACK) else {
        return Ok(None);
    };
    let bytes = busctl(
        &[
            "call",
            owner,
            OBJECT,
            "org.mpris.MediaPlayer2.TrackList",
            "GetTracksMetadata",
            "ao",
            "1",
            path,
        ],
        deadline.min(Instant::now() + TRACK_LIST_TIMEOUT),
    )?;
    let tracks: Value = serde_json::from_slice(&bytes)?;
    Ok(current_list_art_uri(&tracks, id).map(|uri| artwork_with_uri(reply, uri)))
}

fn current_list_art_uri<'a>(tracks: &'a Value, id: &Value) -> Option<&'a str> {
    let [track] = tracks["data"][0].as_array()?.as_slice() else {
        return None;
    };
    if tracks["type"] != "aa{sv}" || track["mpris:trackid"] != *id {
        return None;
    }
    artwork_uri(track)
}

fn artwork_track(reply: &Value) -> Option<ArtworkTrack> {
    let properties = &reply["data"][0];
    let metadata = &properties["Metadata"]["data"];
    Some(artwork_with_uri(reply, artwork_uri(metadata)?))
}

fn artwork_uri(metadata: &Value) -> Option<&str> {
    let artwork = &metadata["mpris:artUrl"];
    if artwork["type"].as_str() != Some("s") {
        return None;
    }
    artwork["data"].as_str().filter(|uri| !uri.is_empty())
}

fn artwork_with_uri(reply: &Value, uri: &str) -> ArtworkTrack {
    let properties = &reply["data"][0];
    let metadata = &properties["Metadata"]["data"];
    ArtworkTrack {
        // Compare observed addresses even when an invalid variant means they
        // cannot establish continuity on the wire.
        path: track_id(reply),
        title: track_title(properties),
        artists: metadata["xesam:artist"].clone(),
        url: metadata["xesam:url"]["data"].as_str().map(str::to_owned),
        uri: uri.to_owned(),
    }
}

fn item_identity(reply: &Value) -> ItemIdentity {
    let properties = &reply["data"][0];
    let metadata = &properties["Metadata"]["data"];
    let id = &metadata["mpris:trackid"];
    let url = &metadata["xesam:url"];
    ItemIdentity {
        path: if id["type"] == "o" {
            track_id(reply)
        } else {
            None
        },
        title: track_title(properties),
        artists: metadata["xesam:artist"].clone(),
        url: if url["type"] == "s" {
            url["data"]
                .as_str()
                .filter(|value| !value.trim().is_empty())
                .map(str::to_owned)
        } else {
            None
        },
    }
}

fn publish_item(
    last: &mut u64,
    previous: Option<&RegisteredPlayer>,
    identity: ItemIdentity,
) -> io::Result<Option<PublishedItem>> {
    // A media URL can be shared by several items in a stream. Only the
    // player's current track object can establish item continuity.
    if identity.path.is_none() {
        return Ok(None);
    }
    if let Some(item) = previous
        .and_then(|player| player.item.as_ref())
        .filter(|item| item.identity == identity)
    {
        return Ok(Some(item.clone()));
    }
    *last = last
        .checked_add(1)
        .ok_or_else(|| io::Error::other("VOW exhausted media item identifiers for this link"))?;
    Ok(Some(PublishedItem {
        identity,
        serial: *last,
    }))
}

fn player_state(reply: &Value, service: &str) -> Option<MediaPlayer> {
    let properties = &reply["data"][0];
    let can = |property: &str| capability(properties, property) == Some(true);
    let controllable = can("CanControl");
    let can_play = controllable && can("CanPlay");
    let playback = match properties["PlaybackStatus"]["data"].as_str()? {
        "Playing" => MediaPlayback::Playing,
        "Paused" => MediaPlayback::Paused,
        "Stopped" if can_play && track_id(reply).is_some() => MediaPlayback::Stopped,
        _ => return None,
    };
    let seekable = controllable && can("CanSeek");
    Some(MediaPlayer {
        id: 0,
        name: service.strip_prefix(OWNER_PREFIX)?.to_owned(),
        title: track_title(properties),
        artist: track_artist(properties),
        playback,
        can_play,
        can_pause: controllable && can("CanPause"),
        can_next: controllable && can("CanGoNext"),
        can_previous: controllable && can("CanGoPrevious"),
        can_seek_backward: seekable,
        can_seek_forward: seekable,
        can_rewind: false,
        can_fast_forward: false,
        position_ms: position_us(reply).map(|position| position / 1_000),
        duration_ms: milliseconds(&properties["Metadata"]["data"]["mpris:length"]["data"])
            .filter(|&length| length != 0),
        seek_token: None,
    })
}

fn seekable_track(reply: &Value, path: Option<&str>) -> Option<SeekableTrack> {
    let position = position_us(reply)?;
    seek_track_metadata(reply, path).filter(|track| position <= track.duration_us)
}

fn position_us(reply: &Value) -> Option<u64> {
    let position = &reply["data"][0]["Position"];
    (position["type"] == "x")
        .then(|| microseconds(&position["data"]))
        .flatten()
}

fn seek_track_metadata(reply: &Value, path: Option<&str>) -> Option<SeekableTrack> {
    let properties = &reply["data"][0];
    let metadata = &properties["Metadata"]["data"];
    if properties["CanControl"]["data"].as_bool() != Some(true)
        || properties["CanSeek"]["data"].as_bool() != Some(true)
        || properties["Metadata"]["type"] != "a{sv}"
        || !matches!(
            properties["PlaybackStatus"]["data"].as_str(),
            Some("Playing" | "Paused")
        )
        || metadata["mpris:trackid"]["type"].as_str() != Some("o")
        || metadata["mpris:length"]["type"].as_str() != Some("x")
    {
        return None;
    }
    let duration_us = microseconds(&metadata["mpris:length"]["data"])?;
    if !(1..=MAX_SEEK_TIME_MS).contains(&(duration_us / 1_000)) {
        return None;
    }
    Some(SeekableTrack {
        path: path?.to_owned(),
        title: track_title(properties),
        duration_us,
    })
}

fn track_artist(properties: &Value) -> Option<String> {
    let value = &properties["Metadata"]["data"]["xesam:artist"];
    if value["type"] != "as" {
        return None;
    }
    let artists = value["data"]
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .collect::<Vec<_>>()
        .join(", ");
    (!artists.is_empty()).then_some(artists)
}

fn track_title(properties: &Value) -> Option<String> {
    properties["Metadata"]["data"]["xesam:title"]["data"]
        .as_str()
        .map(str::trim)
        .filter(|title| !title.is_empty())
        .map(str::to_owned)
}

fn microseconds(time: &Value) -> Option<u64> {
    u64::try_from(time.as_i64()?).ok()
}

fn milliseconds(time: &Value) -> Option<u64> {
    microseconds(time).map(|micros| micros / 1_000)
}

fn track_id(reply: &Value) -> Option<String> {
    track_path(&reply["data"][0]["Metadata"]["data"]["mpris:trackid"])
        .filter(|path| *path != NO_TRACK)
        .map(str::to_owned)
}

fn track_path(entry: &Value) -> Option<&str> {
    let track = entry["data"].as_str()?;
    let path = track.strip_prefix('/')?;
    (track.len() <= 1024
        && path.split('/').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        }))
    .then_some(track)
}

fn busctl(arguments: &[&str], deadline: Instant) -> io::Result<Vec<u8>> {
    let deadline = deadline.min(Instant::now() + BUS_TIMEOUT);
    remaining(deadline)?;
    let mut child = Command::new("busctl")
        .args([
            "--user",
            "--no-pager",
            "--auto-start=no",
            "--allow-interactive-authorization=no",
            "--json=short",
            "--timeout=250ms",
        ])
        .args(arguments)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let result = (|| {
        let mut output = child.stdout.take().expect("piped MPRIS stdout");
        let mut reply = Vec::new();
        let mut buffer = [0; 4096];
        loop {
            let mut descriptor = libc::pollfd {
                fd: output.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let wait = remaining(deadline)?.as_millis().saturating_add(1) as i32;
            // The pipe remains open, and poll borrows this descriptor only for this call.
            let ready = unsafe { libc::poll(&mut descriptor, 1, wait) };
            if ready < 0 {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(error);
            }
            if ready == 0 {
                return Err(io::Error::from(io::ErrorKind::TimedOut));
            }
            let count = output.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            if reply.len() + count > MAX_BUS_REPLY {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "MPRIS reply exceeds the allowed size",
                ));
            }
            reply.extend_from_slice(&buffer[..count]);
        }
        loop {
            if let Some(status) = child.try_wait()? {
                return if status.success() {
                    Ok(reply)
                } else {
                    Err(io::Error::other("MPRIS request failed"))
                };
            }
            thread::sleep(remaining(deadline)?.min(Duration::from_millis(2)));
        }
    })();
    if result.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

fn remaining(deadline: Instant) -> io::Result<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|duration| !duration.is_zero())
        .ok_or_else(|| io::Error::from(io::ErrorKind::TimedOut))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn seekable_reply() -> Value {
        json!({ "data": [{
            "PlaybackStatus": { "type": "s", "data": "Playing" },
            "CanControl": { "type": "b", "data": true },
            "CanPlay": { "type": "b", "data": true },
            "CanPause": { "type": "b", "data": true },
            "CanGoNext": { "type": "b", "data": true },
            "CanGoPrevious": { "type": "b", "data": true },
            "CanSeek": { "type": "b", "data": true },
            "Position": { "type": "x", "data": 12_000_000 },
            "Metadata": { "type": "a{sv}", "data": {
                "mpris:trackid": { "type": "o", "data": "/example/track/1" },
                "mpris:length": { "type": "x", "data": 50_000_000 },
                "xesam:title": { "type": "s", "data": "Test tone" }
            }}
        }]})
    }

    fn registration(reply: &Value, token: u32) -> RegisteredPlayer {
        let track = track_id(reply);
        let mut state = player_state(reply, "org.mpris.MediaPlayer2.test").unwrap();
        state.id = 1;
        state.seek_token = Some(token);
        let observed_at = Instant::now();
        RegisteredPlayer {
            owner: ":1.1".into(),
            service: format!("{OWNER_PREFIX}test"),
            confirmed: true,
            observed_at,
            position_observed_at: observed_at,
            state,
            seekable_track: seekable_track(reply, track.as_deref()),
            source_artwork: None,
            item: None,
            has_track_list: false,
            root_checked_at: observed_at,
            track_list_checked_at: None,
            track,
        }
    }

    fn artwork_publication_fixture(uri: &str) -> ArtworkPublication {
        let source = LocalArtwork::from_mpris_uri(uri).unwrap();
        ArtworkPublication {
            track: Arc::new(ArtworkTrack {
                path: Some("/fixture/item".into()),
                title: Some("Fixture".into()),
                artists: Value::Null,
                url: None,
                uri: uri.into(),
            }),
            item: ArtworkItem::Identified(1),
            source: match source.key() {
                LocalArtworkKey::File {
                    path,
                    device,
                    inode,
                    size,
                    modified,
                    changed,
                } => LocalArtworkKey::File {
                    path: path.clone(),
                    device: *device,
                    inode: *inode,
                    size: *size,
                    modified: *modified,
                    changed: *changed,
                },
                _ => panic!("file fixture"),
            },
            retry_after: None,
            decode: Decode::Submitted,
        }
    }

    #[test]
    fn artwork_acquisition_failure_preserves_cached_cover_and_recovery() {
        let fixture = crate::media_art::local_cover_fixture();
        let source = LocalArtwork::from_mpris_uri(fixture.uri()).unwrap();
        let LocalArtworkKey::File { path, .. } = source.key() else {
            panic!("file fixture")
        };
        let directory = path.parent().unwrap();
        let absent = directory.with_extension("temporarily-unavailable");
        let previous = artwork_publication_fixture(fixture.uri());
        let now = Instant::now();
        // Move the containing directory, preserving the image inode and timestamps.
        std::fs::rename(directory, &absent).unwrap();
        let unavailable = LocalArtwork::from_mpris_uri(fixture.uri());
        std::fs::rename(&absent, directory).unwrap();
        assert!(unavailable.is_none());
        assert_eq!(
            previous.update(Some(&previous.track), previous.item, None, now),
            ArtworkUpdate::Keep
        );
        let recovered = LocalArtwork::from_mpris_uri(fixture.uri()).unwrap();
        assert_eq!(
            previous.update(
                Some(&previous.track),
                previous.item,
                Some(recovered.key()),
                now
            ),
            ArtworkUpdate::Keep
        );
    }

    #[test]
    fn artwork_authoritative_removal_and_changed_source_replace_cached_cover() {
        let fixture = crate::media_art::local_cover_fixture();
        let replacement = crate::media_art::local_cover_fixture();
        let previous = artwork_publication_fixture(fixture.uri());
        let next = LocalArtwork::from_mpris_uri(replacement.uri()).unwrap();
        let now = Instant::now();
        assert_eq!(
            previous.update(None, previous.item, None, now),
            ArtworkUpdate::Replace
        );
        assert_eq!(
            previous.update(Some(&previous.track), ArtworkItem::Identified(2), None, now),
            ArtworkUpdate::Replace
        );
        assert_eq!(
            previous.update(Some(&previous.track), previous.item, Some(next.key()), now),
            ArtworkUpdate::Replace
        );
        let changed_track = Arc::new(ArtworkTrack {
            uri: replacement.uri().into(),
            path: previous.track.path.clone(),
            title: previous.track.title.clone(),
            artists: Value::Null,
            url: None,
        });
        assert_eq!(
            previous.update(Some(&changed_track), previous.item, None, now),
            ArtworkUpdate::Replace
        );
    }

    #[test]
    fn artwork_failed_publication_retries_after_source_recovers() {
        let fixture = crate::media_art::local_cover_fixture();
        let mut previous = artwork_publication_fixture(fixture.uri());
        let now = Instant::now();
        previous.decode = Decode::Failed;
        previous.retry_after = Some(now + RESCAN);
        assert_eq!(
            previous.update(
                Some(&previous.track),
                previous.item,
                Some(&previous.source),
                now
            ),
            ArtworkUpdate::Keep
        );
        assert_eq!(
            previous.update(Some(&previous.track), previous.item, None, now + RESCAN),
            ArtworkUpdate::Keep
        );
        assert_eq!(
            previous.update(
                Some(&previous.track),
                previous.item,
                Some(&previous.source),
                now + RESCAN
            ),
            ArtworkUpdate::Acquire
        );
    }

    #[test]
    fn a_missing_position_preserves_only_the_recent_matching_timeline() {
        let full = seekable_reply();
        let player = registration(&full, 7);
        let mut players = Players {
            active: vec![player.clone()],
            last_seek_token: 7,
            ..Players::default()
        };
        let cache = Mutex::new(players.active.clone());
        let entries = |_| {
            Ok(vec![BusEntry {
                name: player.service.clone(),
                connection: Some(player.owner.clone()),
            }])
        };
        let running = AtomicBool::new(false);
        let scan = |players: &mut Players, reply: &Value| {
            players
                .discover(&running, &cache, entries, |_, _| Ok(reply.clone()))
                .unwrap();
        };
        let mut paused = full.clone();
        let props = paused["data"][0].as_object_mut().unwrap();
        props.remove("Position");
        props.get_mut("PlaybackStatus").unwrap()["data"] = json!("Paused");
        scan(&mut players, &paused);
        let latest = &players.active[0];
        assert_eq!(latest.state.playback, MediaPlayback::Paused);
        assert_eq!(latest.state.position_ms, Some(12_000));
        assert_eq!(latest.state.seek_token, Some(7));
        assert!(latest
            .absolute_target(
                &paused,
                MediaSeek {
                    track_token: 7,
                    position_ms: 5_000
                }
            )
            .is_none());

        // A malformed variant is also an unknown position, even with a numeric payload.
        paused["data"][0]["Position"] = json!({"type": "s", "data": 45_000_000});
        scan(&mut players, &paused);
        assert_eq!(players.active[0].state.position_ms, Some(12_000));
        assert_eq!(
            players.active[0].position_observed_at,
            player.position_observed_at
        );
        scan(&mut players, &full);
        assert_eq!(players.active[0].state.seek_token, Some(7));

        let latest = players.active[0].clone();
        // A newer playback observation must not renew the age of the last position.
        players.active[0].position_observed_at = Instant::now() - OBSERVATION_GRACE;
        scan(&mut players, &paused);
        assert_eq!(players.active[0].state.playback, MediaPlayback::Paused);
        assert!(players.active[0].state.position_ms.is_none());
        assert!(players.active[0].state.seek_token.is_none());

        // The same bound applies when the next scan cannot read the owner list.
        players.active[0] = latest.clone();
        players.active[0].position_observed_at = Instant::now() - OBSERVATION_GRACE;
        players.expire(Instant::now());
        assert!(players.active[0].state.position_ms.is_none());
        assert!(players.active[0].state.seek_token.is_none());

        players.active[0] = latest.clone();
        paused["data"][0]["CanSeek"]["data"] = json!(false);
        scan(&mut players, &paused);
        assert!(!players.active[0].state.can_seek_forward);
        assert!(players.active[0].state.seek_token.is_none());

        players.active[0] = latest;
        paused["data"][0]["CanSeek"]["data"] = json!(true);
        paused["data"][0]["Metadata"]["data"]["mpris:trackid"]["data"] = json!("/example/track/2");
        scan(&mut players, &paused);
        assert!(players.active[0].state.position_ms.is_none());
        assert!(players.active[0].state.seek_token.is_none());
        players
            .discover(&running, &cache, |_| Ok(Vec::new()), |_, _| unreachable!())
            .unwrap();
        assert!(players.active.is_empty());
    }

    #[test]
    fn failed_queries_retry_in_the_same_scan_while_healthy_owners_stay_actionable() {
        let stopped = AtomicBool::new(false);
        let alpha = registration(&seekable_reply(), 1);
        let mut beta = alpha.clone();
        beta.owner = ":1.2".into();
        beta.state.id = 2;
        let mut players = Players {
            active: vec![alpha, beta],
            ..Players::default()
        };
        let cache = Mutex::new(players.active.clone());
        let list = || {
            [("Aardvark", ":1.3"), ("Alpha", ":1.1"), ("Beta", ":1.2")]
                .map(|(name, owner)| BusEntry {
                    name: format!("{OWNER_PREFIX}{name}"),
                    connection: Some(owner.into()),
                })
                .into_iter()
                .collect()
        };
        let query = |owner: &str| {
            let mut properties = seekable_reply();
            if owner == ":1.3" {
                properties["data"][0]["PlaybackStatus"]["data"] = json!("Stopped");
                properties["data"][0]["CanPlay"]["data"] = json!(false);
            }
            properties
        };
        let mut lists = 0;
        players
            .discover(
                &stopped,
                &cache,
                |_| {
                    lists += 1;
                    if lists == 1 {
                        return Err(io::ErrorKind::TimedOut.into());
                    }
                    assert!(cache.lock().unwrap().iter().all(|player| !player.confirmed));
                    Ok(list())
                },
                |owner, _| Ok(query(owner)),
            )
            .unwrap();
        assert_eq!(lists, 2);
        cache.lock().unwrap().clone_from(&players.active);
        let mut reads = Vec::new();
        players
            .discover(
                &stopped,
                &cache,
                |_| Ok(list()),
                |owner, _| {
                    reads.push(owner.to_owned());
                    let mut properties = query(owner);
                    if owner == ":1.1" {
                        if reads.len() == 1 {
                            return Err(io::ErrorKind::TimedOut.into());
                        }
                        let cached = cache.lock().unwrap();
                        assert!(cached.iter().any(|p| p.owner == ":1.1" && !p.confirmed));
                        assert!(cached.iter().any(|p| p.owner == ":1.2" && p.confirmed));
                        properties["data"][0]["CanSeek"]["data"] = json!(false);
                    }
                    Ok(properties)
                },
            )
            .unwrap();
        assert_eq!(reads, [":1.1", ":1.1", ":1.2", ":1.3"]);
        assert_eq!(players.active.len(), 2);
        assert_eq!(players.active[0].state.id, 1);
        assert_eq!(players.active[0].state.seek_token, None);
        assert_eq!(players.active[1].state.id, 2);
    }

    #[test]
    fn an_incomplete_capability_report_retains_unknowns_and_applies_typed_withdrawals() {
        let player = registration(&seekable_reply(), 7);
        let mut players = Players {
            active: vec![player.clone()],
            ..Players::default()
        };
        let cache = Mutex::new(players.active.clone());
        let entries = |_| {
            Ok(vec![BusEntry {
                name: player.service.clone(),
                connection: Some(player.owner.clone()),
            }])
        };
        let mut partial = seekable_reply();
        let props = partial["data"][0].as_object_mut().unwrap();
        props.remove("CanPause");
        props.insert("CanPlay".into(), json!({"type":"s","data":false}));
        props.insert("CanGoNext".into(), json!({"type":"b","data":false}));
        let mut reads = 0;
        players
            .discover(&AtomicBool::new(false), &cache, entries, |_, _| {
                reads += 1;
                Ok(partial.clone())
            })
            .unwrap();
        assert_eq!(reads, 2);
        let retained = &players.active[0];
        assert!(!retained.confirmed && retained.state.can_play && retained.state.can_pause);
        assert!(!retained.state.can_next);
        assert_eq!(retained.state.seek_token, Some(7));
        assert_eq!(retained.observed_at, player.observed_at);
        assert!(!cache.lock().unwrap()[0].state.can_next);

        // CanControl=false withdraws all controls even if the provider omitted the other flags.
        let disabled = json!({"data":[{"PlaybackStatus":{"type":"s","data":"Paused"},"CanControl":{"type":"b","data":false}}]});
        players.owner_retries.clear();
        players
            .discover(&AtomicBool::new(false), &cache, entries, |_, _| {
                Ok(disabled.clone())
            })
            .unwrap();
        let fresh = &players.active[0];
        assert!(fresh.confirmed);
        assert!(
            !fresh.state.can_pause && !fresh.state.can_play && fresh.state.seek_token.is_none()
        );
    }

    #[test]
    fn stopped_players_retain_their_row_until_track_absence_is_confirmed() {
        let mut stopped = seekable_reply();
        stopped["data"][0]["PlaybackStatus"]["data"] = json!("Stopped");
        let player = registration(&stopped, 7);
        let entries = |_| {
            Ok(vec![BusEntry {
                name: player.service.clone(),
                connection: Some(player.owner.clone()),
            }])
        };
        let running = AtomicBool::new(false);
        for metadata in [
            None,
            Some(json!({"type":"s","data":"pending"})),
            Some(json!({"type":"a{sv}","data":null})),
            Some(
                json!({"type":"a{sv}","data":{"mpris:trackid":{"type":"s","data":"/wrong/type"}}}),
            ),
        ] {
            let mut players = Players {
                active: vec![player.clone()],
                ..Players::default()
            };
            let cache = Mutex::new(players.active.clone());
            let mut incomplete = stopped.clone();
            let fields = incomplete["data"][0].as_object_mut().unwrap();
            if let Some(metadata) = metadata {
                fields.insert("Metadata".into(), metadata);
            } else {
                fields.remove("Metadata");
            }
            let mut reads = 0;
            players
                .discover(&running, &cache, entries, |_, _| {
                    reads += 1;
                    Ok(incomplete.clone())
                })
                .unwrap();
            assert_eq!(reads, 2);
            assert_eq!(players.snapshot(), vec![player.state.clone()]);
            assert!(!players.active[0].confirmed);

            players.owner_retries.clear();
            players
                .discover(&running, &cache, entries, |_, _| Ok(stopped.clone()))
                .unwrap();
            assert_eq!(players.active[0].state.id, player.state.id);
            assert!(players.active[0].confirmed);
            assert!(players.active[0].state.can_play);
        }

        for (can_play, metadata) in [
            (true, json!({})),
            (true, json!({"mpris:trackid":{"type":"o","data":NO_TRACK}})),
            (false, Value::Null),
        ] {
            let mut players = Players {
                active: vec![player.clone()],
                ..Players::default()
            };
            let cache = Mutex::new(players.active.clone());
            let mut cleared = stopped.clone();
            cleared["data"][0]
                .as_object_mut()
                .unwrap()
                .remove("CanPause");
            cleared["data"][0]["CanPlay"]["data"] = json!(can_play);
            cleared["data"][0]["Metadata"]["data"] = metadata;
            let mut reads = 0;
            players
                .discover(&running, &cache, entries, |_, _| {
                    reads += 1;
                    Ok(cleared.clone())
                })
                .unwrap();
            assert_eq!(reads, 1);
            assert!(players.active.is_empty() && cache.lock().unwrap().is_empty());
        }
    }

    #[test]
    fn repeated_failed_reads_back_off_until_the_source_recovers() {
        let mut retry = QueryRetry::default();
        let stopped = AtomicBool::new(false);
        let deadline = Instant::now() + SCAN_BUDGET;
        let mut calls = 0;
        assert!(retry
            .read(
                &stopped,
                deadline,
                |_| {
                    calls += 1;
                    Err::<(), _>(io::ErrorKind::TimedOut.into())
                },
                || {}
            )
            .is_err());
        assert_eq!(calls, 2);
        let backed_off = retry.retry_after.unwrap();
        for _ in 0..3 {
            assert_eq!(
                retry
                    .read::<()>(
                        &stopped,
                        deadline,
                        |_| panic!("duplicate read during backoff"),
                        || panic!("duplicate cache invalidation")
                    )
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::WouldBlock
            );
            assert_eq!(retry.retry_after, Some(backed_off));
        }
        retry.retry_after = Some(Instant::now());
        assert!(retry
            .read(
                &stopped,
                deadline,
                |_| {
                    calls += 1;
                    Err::<(), _>(io::ErrorKind::TimedOut.into())
                },
                || {}
            )
            .is_err());
        assert_eq!(calls, 3);
        retry.retry_after = Some(Instant::now());
        assert!(retry
            .read(
                &stopped,
                deadline,
                |_| Ok(()),
                || panic!("healthy query failed")
            )
            .is_ok());
        assert!(retry.retry_after.is_none());
        stopped.store(true, Ordering::Release);
        assert_eq!(
            retry
                .read::<()>(
                    &stopped,
                    deadline,
                    |_| panic!("read after disconnect"),
                    || {}
                )
                .unwrap_err()
                .kind(),
            io::ErrorKind::Interrupted
        );
    }

    fn assert_inert_presentation(display: &MediaPlayer, original: &MediaPlayer) {
        assert_eq!((display.id, &display.name, &display.title, &display.artist, display.duration_ms),
            (original.id, &original.name, &original.title, &original.artist, original.duration_ms));
        assert_eq!(display.playback, MediaPlayback::Unknown);
        assert_eq!(display.position_ms, None);
        assert_eq!(display.seek_token, None);
        for action in [MediaAction::Play, MediaAction::Pause, MediaAction::PlayPause,
            MediaAction::Next, MediaAction::Previous, MediaAction::SeekForward,
            MediaAction::SeekBackward, MediaAction::Rewind, MediaAction::FastForward,
            MediaAction::SeekTo] {
            assert!(!display.supports(action), "inert row supports {action:?}");
        }
    }

    #[test]
    fn failed_provider_list_keeps_inert_display_without_extending_action_cache() {
        let mut old = registration(&seekable_reply(), 7);
        old.observed_at -= OBSERVATION_GRACE;
        old.position_observed_at = old.observed_at;
        let original = old.state.clone();
        let in_flight = old.clone();
        let mut players = Players { active: vec![old], ..Players::default() };
        let cache = Mutex::new(players.active.clone());
        let stopped = AtomicBool::new(false);
        assert!(players.discover(&stopped, &cache,
            |_| Err(io::ErrorKind::TimedOut.into()),
            |_, _| panic!("failed list queried owners"),
        ).is_err());
        let now = Instant::now();
        for elapsed in [Duration::ZERO, Duration::from_secs(30), Duration::from_secs(600)] {
            players.list_failed(now + elapsed);
            players.refresh_action_cache(&cache, now + elapsed);
            assert_eq!(players.active.len(), 1);
            assert!(cache.lock().unwrap().is_empty());
            assert_inert_presentation(&players.snapshot()[0], &original);
        }
        assert_eq!(in_flight.control(MediaAction::Pause, None,
            |_, _| panic!("expired cache queried"),
            |_, _, _| panic!("expired cache resolved"),
            |_, _| !cache.lock().unwrap().is_empty(),
            |_| panic!("expired cache dispatched")), MediaControlResult::Unavailable);
    }

    #[test]
    fn failed_getall_retains_identity_until_valid_observation_restores_actions() {
        let reply = seekable_reply();
        let mut old = registration(&reply, 7);
        old.observed_at -= OBSERVATION_GRACE;
        old.position_observed_at = old.observed_at;
        // Exercise the formerly ambient root GetAll path without waiting on wall time.
        old.root_checked_at -= ARTWORK_RETRY;
        let original = old.state.clone();
        let service = old.service.clone();
        let owner = old.owner.clone();
        let list = || vec![BusEntry { name: service.clone(), connection: Some(owner.clone()) }];
        let mut players = Players { active: vec![old], last_id: original.id,
            last_seek_token: 7, ..Players::default() };
        let root_reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted_reads = root_reads.clone();
        let root_identity = original.name.clone();
        players.root_properties = Some(Box::new(move |queried_owner, _| {
            assert_eq!(queried_owner, ":1.1");
            counted_reads.fetch_add(1, Ordering::Relaxed);
            Some(json!({ "data": [{
                "Identity": { "type": "s", "data": root_identity },
                "HasTrackList": { "type": "b", "data": false }
            }]}))
        }));
        let cache = Mutex::new(players.active.clone());
        let stopped = AtomicBool::new(false);
        players.discover(&stopped, &cache, |_| Ok(list()),
            |_, _| Err(io::ErrorKind::TimedOut.into())).unwrap();
        players.refresh_action_cache(&cache, Instant::now());
        assert!(cache.lock().unwrap().is_empty());
        assert_inert_presentation(&players.snapshot()[0], &original);
        assert_eq!(players.active[0].control(MediaAction::Pause, None,
            |_, _| panic!("expired row queried"),
            |_, _, _| panic!("expired row resolved"),
            |_, _| panic!("expired row validated"),
            |_| panic!("expired row dispatched")), MediaControlResult::Unavailable);
        assert_eq!(root_reads.load(Ordering::Relaxed), 0);
        players.owner_retries.clear();
        players.discover(&stopped, &cache, |_| Ok(list()), |_, _| Ok(reply.clone())).unwrap();
        players.refresh_action_cache(&cache, Instant::now());
        assert_eq!(root_reads.load(Ordering::Relaxed), 1);
        let restored = &players.active[0];
        assert_eq!(restored.state.id, original.id);
        assert_eq!(restored.state.name, original.name);
        assert_eq!(restored.state.title, original.title);
        assert!(restored.confirmed && restored.state.can_pause);
        assert!(restored.state.position_ms.is_some());
        assert_ne!(restored.state.seek_token, Some(7));
        assert_eq!(cache.lock().unwrap().len(), 1);
    }

    #[test]
    fn inert_provider_rows_retire_on_confirmed_absence_or_owner_replacement() {
        let stopped = AtomicBool::new(false);
        for mode in 0..3 {
            let mut old = registration(&seekable_reply(), 7);
            old.observed_at -= OBSERVATION_GRACE;
            let service = old.service.clone();
            let owner = old.owner.clone();
            let mut players = Players { active: vec![old], ..Players::default() };
            let cache = Mutex::new(players.active.clone());
            players.list_failed(Instant::now());
            let list = match mode {
                0 => Vec::new(),
                1 => vec![BusEntry { name: service, connection: Some(owner) }],
                _ => vec![BusEntry { name: service, connection: Some(":1.99".into()) }],
            };
            let mut withdrawn = seekable_reply();
            withdrawn["data"][0]["PlaybackStatus"]["data"] = json!("Stopped");
            withdrawn["data"][0]["CanPlay"]["data"] = json!(false);
            players.discover(&stopped, &cache, |_| Ok(list.iter().map(|e| BusEntry {
                name: e.name.clone(), connection: e.connection.clone(),
            }).collect()), |_, _| if mode == 1 { Ok(withdrawn.clone()) }
                else { Err(io::ErrorKind::TimedOut.into()) }).unwrap();
            players.refresh_action_cache(&cache, Instant::now());
            assert!(players.snapshot().is_empty(), "mode {mode}");
            assert!(cache.lock().unwrap().is_empty(), "mode {mode}");
        }
    }

    #[test]
    fn stale_confirmed_command_is_denied_before_any_provider_or_action_call() {
        let mut old = registration(&seekable_reply(), 7);
        old.observed_at -= OBSERVATION_GRACE;
        assert!(old.confirmed && old.state.can_pause);
        // No scan/cache refresh: an already captured clone enforces its own lease.
        assert_eq!(old.control(MediaAction::Pause, None,
            |_, _| panic!("expired confirmed clone queried"),
            |_, _, _| panic!("expired confirmed clone resolved"),
            |_, _| true,
            |_| panic!("expired confirmed clone dispatched")), MediaControlResult::Unavailable);
    }

    #[test]
    fn inert_capacity_never_displaces_a_recent_unchecked_command_owner() {
        let now = Instant::now();
        let make = |id: u32, at| {
            let mut p = registration(&seekable_reply(), id);
            p.state.id = id;
            p.owner = format!(":1.{id}");
            p.observed_at = at;
            p
        };
        let recent = MAX_MEDIA_PLAYERS as u32;
        let new_id = recent + 1;
        let mut players = Players {
            active: (1..=recent).map(|id| make(id,
                if id == recent { now } else { now - OBSERVATION_GRACE })).collect(),
            ..Players::default()
        };
        // Existing visual order puts every stale row before the recent one.
        let names: Vec<_> = (1..=new_id).map(|id| format!(":1.{id}")).collect();
        let listed = names.iter().enumerate().map(|(index, name)| (name.as_str(), index)).collect();
        let checked = HashSet::from([names.last().unwrap().as_str()]);
        players.reconcile(&listed, &checked, &[make(new_id, now)], now);
        assert_eq!(players.active.len(), MAX_MEDIA_PLAYERS);
        let cache = Mutex::new(Vec::new());
        players.refresh_action_cache(&cache, now);
        let ids: Vec<_> = cache.lock().unwrap().iter().map(|p| p.state.id).collect();
        assert_eq!(ids, [recent, new_id]);
        assert!(players.active.iter().filter(|p| p.state.id < recent)
            .all(|p| p.state.playback == MediaPlayback::Unknown));
    }

    #[test]
    fn incomplete_scans_keep_listed_display_rows_but_expire_actions_and_apply_confirmed_updates() {
        let start = Instant::now();
        let make_player = |id: u32| {
            let mut player = registration(&seekable_reply(), id);
            player.state.id = id;
            player.owner = format!(":1.{id}");
            player.observed_at = start;
            player
        };
        let mut players = Players {
            active: (1..=4).map(make_player).collect(),
            ..Players::default()
        };
        // Player 1 timed out, 2 changed, 3 disappeared and 4 reported an ineligible state.
        let listed = HashMap::from([(":1.2", 0), (":1.1", 1), (":1.4", 2)]);
        let checked = HashSet::from([":1.2", ":1.4"]);
        let mut updated = make_player(2);
        updated.state.can_seek_forward = false;
        updated.observed_at += Duration::from_secs(1);
        let confirmed = [updated];

        for elapsed in [
            Duration::from_secs(1),
            OBSERVATION_GRACE - Duration::from_millis(1),
        ] {
            players.reconcile(&listed, &checked, &confirmed, start + elapsed);
            assert_eq!(players.active.len(), 2);
            assert_eq!(players.active[0].state, confirmed[0].state);
            assert_eq!(players.active[1].state.id, 1);
            assert_eq!(players.active[1].observed_at, start);
        }
        players.expire(start + OBSERVATION_GRACE);
        assert_eq!(players.active.len(), 2);
        assert_eq!(players.active[0].state, confirmed[0].state);
        assert_inert_presentation(&players.active[1].state, &make_player(1).state);
        let cache = Mutex::new(Vec::new());
        players.refresh_action_cache(&cache, start + OBSERVATION_GRACE);
        assert_eq!(cache.lock().unwrap().iter().map(|p| p.state.id).collect::<Vec<_>>(), [2]);
    }

    #[test]
    fn a_tap_on_an_unconfirmed_player_checks_the_live_owner_capability_and_link_before_one_call() {
        let mut reply = seekable_reply();
        reply["data"][0]["CanPause"]["data"] = json!(true);
        let mut player = registration(&reply, 7);
        player.confirmed = false;
        let mut latest = player.clone();
        latest.observed_at += Duration::from_millis(1);
        let mut calls = Vec::new();
        let mut tap = |reply: &Value, owner: Option<&str>, current: Option<&RegisteredPlayer>| {
            player.control(
                MediaAction::Pause,
                None,
                |unique, _| {
                    assert_eq!(unique, ":1.1");
                    Ok(reply.clone())
                },
                |service, unique, _| {
                    assert_eq!(service, "org.mpris.MediaPlayer2.test");
                    owner == Some(unique)
                },
                |live, _| {
                    current
                        .is_some_and(|p| p.permits_revalidated(&player, MediaAction::Pause, live))
                },
                |args| {
                    calls.push(args[0].to_owned());
                    MediaControlResult::Failed
                },
            )
        };
        // A method can take effect even if busctl loses its reply. Keep that one result.
        assert_eq!(
            tap(&reply, Some(":1.1"), Some(&latest)),
            MediaControlResult::Failed
        );
        for owner in [None, Some(":1.2")] {
            assert_eq!(
                tap(&reply, owner, Some(&latest)),
                MediaControlResult::Unavailable
            );
        }
        assert_eq!(
            tap(&reply, Some(":1.1"), None),
            MediaControlResult::Unavailable
        );
        latest.state.can_pause = false;
        assert_eq!(
            tap(&reply, Some(":1.1"), Some(&latest)),
            MediaControlResult::Unavailable
        );
        reply["data"][0]["CanPause"]["data"] = json!(false);
        assert_eq!(
            tap(&reply, Some(":1.1"), Some(&player)),
            MediaControlResult::Unavailable
        );
        assert_eq!(calls, ["Pause"]);
        player.observed_at -= OBSERVATION_GRACE;
        assert_eq!(
            player.control(
                MediaAction::Pause,
                None,
                |_, _| panic!("expired row queried"),
                |_, _, _| false,
                |_, _| false,
                |_| panic!("expired row acted on")
            ),
            MediaControlResult::Unavailable
        );
    }

    #[test]
    fn a_tap_on_an_unconfirmed_timeline_binds_the_action_to_the_displayed_track() {
        let mut reply = seekable_reply();
        let mut player = registration(&reply, 7);
        player.confirmed = false;
        let seek = Some(MediaSeek {
            track_token: 7,
            position_ms: 4_321,
        });
        let mut targets = Vec::new();
        let mut tap = |reply: &Value, action, absolute| {
            player.control(
                action,
                absolute,
                |_, _| Ok(reply.clone()),
                |_, _, _| true,
                |_, _| true,
                |args| {
                    assert_eq!(args[..3], ["SetPosition", "ox", "/example/track/1"]);
                    targets.push(args[3].to_owned());
                    MediaControlResult::Applied
                },
            )
        };
        reply["data"][0]["Position"]["data"] = json!(24_000_500);
        assert_eq!(
            tap(&reply, MediaAction::SeekForward, None),
            MediaControlResult::Applied
        );
        assert_eq!(
            tap(&reply, MediaAction::SeekTo, seek),
            MediaControlResult::Applied
        );
        reply["data"][0]["Metadata"]["data"]["mpris:trackid"]["data"] = json!("/example/track/2");
        assert_eq!(
            tap(&reply, MediaAction::SeekForward, None),
            MediaControlResult::Unavailable
        );
        assert_eq!(
            tap(&reply, MediaAction::SeekTo, seek),
            MediaControlResult::Unavailable
        );
        assert_eq!(targets, ["34000500", "4321000"]);
    }

    #[test]
    fn confirmed_track_bound_seeks_retry_only_reads_and_check_scope_before_dispatch() {
        use std::cell::Cell;
        let good = seekable_reply();
        let mut invalid = good.clone();
        invalid["data"][0]["Position"]["type"] = json!("s");
        let mut other = good.clone();
        other["data"][0]["Metadata"]["data"]["mpris:trackid"]["data"] = json!("/example/track/2");
        let player = registration(&good, 7);
        for (second, applied) in [(&invalid, false), (&other, false), (&good, true)] {
            let mut reads = 0;
            let mut mutations = 0;
            let result = player.control(
                MediaAction::SeekForward,
                None,
                |_, _| {
                    reads += 1;
                    Ok(if reads == 1 {
                        invalid.clone()
                    } else {
                        second.clone()
                    })
                },
                |_, _, _| true,
                |_, _| true,
                |args| {
                    mutations += 1;
                    assert_eq!(args, ["SetPosition", "ox", "/example/track/1", "22000000"]);
                    MediaControlResult::Applied
                },
            );
            assert_eq!(reads, 2);
            assert_eq!(mutations, usize::from(applied));
            assert_eq!(result == MediaControlResult::Applied, applied);
        }
        for (action, seek) in [
            (
                MediaAction::SeekTo,
                Some(MediaSeek {
                    track_token: 7,
                    position_ms: 123,
                }),
            ),
            (MediaAction::SeekBackward, None),
        ] {
            let connected = Cell::new(true);
            assert_eq!(
                player.control(
                    action,
                    seek,
                    |_, _| {
                        connected.set(false);
                        Ok(good.clone())
                    },
                    |_, _, _| true,
                    |_, _| connected.get(),
                    |_| panic!("control after disconnect")
                ),
                MediaControlResult::Unavailable
            );
        }
        let mut stream = good.clone();
        stream["data"][0]["Metadata"]["data"]
            .as_object_mut()
            .unwrap()
            .remove("mpris:length");
        for confirmed in [true, false] {
            let mut live_stream = registration(&stream, 1);
            live_stream.state.seek_token = None;
            live_stream.confirmed = confirmed;
            assert_eq!(
                live_stream.control(
                    MediaAction::SeekForward,
                    None,
                    |_, _| Ok(stream.clone()),
                    |_, _, _| true,
                    |_, _| true,
                    |args| {
                        assert_eq!(args, ["SetPosition", "ox", "/example/track/1", "22000000"]);
                        MediaControlResult::Applied
                    }
                ),
                MediaControlResult::Applied
            );
        }
        assert!(player.relative_target(&stream, true).is_none());
        let mut legacy = player;
        legacy.track = None;
        legacy.seekable_track = None;
        legacy.state.seek_token = None;
        for (action, method) in [
            (MediaAction::SeekForward, "Seek"),
            (MediaAction::Pause, "Pause"),
            (MediaAction::Next, "Next"),
        ] {
            assert_eq!(
                legacy.control(
                    action,
                    None,
                    |_, _| panic!("unexpected preflight"),
                    |_, _, _| panic!("unexpected owner query"),
                    |_, confirmed| confirmed,
                    |args| {
                        assert_eq!(args[0], method);
                        MediaControlResult::Applied
                    }
                ),
                MediaControlResult::Applied
            );
        }
    }

    #[test]
    fn seek_tokens_follow_the_track_without_following_playback_position() {
        let mut reply = seekable_reply();
        let cached = registration(&reply, 1);
        let mut token = 1;
        reply["data"][0]["Position"]["data"] = json!(23_000_000);
        let track = track_id(&reply);
        let timeline = seekable_track(&reply, track.as_deref());
        assert_eq!(
            seek_token(&mut token, Some(&cached), timeline.as_ref()),
            Some(1)
        );
        reply["data"][0]["Metadata"]["data"]["mpris:trackid"]["data"] = json!("/example/track/2");
        let track = track_id(&reply);
        let timeline = seekable_track(&reply, track.as_deref());
        assert_eq!(
            seek_token(&mut token, Some(&cached), timeline.as_ref()),
            Some(2)
        );
    }

    #[test]
    fn identified_artwork_survives_seek_flaps_but_rotates_for_a_different_path() {
        let mut reply = seekable_reply();
        reply["data"][0]["Metadata"]["data"]["mpris:artUrl"] =
            json!({"type": "s", "data": "file:///tmp/generated-cover.png"});
        let old = registration(&reply, 7);
        let mut players = Players {
            active: vec![old.clone()],
            last_seek_token: 7,
            ..Players::default()
        };
        let cache = Mutex::new(players.active.clone());
        let stopped = AtomicBool::new(false);
        let scan = |players: &mut Players, reply: &Value| {
            players
                .discover(
                    &stopped,
                    &cache,
                    |_| {
                        Ok(vec![BusEntry {
                            name: old.service.clone(),
                            connection: Some(old.owner.clone()),
                        }])
                    },
                    |_, _| Ok(reply.clone()),
                )
                .unwrap();
        };
        scan(&mut players, &reply);
        let first = players.active[0].clone();
        assert!(first.artwork_item() == ArtworkItem::Identified(1));
        reply["data"][0]["CanSeek"]["data"] = json!(false);
        scan(&mut players, &reply);
        assert_eq!(players.active[0].state.seek_token, None);
        assert!(players.active[0].artwork_item() == first.artwork_item());
        reply["data"][0]["CanSeek"]["data"] = json!(true);
        reply["data"][0]["Position"]["data"] = json!(22_000_000);
        scan(&mut players, &reply);
        assert_eq!(players.active[0].state.seek_token, Some(8));
        assert!(players.active[0].artwork_item() == first.artwork_item());
        assert!(players.active[0].source_artwork == first.source_artwork);

        // GetAll still identifies the track but stops providing Position.
        // Let the actual observation grace expire without waiting on wall time.
        reply["data"][0].as_object_mut().unwrap().remove("Position");
        players.active[0].position_observed_at = Instant::now() - OBSERVATION_GRACE;
        scan(&mut players, &reply);
        assert!(players.active[0].state.position_ms.is_none());
        assert!(players.active[0].state.seek_token.is_none());
        assert!(players.active[0].artwork_item() == first.artwork_item());
        reply["data"][0]["Position"] = json!({"type":"x", "data":23_000_000});
        scan(&mut players, &reply);
        assert_eq!(players.active[0].state.seek_token, Some(9));
        assert!(players.active[0].artwork_item() == first.artwork_item());
        assert!(players.active[0].source_artwork == first.source_artwork);

        // Matching display labels and even the same artwork URL do not
        // identify the next item when its MPRIS track object changed.
        reply["data"][0]["Metadata"]["data"]["mpris:trackid"]["data"] = json!("/example/track/2");
        scan(&mut players, &reply);
        assert_eq!(players.active[0].state.id, first.state.id);
        assert_eq!(players.active[0].state.title, first.state.title);
        assert!(players.active[0].artwork_item() == ArtworkItem::Identified(2));
        assert!(players.active[0].source_artwork != first.source_artwork);
    }

    #[test]
    fn item_identity_requires_a_real_typed_track_path() {
        let mut reply = seekable_reply();
        let mut previous = registration(&reply, 7);
        assert!(previous.artwork_item() == ArtworkItem::Unknown(Some(7)));
        let mut last = 0;
        let metadata = &mut reply["data"][0]["Metadata"]["data"];
        metadata["mpris:trackid"]["type"] = json!("s");
        metadata["xesam:url"] = json!({"type": "s", "data": "file:///tmp/generated-stream"});
        assert!(
            publish_item(&mut last, Some(&previous), item_identity(&reply))
                .unwrap()
                .is_none()
        );
        let untyped = artwork_with_uri(&reply, "file:///tmp/generated-cover.png");
        reply["data"][0]["Metadata"]["data"]["mpris:trackid"]["data"] = json!("/example/track/2");
        assert!(artwork_with_uri(&reply, &untyped.uri) != untyped);
        assert!(
            publish_item(&mut last, Some(&previous), item_identity(&reply))
                .unwrap()
                .is_none()
        );

        reply["data"][0]["Metadata"]["data"]["mpris:trackid"] =
            json!({"type": "o", "data": NO_TRACK});
        assert!(
            publish_item(&mut last, Some(&previous), item_identity(&reply))
                .unwrap()
                .is_none()
        );

        reply["data"][0]["Metadata"]["data"]["mpris:trackid"] =
            json!({"type": "o", "data": "/example/track/1"});
        previous.item = publish_item(&mut last, Some(&previous), item_identity(&reply)).unwrap();
        assert!(previous.artwork_item() == ArtworkItem::Identified(1));
        reply["data"][0]["Metadata"]["data"]["mpris:trackid"]["data"] = json!("/example/track/2");
        assert_eq!(
            publish_item(&mut last, Some(&previous), item_identity(&reply))
                .unwrap()
                .unwrap()
                .serial,
            2
        );
    }

    #[test]
    fn absolute_seek_rechecks_the_current_track_and_bounds() {
        let mut reply = seekable_reply();
        let cached = registration(&reply, 7);
        let seek = |track_token, position_ms| MediaSeek {
            track_token,
            position_ms,
        };
        assert_eq!(
            cached.absolute_target(&reply, seek(7, 30_001)),
            Some(("/example/track/1".into(), 30_001_000)),
        );
        assert_eq!(
            cached.absolute_target(&reply, seek(7, 50_000)),
            Some(("/example/track/1".into(), 49_999_999)),
        );
        assert!(cached.absolute_target(&reply, seek(6, 30_001)).is_none());
        assert!(cached.absolute_target(&reply, seek(7, 50_001)).is_none());
        reply["data"][0]["CanSeek"]["data"] = json!(false);
        assert!(cached.absolute_target(&reply, seek(7, 30_001)).is_none());
        reply["data"][0]["CanSeek"]["data"] = json!(true);
        reply["data"][0]["Metadata"]["data"]["mpris:trackid"]["data"] = json!("/example/track/2");
        assert!(cached.absolute_target(&reply, seek(7, 30_001)).is_none());
    }

    #[test]
    fn track_list_art_requires_one_matching_entry_and_a_string_uri() {
        let id = json!({"type":"o","data":"/current"});
        let item =
            json!({"mpris:trackid":id,"mpris:artUrl":{"type":"s","data":"file:///generated"}});
        let reply = |items: Vec<Value>| json!({"type":"aa{sv}","data":[items]});
        assert_eq!(
            current_list_art_uri(&reply(vec![item.clone()]), &id),
            Some("file:///generated")
        );
        assert_eq!(current_list_art_uri(&reply(vec![]), &id), None);
        assert_eq!(
            current_list_art_uri(&reply(vec![item.clone(), item.clone()]), &id),
            None
        );
        let mut stale = item.clone();
        stale["mpris:trackid"]["data"] = json!("/other");
        assert_eq!(current_list_art_uri(&reply(vec![stale]), &id), None);
        let mut malformed = item;
        malformed["mpris:artUrl"]["type"] = json!("o");
        assert_eq!(current_list_art_uri(&reply(vec![malformed]), &id), None);
    }

    #[test]
    fn artwork_result_identity_includes_track_source_and_artist() {
        let mut reply = seekable_reply();
        let metadata = &mut reply["data"][0]["Metadata"]["data"];
        metadata["mpris:artUrl"] = json!({"type": "s", "data": "file:///tmp/cover.png"});
        metadata["xesam:artist"] = json!({"type": "as", "data": ["First"]});
        let initial = artwork_track(&reply).unwrap();
        let metadata = &mut reply["data"][0]["Metadata"]["data"];
        metadata["xesam:artist"]["data"] = json!(["Second"]);
        assert!(artwork_track(&reply).as_ref() != Some(&initial));
        let metadata = &mut reply["data"][0]["Metadata"]["data"];
        metadata["xesam:artist"]["data"] = json!(["First"]);
        metadata["mpris:artUrl"]["data"] = json!("file:///tmp/replacement.png");
        assert!(artwork_track(&reply).as_ref() != Some(&initial));
        reply["data"][0]["Metadata"]["data"]["mpris:artUrl"] = Value::Null;
        assert!(artwork_track(&reply).is_none());
    }

    #[test]
    fn seek_advertisement_requires_a_real_track_and_bounded_timeline() {
        let mut reply = seekable_reply();
        let track = track_id(&reply);
        assert!(seekable_track(&reply, track.as_deref()).is_some());
        reply["data"][0]["Position"]["data"] = Value::Null;
        assert!(seekable_track(&reply, track.as_deref()).is_none());
        reply["data"][0]["Position"]["data"] = json!(50_000_001);
        assert!(seekable_track(&reply, track.as_deref()).is_none());
        reply["data"][0]["Position"]["data"] = json!(12_000_000);
        reply["data"][0]["Metadata"]["data"]["mpris:length"]["data"] = json!(i64::MAX);
        assert!(seekable_track(&reply, track.as_deref()).is_none());
        reply["data"][0]["Metadata"]["data"]["mpris:trackid"]["data"] =
            json!("/org/mpris/MediaPlayer2/TrackList/NoTrack");
        assert!(track_id(&reply).is_none());
    }

    #[test]
    fn mpris_players_publish_capabilities_and_only_resumable_stopped_tracks() {
        let mut reply = json!({"type": "a{sv}", "data": [{
            "PlaybackStatus": {"type": "s", "data": "Playing"},
            "CanControl": {"type": "b", "data": true},
            "CanPlay": {"type": "b", "data": true},
            "CanGoNext": {"type": "b", "data": true},
            "Metadata": {"type": "a{sv}", "data": {
                "xesam:title": {"type": "s", "data": "Tone"},
                "xesam:url": {"type": "s", "data": "file:///user/private"}
            }}
        }]});
        let service = "org.mpris.MediaPlayer2.test";
        let player = player_state(&reply, service).unwrap();
        assert_eq!(player.title.as_deref(), Some("Tone"));
        assert!(player.can_play && player.can_next);
        assert!(!player.can_pause && !player.can_previous);
        reply["data"][0]["CanControl"]["data"] = json!(false);
        let player = player_state(&reply, service).unwrap();
        assert!(!player.can_play && !player.can_next);
        reply["data"][0]["PlaybackStatus"]["data"] = json!("Stopped");
        assert!(player_state(&reply, service).is_none());
        reply["data"][0]["CanControl"]["data"] = json!(true);
        reply["data"][0]["Metadata"]["data"]["mpris:trackid"] = json!({
            "type": "o", "data": "/org/mpris/MediaPlayer2/TrackList/NoTrack"
        });
        assert!(player_state(&reply, service).is_none());
        reply["data"][0]["Metadata"]["data"]["mpris:trackid"]["data"] = json!("/example/track/1");
        let resumable = player_state(&reply, service).unwrap();
        assert_eq!(resumable.playback, MediaPlayback::Stopped);
        assert!(resumable.supports(MediaAction::Play));
    }

    #[test]
    fn only_current_unique_mpris_owners_are_addressable() {
        let mut entry = BusEntry {
            name: "org.mpris.MediaPlayer2.test".into(),
            connection: Some(":1.98".into()),
        };
        assert_eq!(entry.owner(), Some(":1.98"));
        entry.connection = Some("org.mpris.MediaPlayer2.other".into());
        assert!(entry.owner().is_none());
        entry.connection = Some(":1@foo".into());
        assert!(entry.owner().is_none());
        entry.connection = Some(":1.98".into());
        entry.name = "org.mpris.MediaPlayer2.VOWRemote.p123.id1".into();
        assert!(entry.owner().is_none());
        entry.name = "org.freedesktop.Notifications".into();
        assert!(entry.owner().is_none());
    }
}
