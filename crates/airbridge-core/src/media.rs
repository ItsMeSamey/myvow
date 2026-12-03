use std::{
    collections::{BTreeMap, VecDeque},
    io,
    sync::{Arc, Condvar, Mutex},
    time::{Duration, Instant},
};

use crate::{wire::Kind, Session};

pub(crate) mod artwork;
mod jpeg;
mod snapshot;
pub use artwork::{MAX_MEDIA_ARTWORK_BYTES, MAX_MEDIA_ARTWORK_EDGE};
use snapshot::SnapshotDelivery;

#[cfg(test)]
mod snapshot_tests;

type ItemScopes = BTreeMap<u32, u64>;

pub const MAX_MEDIA_PLAYERS: usize = 16;
pub const MEDIA_SEEK_SECONDS: u64 = 10;
const MAX_NAME_BYTES: usize = 64;
const MAX_TITLE_BYTES: usize = 148;
const MAX_ARTIST_BYTES: usize = 96;
pub(crate) const SNAPSHOT_HEADER: usize = 10;
const PLAYER_HEADER: usize = 20;
pub(crate) const STATE_BYTES: usize = SNAPSHOT_HEADER + 8 + PLAYER_HEADER;
pub(crate) const MAX_STATE_BYTES: usize = STATE_BYTES + MAX_ARTIST_BYTES;
pub(crate) const MAX_SNAPSHOT_BYTES: usize =
    SNAPSHOT_HEADER + PLAYER_HEADER + MAX_NAME_BYTES + MAX_TITLE_BYTES;
pub(crate) const MAX_PLAYER_PACKET_BYTES: usize = MAX_SNAPSHOT_BYTES + MAX_ARTIST_BYTES;
pub(crate) const MAX_MEDIA_PACKET_BYTES: usize = MAX_PLAYER_PACKET_BYTES + 9;
pub(crate) const COMMAND_BYTES: usize = 13;
pub(crate) const SEEK_COMMAND_BYTES: usize = COMMAND_BYTES + 8;
pub(crate) const ACK_BYTES: usize = 9;
pub(crate) const SNAPSHOT_RECEIPT_BYTES: usize = 10;
const SNAPSHOT_RETRY: Duration = Duration::from_millis(85);
const MEDIA_IDLE_WAIT: Duration = Duration::from_secs(12);
const PART_INTERVAL: Duration = Duration::from_millis(20);
const COMMAND_RETRY: Duration = Duration::from_millis(85);
const COMMAND_TIMEOUT: Duration = Duration::from_secs(3);
const CONFIRMATION_GRACE: Duration = Duration::from_secs(1);
const MAX_QUEUED_CONTROLS: usize = 8;
const UNKNOWN_TIME: u32 = u32::MAX;
const MAX_TIME_MS: u64 = UNKNOWN_TIME as u64 - 1;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[repr(u8)]
pub enum MediaPlayback {
    #[default]
    Unknown,
    Playing,
    Paused,
    Stopped,
}

impl MediaPlayback {
    pub fn from_wire(value: u8) -> Option<Self> {
        [Self::Unknown, Self::Playing, Self::Paused, Self::Stopped]
            .get(usize::from(value))
            .copied()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[repr(u8)]
pub enum MediaAction {
    Play = 1,
    Pause,
    PlayPause,
    Next,
    Previous,
    SeekBackward,
    SeekForward,
    SeekTo,
    Rewind,
    FastForward,
}

impl MediaAction {
    pub fn from_wire(value: u8) -> Option<Self> {
        [
            Self::Play,
            Self::Pause,
            Self::PlayPause,
            Self::Next,
            Self::Previous,
            Self::SeekBackward,
            Self::SeekForward,
            Self::SeekTo,
            Self::Rewind,
            Self::FastForward,
        ]
        .get(usize::from(value.checked_sub(1)?))
        .copied()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct MediaPlayer {
    pub id: u32,
    pub name: String,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub playback: MediaPlayback,
    pub can_play: bool,
    pub can_pause: bool,
    pub can_next: bool,
    pub can_previous: bool,
    pub can_seek_backward: bool,
    pub can_seek_forward: bool,
    pub can_rewind: bool,
    pub can_fast_forward: bool,
    pub position_ms: Option<u64>,
    pub duration_ms: Option<u64>,
    pub seek_token: Option<u32>,
}

impl MediaPlayer {
    fn capabilities(&self) -> u8 {
        u8::from(self.can_play)
            | (u8::from(self.can_pause) << 1)
            | (u8::from(self.can_next) << 2)
            | (u8::from(self.can_previous) << 3)
            | (u8::from(self.can_seek_backward) << 4)
            | (u8::from(self.can_seek_forward) << 5)
            | (u8::from(self.can_rewind) << 6)
            | (u8::from(self.can_fast_forward) << 7)
    }

    // A moving playhead is already sampled by the presentation timer.
    fn same_presentation(&self, other: &Self) -> bool {
        self.id == other.id
            && self.playback == other.playback
            && self.capabilities() == other.capabilities()
            && self.seek_token == other.seek_token
            && self.duration_ms == other.duration_ms
            && (self.position_ms == other.position_ms
                || self.playback == MediaPlayback::Playing
                    && self.position_ms.is_some()
                    && other.position_ms.is_some())
            && self.name == other.name
            && self.title == other.title
            && self.artist == other.artist
    }

    pub fn supports(&self, action: MediaAction) -> bool {
        match action {
            MediaAction::Play => self.can_play,
            MediaAction::Pause => self.can_pause,
            MediaAction::PlayPause if self.playback == MediaPlayback::Playing => self.can_pause,
            MediaAction::PlayPause => self.can_play,
            MediaAction::Next => self.can_next,
            MediaAction::Previous => self.can_previous,
            MediaAction::SeekBackward => self.can_seek_backward,
            MediaAction::SeekForward => self.can_seek_forward,
            MediaAction::Rewind => self.can_rewind,
            MediaAction::FastForward => self.can_fast_forward,
            MediaAction::SeekTo => {
                self.seek_token.is_some_and(|token| token != 0)
                    && self
                        .position_ms
                        .zip(self.duration_ms)
                        .is_some_and(|(position, duration)| {
                            (1..=MAX_TIME_MS).contains(&duration) && position <= duration
                        })
            }
        }
    }
}

/// An absolute position within the advertised media item.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct MediaSeek {
    pub track_token: u32,
    pub position_ms: u64,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct MediaSnapshot {
    /// An empty list can be advertised before the peer has granted platform media access.
    pub supported: bool,
    pub players: Vec<MediaPlayer>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MediaControl {
    /// Local completion token tied to this Session, independent of the remote command ID.
    pub request_id: u64,
    pub player_id: u32,
    pub action: MediaAction,
    pub seek: Option<MediaSeek>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum MediaControlResult {
    Applied,
    Unavailable,
    Failed,
}

impl MediaControlResult {
    pub fn from_wire(value: u8) -> Option<Self> {
        [Self::Applied, Self::Unavailable, Self::Failed]
            .get(usize::from(value))
            .copied()
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[repr(u8)]
pub enum MediaActionStatus {
    #[default]
    Idle,
    Pending,
    Applied,
    Unavailable,
    Failed,
    TimedOut,
    Disconnected,
}

impl From<MediaControlResult> for MediaActionStatus {
    fn from(result: MediaControlResult) -> Self {
        match result {
            MediaControlResult::Applied => Self::Applied,
            MediaControlResult::Unavailable => Self::Unavailable,
            MediaControlResult::Failed => Self::Failed,
        }
    }
}

/// Coalesced changes for the session's platform media handler.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MediaEvents {
    pub control_ready: bool,
    pub action_result: bool,
    pub media_changed: bool,
}

impl Session {
    /// Publish the players the host allows the connected peer to control.
    pub fn publish_media(&self, players: Vec<MediaPlayer>) -> io::Result<()> {
        if self.inner.media.publish(players)? {
            self.inner.wake_sender();
        }
        Ok(())
    }

    /// Publish source-confirmed item serials independent of seek authorization.
    /// Serials must be nonzero and must change when the source changes items.
    /// Omit an entry whenever the platform cannot establish its identity.
    pub fn publish_media_with_items(
        &self,
        players: Vec<MediaPlayer>,
        items: &[(u32, u64)],
    ) -> io::Result<()> {
        if self.inner.media.publish_with_items(players, items)? {
            self.inner.wake_sender();
        }
        Ok(())
    }

    /// Attach bounded JPEG bytes to the currently published player.
    pub fn publish_media_artwork(&self, player_id: u32, bytes: Option<&[u8]>) -> io::Result<()> {
        let mut data = self.inner.media.data.lock().unwrap();
        if !data.local.iter().any(|p| p.id == player_id) {
            if bytes.is_none() {
                return Ok(());
            }
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "Player is no longer published",
            ));
        }
        let revision = data.snapshot_id;
        if data.artwork.publish(player_id, bytes, revision)? {
            drop(data);
            self.inner.wake_sender();
        }
        Ok(())
    }

    /// Retrieve only complete artwork matching the caller's player snapshot.
    pub fn remote_media_artwork(&self, player: &MediaPlayer) -> Option<Arc<[u8]>> {
        let data = self.inner.media.data.lock().unwrap();
        data.remote
            .players
            .iter()
            .any(|p| artwork::same_track(p, player))
            .then(|| data.artwork.get(player.id))
            .flatten()
    }

    /// Return a lightweight cache key for the complete cover, or zero when absent.
    pub fn remote_media_artwork_generation(&self, player: &MediaPlayer) -> u64 {
        let data = self.inner.media.data.lock().unwrap();
        if data
            .remote
            .players
            .iter()
            .any(|p| artwork::same_track(p, player))
        {
            data.artwork.complete_generation(player.id)
        } else {
            0
        }
    }

    /// Resolve a cache key under the same lock as the current track identity.
    pub fn remote_media_artwork_at(
        &self,
        id: u32,
        title: Option<&str>,
        artist: Option<&str>,
        seek_token: Option<u32>,
        generation: u64,
    ) -> Option<Arc<[u8]>> {
        let data = self.inner.media.data.lock().unwrap();
        if generation == 0 || generation != data.artwork.complete_generation(id) {
            return None;
        }
        // An authenticated item ID lets the completed generation survive a
        // seek-token change. The cache key is still tied to the current item.
        let item_scoped = data.snapshots.remote_items.contains_key(&id);
        data.remote
            .players
            .iter()
            .any(|p| {
                p.id == id
                    && p.title.as_deref() == title
                    && p.artist.as_deref() == artist
                    && (item_scoped || p.seek_token == seek_token)
            })
            .then(|| data.artwork.get(id))
            .flatten()
    }

    /// Read the projected players and their completed-cover keys atomically.
    pub fn remote_media_with_artwork_generations(&self) -> (bool, Vec<(MediaPlayer, u64)>) {
        let data = self.inner.media.data.lock().unwrap();
        let snapshot = data.projected_media(Instant::now());
        let players = snapshot
            .players
            .into_iter()
            .map(|player| {
                let generation = data.artwork.complete_generation(player.id);
                (player, generation)
            })
            .collect();
        (snapshot.supported, players)
    }

    pub fn remote_media(&self) -> MediaSnapshot {
        self.remote_media_with_peer_revision().1
    }

    /// Read the current media owner and its projected players together. A
    /// reauthentication of the same epoch retains its session-local revision.
    pub fn remote_media_with_peer_revision(&self) -> (Option<u64>, MediaSnapshot) {
        self.inner.media.data.lock().unwrap().scoped_media(Instant::now())
    }

    /// Queue an action for the current authenticated peer.
    pub fn request_media_action(&self, player_id: u32, action: MediaAction) -> io::Result<()> {
        if action == MediaAction::SeekTo {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Absolute seek requires a track and position",
            ));
        }
        self.inner
            .media
            .request(player_id, action, crate::return_probe::control_now())?;
        self.inner.wake_sender();
        Ok(())
    }

    /// Seek within the currently advertised item on the authenticated peer.
    pub fn request_media_seek(&self, player_id: u32, seek: MediaSeek) -> io::Result<()> {
        self.inner.media.request_control(
            player_id,
            MediaAction::SeekTo,
            Some(seek),
            crate::return_probe::control_now(),
        )?;
        self.inner.wake_sender();
        Ok(())
    }

    /// Queue only for the media owner observed by the calling presentation.
    pub fn request_media_action_for_revision(
        &self, expected_revision: u64, player_id: u32, action: MediaAction,
    ) -> io::Result<()> {
        if action == MediaAction::SeekTo {
            return Err(io::Error::new(io::ErrorKind::InvalidInput,
                "Absolute seek requires a track and position"));
        }
        self.inner.media.request_control_for_revision(
            Some(expected_revision), player_id, action, None,
            crate::return_probe::control_now(),
        )?;
        self.inner.wake_sender();
        Ok(())
    }

    /// Seek only while the observed media owner still owns the advertised item.
    pub fn request_media_seek_for_revision(
        &self, expected_revision: u64, player_id: u32, seek: MediaSeek,
    ) -> io::Result<()> {
        self.inner.media.request_control_for_revision(
            Some(expected_revision), player_id, MediaAction::SeekTo, Some(seek),
            crate::return_probe::control_now(),
        )?;
        self.inner.wake_sender();
        Ok(())
    }

    /// Claim a peer control once. Complete it with the platform result.
    pub fn take_media_controls(&self) -> Vec<MediaControl> {
        self.inner.media.take(crate::return_probe::control_now()).into_iter().collect()
    }

    /// Leave a control unclaimed while its player is still reporting an earlier action.
    pub fn take_media_controls_excluding(&self, player_ids: &[u32]) -> Vec<MediaControl> {
        self.inner
            .media
            .take_excluding(crate::return_probe::control_now(), player_ids)
            .into_iter()
            .collect()
    }

    /// Wait for one peer action. Intended for a platform media worker.
    pub fn wait_for_media_control(&self, timeout: Duration) -> Option<MediaControl> {
        self.inner.media.wait_for_control(timeout)
    }

    pub fn complete_media_control(&self, request_id: u64, result: MediaControlResult) {
        if self.inner.media.complete(request_id, result) {
            self.inner.wake_sender();
        }
    }

    pub fn media_action_status(&self) -> MediaActionStatus {
        self.inner.media.data.lock().unwrap().status
    }

    /// Start or replace this session's event observer. Zero means the session is closed.
    pub fn start_media_event_observer(&self) -> u64 {
        self.inner.media.start_media_event_observer()
    }

    /// Subscribe the current observer to player-list changes while its UI is visible.
    pub fn set_media_observer_presentation(&self, observer: u64, visible: bool) {
        self.inner
            .media
            .set_media_observer_presentation(observer, visible);
    }

    /// Consume coalesced hints, returning empty hints on timeout or None after cancellation.
    /// Waiting never claims a control. The platform retains its normal execution checks.
    pub fn wait_media_events(
        &self,
        observer: u64,
        timeout: Option<Duration>,
    ) -> Option<MediaEvents> {
        self.inner.media.wait_media_events(observer, timeout)
    }

    pub fn stop_media_event_observer(&self, observer: u64) {
        self.inner.media.stop_media_event_observer(observer);
    }

    /// Wake the observer before a retiring platform session releases its last reference.
    pub fn close_media_event_observers(&self) {
        self.inner.media.close_media_event_observers();
    }
}

#[derive(Default)]
pub(crate) struct MediaState {
    data: Mutex<MediaData>,
    control_ready: Condvar,
}

#[derive(Default)]
struct MediaData {
    local: Arc<[MediaPlayer]>,
    snapshot_id: u64,
    snapshots: SnapshotDelivery,
    artwork: artwork::Artwork,
    latest_probe: Option<Instant>,
    timing: Option<(Instant, MediaPacing)>,
    connected: bool,
    dedup_epoch: Option<[u8; 16]>,
    peer_revision: u64,
    remote: MediaSnapshot,
    outgoing_id: u64,
    local_control_id: u64,
    outbound: Option<Outbound>,
    pending: VecDeque<Outbound>,
    acknowledged: Vec<PlaybackConfirmation>,
    inbound: Option<Inbound>,
    status: MediaActionStatus,
    observer: MediaObserver,
}

#[derive(Default)]
struct MediaObserver {
    generation: u64,
    ready: Option<Arc<Condvar>>,
    pending: MediaEvents,
    presentation_visible: bool,
    closed: bool,
}

impl MediaObserver {
    fn artwork_changed(&mut self) {
        if self.presentation_visible {
            self.pending.media_changed = true;
            if let Some(ready) = &self.ready {
                ready.notify_one();
            }
        }
    }

    fn snapshot_replaced(&mut self, previous: &[MediaPlayer], next: &[MediaPlayer]) {
        if !self.presentation_visible || self.pending.media_changed {
            return;
        }
        if previous.len() != next.len()
            || previous
                .iter()
                .zip(next)
                .any(|(old, new)| !old.same_presentation(new))
        {
            self.pending.media_changed = true;
            if let Some(ready) = &self.ready {
                ready.notify_one();
            }
        }
    }

    fn action_result(&mut self) {
        if let Some(ready) = &self.ready {
            self.pending.action_result = true;
            ready.notify_one();
        }
    }

    fn control_ready(&mut self) {
        if let Some(ready) = &self.ready {
            self.pending.control_ready = true;
            ready.notify_one();
        }
    }

    fn cancel(&mut self) {
        self.presentation_visible = false;
        if let Some(ready) = self.ready.take() {
            ready.notify_all();
        }
    }
}

#[derive(Clone, Copy)]
struct MediaPacing {
    part: Duration,
    probe: Duration,
    command: Duration,
}

impl Default for MediaPacing {
    fn default() -> Self {
        Self {
            part: PART_INTERVAL,
            probe: SNAPSHOT_RETRY,
            command: COMMAND_RETRY,
        }
    }
}

impl MediaPacing {
    fn measured(rtt: Duration, error_permille: Option<u16>) -> Self {
        let retry =
            (rtt * 2 + Duration::from_millis(8)).clamp(Duration::from_millis(24), COMMAND_TIMEOUT);
        // Protect audio when the peer reports loss or late audio despite a low RTT.
        let part = if error_permille.is_some_and(|rate| rate >= 30) {
            PART_INTERVAL * 2
        } else {
            (rtt / 2).clamp(Duration::from_millis(10), PART_INTERVAL * 2)
        };
        // Allow the receiver's two-part coalescing delay and a round trip for its receipt.
        let probe = retry.max(Duration::from_millis(40)).max(part * 2 + rtt);
        Self {
            part,
            probe,
            command: retry,
        }
    }
}

struct PlaybackConfirmation {
    player_id: u32,
    playback: MediaPlayback,
    expires: Instant,
    next_playback: MediaPlayback,
    remaining_transitions: u32,
}

struct Outbound {
    id: u64,
    player_id: u32,
    action: MediaAction,
    seek: Option<MediaSeek>,
    deadline: Instant,
    last_sent: Option<Instant>,
    retry_base: Duration,
    backoff: u32,
}

impl Outbound {
    fn new(
        id: u64,
        player_id: u32,
        action: MediaAction,
        seek: Option<MediaSeek>,
        now: Instant,
    ) -> Self {
        Self {
            id,
            player_id,
            action,
            seek,
            deadline: now + COMMAND_TIMEOUT,
            last_sent: None,
            retry_base: COMMAND_RETRY,
            backoff: 1,
        }
    }

    fn retry_at(&self, now: Instant) -> Instant {
        self.last_sent.map_or(now, |sent| {
            sent + (self.retry_base * self.backoff).min(self.retry_base.max(Duration::from_secs(1)))
        })
    }
}

struct Inbound {
    remote_id: u64,
    control: MediaControl,
    deadline: Instant,
    taken: bool,
    result: Option<MediaControlResult>,
    ack_due: bool,
}

struct Packet {
    kind: Kind,
    body: [u8; MAX_MEDIA_PACKET_BYTES],
    len: usize,
}

impl Packet {
    fn short<const N: usize>(kind: Kind, payload: [u8; N]) -> Self {
        let mut body = [0; MAX_MEDIA_PACKET_BYTES];
        body[..N].copy_from_slice(&payload);
        Self { kind, body, len: N }
    }
}

impl Inbound {
    fn ready(&self, now: Instant) -> bool {
        !self.taken && self.result.is_none() && now < self.deadline
    }

    fn expire(&mut self) {
        self.result.get_or_insert(if self.taken {
            MediaControlResult::Failed
        } else {
            MediaControlResult::Unavailable
        });
    }
}

impl MediaState {
    fn start_media_event_observer(&self) -> u64 {
        let mut data = self.data.lock().unwrap();
        let pending = MediaEvents {
            control_ready: data.connected
                && data
                    .inbound
                    .as_ref()
                    .is_some_and(|request| request.ready(Instant::now())),
            action_result: !matches!(
                data.status,
                MediaActionStatus::Idle | MediaActionStatus::Pending
            ),
            media_changed: false,
        };
        let observer = &mut data.observer;
        if observer.closed || observer.generation == u64::MAX {
            return 0;
        }
        observer.cancel();
        observer.generation += 1;
        observer.ready = Some(Arc::default());
        observer.pending = pending;
        observer.generation
    }

    fn set_media_observer_presentation(&self, generation: u64, visible: bool) {
        let mut data = self.data.lock().unwrap();
        let observer = &mut data.observer;
        if observer.generation == generation && observer.ready.is_some() {
            observer.presentation_visible = visible;
            if !visible {
                observer.pending.media_changed = false;
            }
        }
    }

    fn wait_media_events(&self, generation: u64, timeout: Option<Duration>) -> Option<MediaEvents> {
        let data = self.data.lock().unwrap();
        if data.observer.generation != generation {
            return None;
        }
        let ready = data.observer.ready.clone()?;
        let waiting = |data: &mut MediaData| {
            data.observer.generation == generation
                && data.observer.ready.is_some()
                && data.observer.pending == MediaEvents::default()
        };
        let mut data = match timeout {
            Some(duration) => ready.wait_timeout_while(data, duration, waiting).unwrap().0,
            None => ready.wait_while(data, waiting).unwrap(),
        };
        if data.observer.generation != generation || data.observer.ready.is_none() {
            return None;
        }
        Some(std::mem::take(&mut data.observer.pending))
    }

    fn stop_media_event_observer(&self, generation: u64) {
        let mut data = self.data.lock().unwrap();
        if data.observer.generation == generation {
            data.observer.cancel();
        }
    }

    fn close_media_event_observers(&self) {
        let mut data = self.data.lock().unwrap();
        data.observer.closed = true;
        data.observer.cancel();
    }

    pub(crate) fn observe_link(
        &self,
        sent: Instant,
        observed: Instant,
        error_permille: Option<u16>,
    ) -> bool {
        let mut data = self.data.lock().unwrap();
        // Ignore delayed replies to a probe from a previous binding or an older probe.
        if data.latest_probe.is_none_or(|previous| sent < previous) {
            return false;
        }
        let before = data.wait_time(observed);
        let pacing =
            MediaPacing::measured(observed.saturating_duration_since(sent), error_permille);
        data.latest_probe = Some(sent);
        data.timing = Some((observed, pacing));
        if let Some(command) = &mut data.outbound {
            command.retry_base = pacing.command;
        }
        data.wait_time(observed) < before
    }

    pub(crate) fn refresh_after_peer_reauthentication(&self) {
        let mut data = self.data.lock().unwrap();
        // A completion receipt still in flight from before reauthentication must
        // not establish a text baseline for a receiver that has dropped its cache.
        data.snapshot_id = data.snapshot_id.saturating_add(1);
        data.snapshots.refresh();
        let revision = data.snapshot_id;
        data.artwork.peer_reauthenticated(revision, crate::return_probe::control_now());
    }

    pub(crate) fn bind_peer(&self, epoch: Option<[u8; 16]>) {
        let mut data = self.data.lock().unwrap();
        if epoch.is_some() && data.dedup_epoch != epoch {
            data.inbound = None;
            data.dedup_epoch = epoch;
            data.peer_revision = data.peer_revision.wrapping_add(1);
        }
        if let Some(request) = &mut data.inbound {
            // Preserve the highest admitted request across loss of the same epoch.
            request.expire();
            request.ack_due = false;
        }
        data.observer.pending.control_ready = false;
        data.observer.pending.media_changed = false;
        if data.outbound.take().is_some() {
            data.status = MediaActionStatus::Disconnected;
            data.observer.action_result();
        }
        data.pending.clear();
        data.acknowledged.clear();
        data.connected = epoch.is_some();
        data.remote = MediaSnapshot::default();
        let local_items = std::mem::take(&mut data.snapshots.local_items);
        data.snapshots = SnapshotDelivery::default();
        data.snapshots.local_items = local_items;
        data.artwork.bound(crate::return_probe::control_now());
        data.latest_probe = epoch.map(|_| crate::return_probe::control_now());
        data.timing = None;
        self.control_ready.notify_all();
    }

    fn publish(&self, players: Vec<MediaPlayer>) -> io::Result<bool> {
        self.publish_with_items(players, &[])
    }

    fn publish_with_items(
        &self,
        mut players: Vec<MediaPlayer>,
        items: &[(u32, u64)],
    ) -> io::Result<bool> {
        players.truncate(MAX_MEDIA_PLAYERS);
        for index in 0..players.len() {
            if players[index].id == 0
                || players[..index]
                    .iter()
                    .any(|other| other.id == players[index].id)
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Media player IDs must be nonzero and unique",
                ));
            }
            let player = &mut players[index];
            player.name = clean_text(&player.name, MAX_NAME_BYTES);
            if player.name.is_empty() {
                player.name = "Media player".to_owned();
            }
            player.title = player.title.take().and_then(|title| {
                let title = clean_text(&title, MAX_TITLE_BYTES);
                (!title.is_empty()).then_some(title)
            });
            player.artist = player.artist.take().and_then(|artist| {
                let artist = clean_text(&artist, MAX_ARTIST_BYTES);
                (!artist.is_empty()).then_some(artist)
            });
            player.duration_ms = player
                .duration_ms
                .filter(|&value| (1..=MAX_TIME_MS).contains(&value));
            player.position_ms = player
                .position_ms
                .filter(|&value| value <= MAX_TIME_MS)
                .map(|value| value.min(player.duration_ms.unwrap_or(MAX_TIME_MS)));
            if !player.supports(MediaAction::SeekTo) {
                player.seek_token = None;
            }
        }
        let mut scopes = ItemScopes::new();
        for &(id, item) in items {
            if item == 0 || !players.iter().any(|p| p.id == id) || scopes.insert(id, item).is_some()
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Invalid media item binding",
                ));
            }
        }
        let mut data = self.data.lock().unwrap();
        if data.local.as_ref() == players && data.snapshots.local_items == scopes {
            return Ok(false);
        }
        data.snapshot_id = next_id(data.snapshot_id)?;
        data.snapshots.publish(&players);
        let old = Arc::clone(&data.local);
        let MediaData {
            artwork,
            snapshots,
            snapshot_id,
            ..
        } = &mut *data;
        artwork.local_changed(
            &old,
            &players,
            &snapshots.local_items,
            &scopes,
            snapshots.item_supported,
            *snapshot_id,
        )?;
        snapshots.local_items = scopes;
        data.local = players.into();
        data.reject_unavailable_control();
        Ok(true)
    }

    fn request(&self, player_id: u32, action: MediaAction, now: Instant) -> io::Result<()> {
        self.request_control(player_id, action, None, now)
    }

    fn request_control(
        &self,
        player_id: u32,
        action: MediaAction,
        seek: Option<MediaSeek>,
        now: Instant,
    ) -> io::Result<()> {
        self.request_control_for_revision(None, player_id, action, seek, now)
    }

    fn request_control_for_revision(
        &self,
        expected_revision: Option<u64>,
        player_id: u32,
        action: MediaAction,
        seek: Option<MediaSeek>,
        now: Instant,
    ) -> io::Result<()> {
        let mut data = self.data.lock().unwrap();
        if !data.connected {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "The peer disconnected",
            ));
        }
        // Check under the same mutex as player validation and queue admission.
        // A replacement peer can advertise identical labels and seek tokens.
        if expected_revision.is_some_and(|revision| revision != data.peer_revision) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "That media session has already ended",
            ));
        }
        let snapshot = data.projected_media(now);
        let Some(player) = snapshot
            .players
            .iter()
            .find(|player| player.id == player_id)
        else {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "That media action is unavailable",
            ));
        };
        let action = match action {
            MediaAction::PlayPause if player.playback == MediaPlayback::Playing => {
                MediaAction::Pause
            }
            MediaAction::PlayPause => MediaAction::Play,
            action => action,
        };
        if !supports_control(player, action, seek) {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "That media action is unavailable",
            ));
        }
        if data.pending.len() == MAX_QUEUED_CONTROLS {
            return Err(io::Error::new(
                io::ErrorKind::ResourceBusy,
                "The media action queue is full",
            ));
        }
        data.outgoing_id = next_id(data.outgoing_id)?;
        let request = Outbound::new(data.outgoing_id, player_id, action, seek, now);
        if data.outbound.is_some() {
            data.pending.push_back(request);
        } else {
            data.outbound = Some(request);
        }
        data.status = MediaActionStatus::Pending;
        Ok(())
    }

    fn take(&self, now: Instant) -> Option<MediaControl> {
        self.take_excluding(now, &[])
    }

    fn take_excluding(&self, now: Instant, excluded: &[u32]) -> Option<MediaControl> {
        let mut data = self.data.lock().unwrap();
        if data
            .inbound
            .as_ref()
            .is_some_and(|request| excluded.contains(&request.control.player_id))
        {
            return None;
        }
        data.take_control(now)
    }

    fn wait_for_control(&self, timeout: Duration) -> Option<MediaControl> {
        let data = self.data.lock().unwrap();
        let (mut data, _) = self
            .control_ready
            .wait_timeout_while(data, timeout, |data| {
                data.connected
                    && !data
                        .inbound
                        .as_ref()
                        .is_some_and(|value| value.ready(Instant::now()))
            })
            .unwrap();
        data.take_control(Instant::now())
    }

    fn complete(&self, request_id: u64, result: MediaControlResult) -> bool {
        let mut data = self.data.lock().unwrap();
        let Some(request) = &mut data.inbound else {
            return false;
        };
        if request.control.request_id != request_id || !request.taken || request.result.is_some() {
            return false;
        }
        request.result = Some(result);
        request.ack_due = true;
        true
    }

    pub(crate) fn receive(&self, kind: Kind, payload: &[u8]) -> bool {
        self.receive_at(kind, payload, crate::return_probe::control_now())
    }

    fn receive_at(&self, kind: Kind, payload: &[u8], now: Instant) -> bool {
        let mut data = self.data.lock().unwrap();
        if !data.connected {
            return false;
        }
        match kind {
            Kind::MediaSnapshot
            | Kind::MediaSnapshotArtist
            | Kind::MediaSnapshotState
            | Kind::MediaItemState
            | Kind::MediaItemSnapshot => {
                let pacing = data.pacing(now);
                let MediaData {
                    snapshots, remote, ..
                } = &mut *data;
                let (wake, completed) =
                    snapshots.ingest_part(now, pacing, kind, payload, &remote.players);
                if let Some(players) = completed {
                    let revision = u64::from_le_bytes(payload[..8].try_into().unwrap());
                    let MediaData {
                        artwork,
                        remote,
                        snapshots,
                        observer,
                        ..
                    } = &mut *data;
                    if artwork.snapshot_with_items(
                        revision,
                        &remote.players,
                        &players,
                        &snapshots.remote_items,
                    ) {
                        observer.artwork_changed();
                    }
                    data.replace_snapshot(players);
                }
                wake
            }
            Kind::MediaItemCapability if matches!(payload, [] | [0]) => {
                if payload == [0] {
                    data.snapshots.advertise_items = true;
                }
                if data.snapshots.item_supported {
                    return payload == [0];
                }
                data.snapshots.item_supported = true;
                data.snapshots.state_supported = Some(true);
                if !data.snapshots.local_items.is_empty() {
                    let Ok(revision) = next_id(data.snapshot_id) else {
                        return false;
                    };
                    data.snapshot_id = revision;
                    let local = Arc::clone(&data.local);
                    data.snapshots.publish(&local);
                    let MediaData {
                        artwork, snapshots, ..
                    } = &mut *data;
                    artwork.replay_scoped(&snapshots.local_items, revision, now);
                }
                true
            }
            Kind::MediaStateCapability if payload.is_empty() => {
                data.snapshots.state_supported = Some(true);
                true
            }
            Kind::MediaSnapshotReceipt => {
                let revision = data.snapshot_id;
                let pacing = data.pacing(now);
                let accepted = data
                    .snapshots
                    .ingest_receipt(now, pacing, payload, revision);
                if accepted && payload[8..] == [0, 0] {
                    data.artwork
                        .confirmed(u64::from_le_bytes(payload[..8].try_into().unwrap()));
                }
                accepted
            }
            Kind::ArtworkCapability if matches!(payload, [0] | [1]) => {
                if !data.artwork.capable {
                    data.snapshots.artist_supported = true;
                    data.snapshots.advertise_state = true;
                    data.snapshots.advertise_items = true;
                    if data.local.iter().any(|p| p.artist.is_some()) {
                        let Ok(revision) = next_id(data.snapshot_id) else {
                            return false;
                        };
                        data.snapshot_id = revision;
                        data.artwork.require_artist_revision(revision);
                        let players = Arc::clone(&data.local);
                        data.snapshots.publish(&players);
                    }
                }
                data.artwork.capability(payload == [1], now)
            }
            Kind::ArtworkReceipt => data.artwork.receipt(payload, now),
            Kind::Artwork => {
                let (wake, changed) = data.artwork.ingest(payload, now);
                if changed {
                    data.observer.artwork_changed();
                }
                wake
            }
            Kind::MediaCommand => {
                data.ingest_command(payload, now);
                if data.inbound.as_ref().is_some_and(|value| value.ready(now)) {
                    self.control_ready.notify_one();
                }
                data.inbound.as_ref().is_some_and(|value| value.ack_due)
            }
            Kind::MediaAck => {
                data.ingest_ack(payload, now);
                true
            }
            _ => false,
        }
    }

    pub(crate) fn transmit(
        &self,
        epoch: [u8; 16],
        now: Instant,
        mut send: impl FnMut(Kind, &[u8]) -> bool,
    ) {
        let packet = {
            let mut data = self.data.lock().unwrap();
            if !data.connected || data.dedup_epoch != Some(epoch) {
                return;
            }
            // At most one media datagram per audio worker turn, with controls before metadata.
            data.next_ack(now)
                .map(|body| Packet::short(Kind::MediaAck, body))
                .or_else(|| data.next_command(now))
                .or_else(|| {
                    data.snapshot_receipt(now)
                        .map(|body| Packet::short(Kind::MediaSnapshotReceipt, body))
                })
                .or_else(|| {
                    std::mem::take(&mut data.snapshots.advertise_state)
                        .then(|| Packet::short(Kind::MediaStateCapability, []))
                })
                .or_else(|| data.snapshots.item_capability(now))
                .or_else(|| data.snapshot_part(now))
        };
        if let Some(packet) = packet {
            send(packet.kind, &packet.body[..packet.len]);
        }
    }

    pub(crate) fn transmit_artwork(
        &self,
        epoch: [u8; 16],
        now: Instant,
        mut send: impl FnMut(Kind, &[u8]) -> bool,
    ) {
        let mut data = self.data.lock().unwrap();
        if !data.connected || data.dedup_epoch != Some(epoch) {
            return;
        }
        // The sender is nonblocking. Commit under the media lock so a receipt,
        // track change, or peer replacement cannot race the handoff.
        data.artwork
            .transmit(now, |p| send(p.kind, &p.body[..p.len]));
    }

    pub(crate) fn artwork_wait_time(&self, now: Instant) -> Duration {
        self.data
            .lock()
            .unwrap()
            .artwork
            .deadline(now)
            .map_or(MEDIA_IDLE_WAIT, |due| due.saturating_duration_since(now))
    }

    pub(crate) fn wait_time(&self, now: Instant) -> Duration {
        self.data.lock().unwrap().wait_time(now)
    }

    pub(crate) fn try_wait_time(&self, now: Instant) -> Option<Duration> {
        Some(self.data.try_lock().ok()?.wait_time(now))
    }
}

impl MediaData {
    fn scoped_media(&self, now: Instant) -> (Option<u64>, MediaSnapshot) {
        (self.connected.then_some(self.peer_revision), self.projected_media(now))
    }

    fn pacing(&self, now: Instant) -> MediaPacing {
        self.timing
            .filter(|(observed, _)| now.saturating_duration_since(*observed) < crate::HEARTBEAT * 4)
            .map_or_else(MediaPacing::default, |(_, pacing)| pacing)
    }

    fn wait_time(&self, now: Instant) -> Duration {
        if !self.connected {
            return MEDIA_IDLE_WAIT;
        }
        let mut deadline = self
            .snapshots
            .deadline(now, self.pacing(now))
            .unwrap_or(now + MEDIA_IDLE_WAIT);
        if let Some(outbound) = &self.outbound {
            deadline = deadline.min(outbound.deadline).min(outbound.retry_at(now));
        }
        if let Some(inbound) = &self.inbound {
            if inbound.ack_due {
                return Duration::ZERO;
            }
            if inbound.result.is_none() {
                deadline = deadline.min(inbound.deadline);
            }
        }
        deadline.saturating_duration_since(now)
    }
}

impl MediaData {
    fn projected_media(&self, now: Instant) -> MediaSnapshot {
        let mut snapshot = self.remote.clone();
        for confirmation in &self.acknowledged {
            if now < confirmation.expires {
                set_playback(
                    &mut snapshot.players,
                    confirmation.player_id,
                    confirmation.playback,
                );
            }
        }
        let actions = self
            .outbound
            .iter()
            .chain(self.pending.iter())
            .filter(|request| now < request.deadline);
        for request in actions {
            if let Some(playback) = target_playback(request.action) {
                set_playback(&mut snapshot.players, request.player_id, playback);
            }
        }
        snapshot
    }

    fn take_control(&mut self, now: Instant) -> Option<MediaControl> {
        let request = self
            .inbound
            .as_mut()
            .filter(|request| self.connected && request.ready(now))?;
        request.taken = true;
        Some(request.control)
    }

    fn advance_control(&mut self, now: Instant, status: MediaActionStatus) {
        let queued = self.pending.len();
        while self
            .pending
            .front()
            .is_some_and(|request| now >= request.deadline)
        {
            self.pending.pop_front();
        }
        self.outbound = self.pending.pop_front();
        self.status = if self.outbound.is_some() {
            MediaActionStatus::Pending
        } else if queued != 0 {
            MediaActionStatus::TimedOut
        } else {
            status
        };
        if self.status != MediaActionStatus::Pending {
            self.observer.action_result();
        }
    }

    fn snapshot_receipt(&mut self, now: Instant) -> Option<[u8; SNAPSHOT_RECEIPT_BYTES]> {
        self.snapshots.receipt(now, self.pacing(now))
    }

    fn snapshot_part(&mut self, now: Instant) -> Option<Packet> {
        self.snapshots
            .part(now, self.pacing(now), self.snapshot_id, &self.local)
    }

    fn replace_snapshot(&mut self, players: Vec<MediaPlayer>) {
        let now = Instant::now();
        self.acknowledged.retain_mut(|confirmation| {
            let Some(player) = players
                .iter()
                .find(|player| player.id == confirmation.player_id)
            else {
                return false;
            };
            if confirmation.next_playback == player.playback
                && confirmation.remaining_transitions != u32::MAX
            {
                confirmation.remaining_transitions -= 1;
                confirmation.next_playback = if player.playback == MediaPlayback::Playing {
                    MediaPlayback::Paused
                } else {
                    MediaPlayback::Playing
                };
            }
            now < confirmation.expires && confirmation.remaining_transitions != 0
        });
        self.observer
            .snapshot_replaced(&self.remote.players, &players);
        self.remote = MediaSnapshot {
            supported: true,
            players,
        };
    }

    fn reject_unavailable_control(&mut self) {
        let Some(request) = self
            .inbound
            .as_mut()
            .filter(|request| !request.taken && request.result.is_none())
        else {
            return;
        };
        if !supports(
            &self.local,
            request.control.player_id,
            request.control.action,
            request.control.seek,
        ) {
            request.result = Some(MediaControlResult::Unavailable);
            request.ack_due = true;
        }
    }

    fn next_command(&mut self, now: Instant) -> Option<Packet> {
        if now >= self.outbound.as_ref()?.deadline {
            self.advance_control(now, MediaActionStatus::TimedOut);
        }
        let pacing = self.pacing(now);
        let command = self.outbound.as_mut()?;
        if now < command.retry_at(now) {
            return None;
        }
        let mut packet = Packet {
            body: [0; MAX_MEDIA_PACKET_BYTES],
            kind: Kind::MediaCommand,
            len: COMMAND_BYTES,
        };
        packet.body[..8].copy_from_slice(&command.id.to_le_bytes());
        packet.body[8..12].copy_from_slice(&command.player_id.to_le_bytes());
        packet.body[12] = command.action as u8;
        if let Some(seek) = command.seek {
            packet.body[13..17].copy_from_slice(&seek.track_token.to_le_bytes());
            packet.body[17..21].copy_from_slice(&(seek.position_ms as u32).to_le_bytes());
            packet.len = SEEK_COMMAND_BYTES;
        }
        if command.last_sent.is_some() {
            command.backoff = (command.backoff * 2).min(64);
        } else {
            command.retry_base = pacing.command;
        }
        command.last_sent = Some(now);
        Some(packet)
    }

    fn ingest_command(&mut self, payload: &[u8], now: Instant) {
        let Some((header, arguments)) = payload.split_first_chunk::<COMMAND_BYTES>() else {
            return;
        };
        let remote_id = u64::from_le_bytes(header[..8].try_into().unwrap());
        let player_id = u32::from_le_bytes(header[8..12].try_into().unwrap());
        let Some(action) = MediaAction::from_wire(header[12]).filter(|_| remote_id != 0) else {
            return;
        };
        let seek = if action == MediaAction::SeekTo {
            let Ok(arguments) = <&[u8; 8]>::try_from(arguments) else {
                return;
            };
            Some(MediaSeek {
                track_token: u32::from_le_bytes(arguments[..4].try_into().unwrap()),
                position_ms: u64::from(u32::from_le_bytes(arguments[4..].try_into().unwrap())),
            })
        } else if arguments.is_empty() {
            None
        } else {
            return;
        };
        if let Some(previous) = &mut self.inbound {
            if remote_id == previous.remote_id {
                previous.ack_due = previous.result.is_some();
                return;
            }
            if remote_id < previous.remote_id {
                return;
            }
        }
        let Ok(request_id) = next_id(self.local_control_id) else {
            return;
        };
        self.local_control_id = request_id;
        let result = (!supports(&self.local, player_id, action, seek))
            .then_some(MediaControlResult::Unavailable);
        self.inbound = Some(Inbound {
            remote_id,
            control: MediaControl {
                request_id,
                player_id,
                action,
                seek,
            },
            deadline: now + COMMAND_TIMEOUT,
            taken: false,
            result,
            ack_due: result.is_some(),
        });
        if result.is_none() {
            self.observer.control_ready();
        }
    }

    fn next_ack(&mut self, now: Instant) -> Option<[u8; ACK_BYTES]> {
        let request = self.inbound.as_mut()?;
        if request.result.is_none() && now >= request.deadline {
            request.expire();
            request.ack_due = true;
        }
        let result = request.result.filter(|_| request.ack_due)?;
        request.ack_due = false;
        let mut buffer = [0; ACK_BYTES];
        buffer[..8].copy_from_slice(&request.remote_id.to_le_bytes());
        buffer[8] = result as u8;
        Some(buffer)
    }

    fn ingest_ack(&mut self, payload: &[u8], now: Instant) {
        let Ok(payload) = <&[u8; ACK_BYTES]>::try_from(payload) else {
            return;
        };
        let Some(result) = MediaControlResult::from_wire(payload[8]) else {
            return;
        };
        let id = u64::from_le_bytes(payload[..8].try_into().unwrap());
        let Some(request) = self.outbound.as_ref().filter(|request| request.id == id) else {
            return;
        };
        if now >= request.deadline {
            self.advance_control(now, MediaActionStatus::TimedOut);
            return;
        }
        let player_id = request.player_id;
        if result == MediaControlResult::Applied {
            if let Some(playback) = target_playback(request.action) {
                self.confirm_playback(player_id, playback, now);
            }
        }
        self.advance_control(now, result.into());
    }

    fn confirm_playback(&mut self, player_id: u32, playback: MediaPlayback, now: Instant) {
        self.acknowledged
            .retain(|confirmation| now < confirmation.expires);
        let expires = now + CONFIRMATION_GRACE;
        if let Some(confirmation) = self
            .acknowledged
            .iter_mut()
            .find(|item| item.player_id == player_id)
        {
            // Playback transitions alternate between Playing and Paused. Keep their order so an
            // earlier matching snapshot cannot confirm the latest reversal. If intermediate
            // states are coalesced, the ordinary grace period still bounds the projection.
            if confirmation.playback != playback {
                confirmation.remaining_transitions =
                    confirmation.remaining_transitions.saturating_add(1);
                confirmation.playback = playback;
            }
            confirmation.expires = expires;
        } else if self
            .remote
            .players
            .iter()
            .any(|player| player.id == player_id && player.playback != playback)
        {
            self.acknowledged.push(PlaybackConfirmation {
                player_id,
                playback,
                expires,
                next_playback: playback,
                remaining_transitions: 1,
            });
        }
    }
}

fn target_playback(action: MediaAction) -> Option<MediaPlayback> {
    match action {
        MediaAction::Play => Some(MediaPlayback::Playing),
        MediaAction::Pause => Some(MediaPlayback::Paused),
        _ => None,
    }
}

fn set_playback(players: &mut [MediaPlayer], id: u32, playback: MediaPlayback) {
    if let Some(player) = players.iter_mut().find(|player| player.id == id) {
        player.playback = playback;
    }
}

fn supports(
    players: &[MediaPlayer],
    id: u32,
    action: MediaAction,
    seek: Option<MediaSeek>,
) -> bool {
    players
        .iter()
        .any(|player| player.id == id && supports_control(player, action, seek))
}

fn supports_control(player: &MediaPlayer, action: MediaAction, seek: Option<MediaSeek>) -> bool {
    player.supports(action)
        && match (action, seek) {
            (MediaAction::SeekTo, Some(seek)) => {
                player.seek_token == Some(seek.track_token)
                    && player
                        .duration_ms
                        .is_some_and(|duration| seek.position_ms <= duration)
            }
            (MediaAction::SeekTo, None) | (_, Some(_)) => false,
            (_, None) => true,
        }
}

fn next_id(previous: u64) -> io::Result<u64> {
    previous
        .checked_add(1)
        .ok_or_else(|| io::Error::other("Media request IDs exhausted"))
}

fn printable(character: char) -> bool {
    !character.is_control()
        && !matches!(character, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

fn clean_text(text: &str, limit: usize) -> String {
    let mut clean = String::new();
    for character in text
        .trim()
        .chars()
        .filter(|&character| printable(character))
    {
        if clean.len() + character.len_utf8() > limit {
            break;
        }
        clean.push(character);
    }
    clean.truncate(clean.trim_end().len());
    clean
}

fn encode_player(player: &MediaPlayer, buffer: &mut [u8]) -> usize {
    encode_player_header(player, buffer);
    let name = player.name.as_bytes();
    let title = player.title.as_deref().unwrap_or_default().as_bytes();
    buffer[6] = name.len() as u8;
    buffer[7] = title.len() as u8;
    let name_end = PLAYER_HEADER + name.len();
    let end = name_end + title.len();
    buffer[PLAYER_HEADER..name_end].copy_from_slice(name);
    buffer[name_end..end].copy_from_slice(title);
    end
}

fn encode_player_header(player: &MediaPlayer, buffer: &mut [u8]) {
    buffer[..4].copy_from_slice(&player.id.to_le_bytes());
    buffer[4] = player.playback as u8;
    buffer[5] = player.capabilities();
    let time = |value: Option<u64>| value.map_or(UNKNOWN_TIME, |time| time as u32).to_le_bytes();
    buffer[8..12].copy_from_slice(&time(player.position_ms));
    buffer[12..16].copy_from_slice(&time(player.duration_ms));
    buffer[16..20].copy_from_slice(&player.seek_token.unwrap_or_default().to_le_bytes());
}

fn decode_player(record: &[u8], kind: Kind) -> Option<MediaPlayer> {
    let (header, text) = record.split_at_checked(PLAYER_HEADER)?;
    let name_length = usize::from(header[6]);
    let title_length = usize::from(header[7]);
    if !(1..=MAX_NAME_BYTES).contains(&name_length)
        || title_length > MAX_TITLE_BYTES
        || text.len() < name_length + title_length
    {
        return None;
    }
    let (name, rest) = text.split_at(name_length);
    let (title, artist) = rest.split_at(title_length);
    if artist.len() > MAX_ARTIST_BYTES || (kind == Kind::MediaSnapshotArtist) == artist.is_empty() {
        return None;
    }
    let artist = std::str::from_utf8(artist).ok()?;
    if !artist.chars().all(printable) {
        return None;
    }
    let name = std::str::from_utf8(name).ok()?;
    let title = std::str::from_utf8(title).ok()?;
    if name.trim().is_empty() || !name.chars().chain(title.chars()).all(printable) {
        return None;
    }
    decode_player_fields(header, name, title, artist)
}

fn decode_player_fields(
    header: &[u8],
    name: &str,
    title: &str,
    artist: &str,
) -> Option<MediaPlayer> {
    let flags = header[5];
    let id = u32::from_le_bytes(header[..4].try_into().unwrap());
    if id == 0 {
        return None;
    }
    let time = |bytes: &[u8]| {
        let value = u32::from_le_bytes(bytes.try_into().unwrap());
        (value != UNKNOWN_TIME).then_some(u64::from(value))
    };
    let duration_ms = time(&header[12..16]).filter(|&value| value != 0);
    let position_ms =
        time(&header[8..12]).map(|value| value.min(duration_ms.unwrap_or(MAX_TIME_MS)));
    let token = u32::from_le_bytes(header[16..20].try_into().unwrap());
    Some(MediaPlayer {
        id,
        playback: MediaPlayback::from_wire(header[4])?,
        name: name.to_owned(),
        title: (!title.is_empty()).then(|| title.to_owned()),
        artist: (!artist.is_empty()).then(|| artist.to_owned()),
        can_play: flags & 1 != 0,
        can_pause: flags & 2 != 0,
        can_next: flags & 4 != 0,
        can_previous: flags & 8 != 0,
        can_seek_backward: flags & 16 != 0,
        can_seek_forward: flags & 32 != 0,
        can_rewind: flags & 64 != 0,
        can_fast_forward: flags & 128 != 0,
        position_ms,
        duration_ms,
        seek_token: (token != 0 && duration_ms.is_some() && position_ms.is_some()).then_some(token),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Config, Mode, PairingKey};
    use std::{net::SocketAddr, thread};

    pub(super) fn player(id: u32, title: &str) -> MediaPlayer {
        MediaPlayer {
            id,
            name: format!("Player {id}"),
            title: Some(title.to_owned()),
            artist: None,
            playback: MediaPlayback::Playing,
            can_play: true,
            can_pause: true,
            can_next: true,
            can_previous: false,
            can_seek_backward: false,
            can_seek_forward: true,
            can_rewind: false,
            can_fast_forward: false,
            position_ms: Some(11_000),
            duration_ms: Some(25_000),
            seek_token: Some(17),
        }
    }

    pub(super) fn frames(state: &MediaState, now: Instant) -> Vec<(Kind, Vec<u8>)> {
        let mut frames = Vec::new();
        let epoch = state.data.lock().unwrap().dedup_epoch.unwrap();
        state.transmit(epoch, now, |kind, payload| {
            frames.push((kind, payload.to_vec()));
            true
        });
        frames
    }

    fn transfer(sender: &MediaState, receiver: &MediaState) -> Vec<(Kind, Vec<u8>)> {
        let now = Instant::now();
        let packets = frames(sender, now);
        for (kind, payload) in &packets {
            receiver.receive_at(*kind, payload, now);
            if *kind == Kind::MediaSnapshot {
                if let Some(receipt) = receiver.data.lock().unwrap().snapshot_receipt(now) {
                    sender.receive_at(Kind::MediaSnapshotReceipt, &receipt, now);
                }
            }
        }
        packets
    }

    fn wait(mut condition: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(4);
        while !condition() {
            assert!(Instant::now() < deadline, "media exchange timed out");
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn media_event_observer_coalesces_distinct_edges_and_ignores_duplicate_commands() {
        let local = MediaState::default();
        let peer = MediaState::default();
        for state in [&local, &peer] {
            state.bind_peer(Some([1; 16]));
            state.publish(vec![player(42, "A")]).unwrap();
        }
        transfer(&local, &peer);
        transfer(&peer, &local);

        let original = local.start_media_event_observer();
        let now = Instant::now();
        local.request(42, MediaAction::Next, now).unwrap();
        transfer(&local, &peer);
        let incoming = peer.take(now).unwrap();
        peer.complete(incoming.request_id, MediaControlResult::Applied);
        transfer(&peer, &local);

        peer.request(42, MediaAction::Next, now).unwrap();
        let (_, command) = frames(&peer, now)
            .into_iter()
            .find(|(kind, _)| *kind == Kind::MediaCommand)
            .unwrap();
        local.receive(Kind::MediaCommand, &command);
        let events = local
            .wait_media_events(original, Some(Duration::ZERO))
            .unwrap();
        assert!(events.control_ready && events.action_result);
        // A replacement also sees both states before the platform has claimed the command.
        let observer = local.start_media_event_observer();
        let poll = || {
            local
                .wait_media_events(observer, Some(Duration::ZERO))
                .unwrap()
        };
        let events = poll();
        assert!(events.control_ready && events.action_result);

        local.receive(Kind::MediaCommand, &command);
        let events = poll();
        assert!(!events.control_ready && !events.action_result);
        assert!(local.take_excluding(now, &[17, 42]).is_none());
        let allowed = local.take_excluding(now, &[17]).unwrap();
        assert_eq!((allowed.player_id, allowed.action), (42, MediaAction::Next));
        assert!(local.wait_for_control(Duration::ZERO).is_none());
    }

    #[test]
    fn scoped_media_tracks_peer_epochs_and_their_published_players_together() {
        let state = MediaState::default();
        let source = MediaState::default();
        let read = || state.data.lock().unwrap().scoped_media(Instant::now());
        assert_eq!(read(), (None, MediaSnapshot::default()));
        for member in [&state, &source] {
            member.bind_peer(Some([1; 16]));
        }
        source.publish(vec![player(7, "Old")]).unwrap();
        transfer(&source, &state);
        let (first, media) = read();
        assert!(first.is_some());
        assert_eq!(media.players[0].title.as_deref(), Some("Old"));

        state.bind_peer(None);
        assert_eq!(read(), (None, MediaSnapshot::default()));
        state.bind_peer(Some([1; 16]));
        assert_eq!(read(), (first, MediaSnapshot::default()));
        for member in [&state, &source] {
            member.bind_peer(Some([2; 16]));
        }
        let (next, empty) = read();
        assert!(next.is_some() && next != first);
        assert_eq!(empty, MediaSnapshot::default());
        source.publish(vec![player(7, "New")]).unwrap();
        transfer(&source, &state);
        let (revision, media) = read();
        assert_eq!(revision, next);
        assert_eq!(media.players[0].title.as_deref(), Some("New"));
    }

    #[test]
    fn revision_scoped_commands_reject_same_label_replacement_without_queue_mutation() {
        for (action, seek) in [
            (MediaAction::Pause, None),
            (MediaAction::SeekTo, Some(MediaSeek { track_token: 17, position_ms: 12_000 })),
        ] {
            let receiver = MediaState::default();
            let source = MediaState::default();
            for member in [&receiver, &source] { member.bind_peer(Some([1; 16])); }
            source.publish(vec![player(7, "Unchanged title")]).unwrap();
            transfer(&source, &receiver);
            let old_revision = receiver.data.lock().unwrap().peer_revision;
            for member in [&receiver, &source] { member.bind_peer(Some([2; 16])); }
            source.publish(vec![player(7, "Unchanged title")]).unwrap();
            transfer(&source, &receiver);
            let current_revision = receiver.data.lock().unwrap().peer_revision;
            assert_ne!(old_revision, current_revision);
            let before = {
                let data = receiver.data.lock().unwrap();
                (data.outgoing_id, data.outbound.is_some(), data.pending.len(), data.status)
            };
            let error = receiver.request_control_for_revision(
                Some(old_revision), 7, action, seek, Instant::now(),
            ).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
            let after = {
                let data = receiver.data.lock().unwrap();
                (data.outgoing_id, data.outbound.is_some(), data.pending.len(), data.status)
            };
            assert_eq!(before, after);
            receiver.request_control_for_revision(
                Some(current_revision), 7, action, seek, Instant::now(),
            ).unwrap();
            assert!(receiver.data.lock().unwrap().outbound.is_some());
        }
    }

    #[test]
    fn media_presentation_observer_wakes_on_complete_visible_player_changes() {
        let state = MediaState::default();
        state.bind_peer(Some([1; 16]));
        let stale = state.start_media_event_observer();
        let observer = state.start_media_event_observer();
        state.set_media_observer_presentation(observer, true);
        state.set_media_observer_presentation(stale, false);
        let events = || {
            state
                .wait_media_events(observer, Some(Duration::ZERO))
                .unwrap()
        };
        assert_eq!(events(), MediaEvents::default());

        // Feed the production decoder one part at a time, including reordered and repeated parts.
        let part = |revision: u64, index: usize, rows: &[MediaPlayer]| {
            let mut bytes = [0; MAX_SNAPSHOT_BYTES];
            bytes[..8].copy_from_slice(&revision.to_le_bytes());
            bytes[8] = index as u8;
            bytes[9] = rows.len() as u8;
            let len = encode_player(&rows[index], &mut bytes[SNAPSHOT_HEADER..]);
            state.receive(Kind::MediaSnapshot, &bytes[..SNAPSHOT_HEADER + len]);
        };
        let mut rows = vec![player(7, "First"), player(8, "Second")];
        part(1, 1, &rows);
        part(1, 1, &rows);
        assert!(!events().media_changed);
        part(1, 0, &rows);
        assert!(events().media_changed);
        part(1, 0, &rows);
        part(0, 1, &rows);
        assert!(!events().media_changed);

        let mut revision = 1;
        let mut commit = |rows: &[MediaPlayer]| {
            revision += 1;
            for index in 0..rows.len() {
                part(revision, index, rows);
            }
        };
        rows[0].position_ms = Some(11_100);
        commit(&rows);
        assert!(!events().media_changed);
        assert_eq!(state.data.lock().unwrap().remote.players, rows);

        rows[0].title = Some("New track".into());
        commit(&rows);
        assert!(events().media_changed);
        rows[0].can_next = false;
        commit(&rows);
        assert!(events().media_changed);
        rows[0].duration_ms = Some(26_000);
        commit(&rows);
        assert!(events().media_changed);
        rows[0].seek_token = Some(19);
        commit(&rows);
        assert!(events().media_changed);
        rows[0].seek_token = None;
        commit(&rows);
        assert!(events().media_changed);
        rows[0].position_ms = None;
        commit(&rows);
        assert!(events().media_changed);
        rows[0].position_ms = Some(12_000);
        commit(&rows);
        assert!(events().media_changed);
        rows[0].playback = MediaPlayback::Paused;
        commit(&rows);
        assert!(events().media_changed);
        rows[0].position_ms = Some(24_500);
        commit(&rows);
        assert!(events().media_changed);
        commit(&rows);
        assert!(!events().media_changed);
        rows.swap(0, 1);
        commit(&rows);
        assert!(events().media_changed);
        rows.remove(1);
        commit(&rows);
        assert!(events().media_changed);

        rows[0].name = "Other name".into();
        commit(&rows);
        assert!(events().media_changed);
        rows[0].id = 9;
        commit(&rows);
        let now = Instant::now();
        state.request(9, MediaAction::Next, now).unwrap();
        frames(&state, now + COMMAND_TIMEOUT);
        state.set_media_observer_presentation(observer, false);
        let pending = events();
        assert!(pending.action_result);
        assert!(!pending.media_changed);

        rows[0].title = Some("Hidden change".into());
        commit(&rows);
        assert!(!events().media_changed);
        assert_eq!(state.data.lock().unwrap().remote.players, rows);
    }

    #[test]
    fn a_waiting_observer_wakes_for_command_admission_and_result() {
        use std::sync::mpsc;

        let source = MediaState::default();
        let receiver = MediaState::default();
        source.bind_peer(Some([1; 16]));
        receiver.bind_peer(Some([2; 16]));
        receiver.publish(vec![player(42, "A")]).unwrap();
        transfer(&receiver, &source);
        let now = Instant::now();
        source.request(42, MediaAction::Next, now).unwrap();

        let await_signal = |state: &MediaState, trigger: &dyn Fn()| {
            let observer = state.start_media_event_observer();
            thread::scope(|scope| {
                let (tx, rx) = mpsc::channel();
                scope.spawn(move || {
                    let event = state.wait_media_events(observer, Some(Duration::from_secs(6)));
                    let _ = tx.send(event);
                });
                assert!(matches!(
                    rx.recv_timeout(Duration::from_millis(10)),
                    Err(mpsc::RecvTimeoutError::Timeout)
                ));
                trigger();
                rx.recv_timeout(Duration::from_secs(3)).unwrap().unwrap()
            })
        };
        let command = await_signal(&receiver, &|| {
            transfer(&source, &receiver);
        });
        assert!(command.control_ready);
        let request = receiver.take(now).unwrap();
        assert!(receiver.complete(request.request_id, MediaControlResult::Failed));
        let result = await_signal(&source, &|| {
            transfer(&receiver, &source);
        });
        assert!(result.action_result);
    }

    #[test]
    fn media_event_observer_reports_only_terminal_results_on_timeout_and_disconnect() {
        let local = MediaState::default();
        let peer = MediaState::default();
        local.bind_peer(Some([1; 16]));
        peer.bind_peer(Some([2; 16]));
        peer.publish(vec![player(42, "A")]).unwrap();
        transfer(&peer, &local);
        let observer = local.start_media_event_observer();
        let poll = || {
            local
                .wait_media_events(observer, Some(Duration::ZERO))
                .unwrap()
        };

        let now = Instant::now();
        local.request(42, MediaAction::Next, now).unwrap();
        local.request(42, MediaAction::Pause, now).unwrap();
        transfer(&local, &peer);
        let incoming = peer.take(now).unwrap();
        peer.complete(incoming.request_id, MediaControlResult::Applied);
        transfer(&peer, &local);
        assert!(!poll().action_result); // The queue still has its second command.
        frames(&local, now + COMMAND_TIMEOUT);
        assert!(poll().action_result);
        assert!(!poll().action_result);
        assert_eq!(
            local.data.lock().unwrap().status,
            MediaActionStatus::TimedOut
        );

        local
            .request(42, MediaAction::Next, Instant::now())
            .unwrap();
        local.bind_peer(None);
        assert!(poll().action_result);
        assert!(!poll().action_result);
        assert_eq!(
            local.data.lock().unwrap().status,
            MediaActionStatus::Disconnected
        );
    }

    #[test]
    fn stopping_replacing_and_closing_release_media_event_waiters() {
        use std::sync::mpsc;

        let state = Arc::new(MediaState::default());
        for operation in ["stop", "replace", "close"] {
            let observer = state.start_media_event_observer();
            assert_ne!(observer, 0);
            let waiting_state = Arc::clone(&state);
            let (starting, started) = mpsc::channel();
            let (finished, done) = mpsc::channel();
            let worker = thread::spawn(move || {
                starting.send(()).unwrap();
                // A missed wake fails the receive deadline below and still lets the worker exit.
                let result =
                    waiting_state.wait_media_events(observer, Some(Duration::from_secs(6)));
                let _ = finished.send(result.is_none());
            });
            started.recv_timeout(Duration::from_secs(3)).unwrap();
            assert!(matches!(
                done.recv_timeout(Duration::from_millis(10)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ));
            match operation {
                "stop" => state.stop_media_event_observer(observer),
                "replace" => {
                    let current = state.start_media_event_observer();
                    assert_ne!(current, observer);
                    state.stop_media_event_observer(observer);
                    assert!(state
                        .wait_media_events(current, Some(Duration::ZERO))
                        .is_some());
                }
                _ => state.close_media_event_observers(),
            }
            assert!(
                done.recv_timeout(Duration::from_secs(3)).unwrap(),
                "{operation}"
            );
            worker.join().unwrap();
        }
        assert_eq!(state.start_media_event_observer(), 0);
    }

    #[test]
    fn lost_ack_retries_without_reapplying_the_control_across_same_epoch_loss() {
        let now = Instant::now();
        let sender = MediaState::default();
        let receiver = MediaState::default();
        sender.bind_peer(Some([1; 16]));
        receiver.bind_peer(Some([2; 16]));
        receiver.publish(vec![player(42, "A")]).unwrap();
        for (kind, payload) in frames(&receiver, now) {
            sender.receive(kind, &payload);
        }
        assert_eq!(
            sender
                .request(42, MediaAction::Previous, now)
                .unwrap_err()
                .kind(),
            io::ErrorKind::Unsupported
        );
        sender.request(42, MediaAction::Next, now).unwrap();
        for (kind, payload) in frames(&sender, now) {
            receiver.receive(kind, &payload);
        }
        let action = receiver.take(now).unwrap();
        assert_eq!(action.player_id, 42);
        assert_eq!(action.action, MediaAction::Next);
        assert!(receiver.take(now).is_none());
        assert!(receiver.complete(action.request_id, MediaControlResult::Applied));
        let first_ack = frames(&receiver, now);
        assert!(first_ack.iter().any(|(kind, _)| *kind == Kind::MediaAck));

        receiver.bind_peer(None);
        receiver.bind_peer(Some([2; 16]));
        let retry = now + COMMAND_RETRY;
        for (kind, payload) in frames(&sender, retry) {
            receiver.receive(kind, &payload);
        }
        assert!(receiver.take(retry).is_none());
        for (kind, payload) in frames(&receiver, retry) {
            sender.receive(kind, &payload);
        }
        assert_eq!(
            sender.data.lock().unwrap().status,
            MediaActionStatus::Applied
        );

        sender.request(42, MediaAction::Pause, retry).unwrap();
        assert_eq!(
            sender.data.lock().unwrap().status,
            MediaActionStatus::Pending
        );
        frames(&sender, retry + COMMAND_TIMEOUT);
        assert_eq!(
            sender.data.lock().unwrap().status,
            MediaActionStatus::TimedOut
        );
    }

    #[test]
    fn absolute_seek_rejects_unsupported_targets_and_track_changes() {
        let requester = MediaState::default();
        let host = MediaState::default();
        requester.bind_peer(Some([1; 16]));
        host.bind_peer(Some([2; 16]));
        let mut current = player(7, "Original");
        host.publish(vec![current.clone()]).unwrap();
        transfer(&host, &requester);
        let seek = MediaSeek {
            track_token: 17,
            position_ms: 20_000,
        };
        let request =
            |seek| requester.request_control(7, MediaAction::SeekTo, Some(seek), Instant::now());
        for invalid in [
            MediaSeek {
                track_token: 0,
                ..seek
            },
            MediaSeek {
                track_token: 18,
                ..seek
            },
            MediaSeek {
                position_ms: 25_001,
                ..seek
            },
            MediaSeek {
                position_ms: u64::MAX,
                ..seek
            },
        ] {
            assert_eq!(
                request(invalid).unwrap_err().kind(),
                io::ErrorKind::Unsupported
            );
        }
        assert_eq!(
            requester
                .request(7, MediaAction::SeekTo, Instant::now())
                .unwrap_err()
                .kind(),
            io::ErrorKind::Unsupported
        );

        request(seek).unwrap();
        current.seek_token = Some(18);
        host.publish(vec![current.clone()]).unwrap();
        transfer(&requester, &host);
        assert!(host.wait_for_control(Duration::ZERO).is_none());
        transfer(&host, &requester);
        assert_eq!(
            requester.data.lock().unwrap().status,
            MediaActionStatus::Unavailable
        );

        transfer(&host, &requester);
        request(MediaSeek {
            track_token: 18,
            ..seek
        })
        .unwrap();
        transfer(&requester, &host);
        assert!(host
            .data
            .lock()
            .unwrap()
            .inbound
            .as_ref()
            .unwrap()
            .ready(Instant::now()));
        current.seek_token = Some(19);
        host.publish(vec![current.clone()]).unwrap();
        assert!(host.wait_for_control(Duration::ZERO).is_none());
        transfer(&host, &requester);
        assert_eq!(
            requester.data.lock().unwrap().status,
            MediaActionStatus::Unavailable
        );

        current.position_ms = None;
        host.publish(vec![current]).unwrap();
        transfer(&host, &requester);
        assert_eq!(
            requester.data.lock().unwrap().remote.players[0].seek_token,
            None
        );
        assert_eq!(
            request(MediaSeek {
                track_token: 19,
                ..seek
            })
            .unwrap_err()
            .kind(),
            io::ErrorKind::Unsupported
        );
    }

    #[test]
    fn seek_retransmission_is_applied_at_most_once() {
        let requester = MediaState::default();
        let host = MediaState::default();
        requester.bind_peer(Some([1; 16]));
        host.bind_peer(Some([2; 16]));
        host.publish(vec![player(7, "Original")]).unwrap();
        transfer(&host, &requester);
        let seek = MediaSeek {
            track_token: 17,
            position_ms: 25_000,
        };
        requester
            .request_control(7, MediaAction::SeekTo, Some(seek), Instant::now())
            .unwrap();
        let [(kind, payload)] = frames(&requester, Instant::now())
            .try_into()
            .expect("one seek packet");
        assert_eq!(kind, Kind::MediaCommand);
        assert_eq!(payload.len(), SEEK_COMMAND_BYTES);
        host.receive(kind, &payload);
        host.receive(kind, &payload);
        let control = host.wait_for_control(Duration::ZERO).unwrap();
        assert_eq!(control.action, MediaAction::SeekTo);
        assert_eq!(control.seek, Some(seek));
        assert!(host.wait_for_control(Duration::ZERO).is_none());
        assert!(host.complete(control.request_id, MediaControlResult::Applied));
        assert!(frames(&host, Instant::now())
            .iter()
            .any(|(kind, _)| *kind == Kind::MediaAck));
        host.receive(kind, &payload);
        assert!(host.wait_for_control(Duration::ZERO).is_none());
        transfer(&host, &requester);
        assert_eq!(
            requester.data.lock().unwrap().status,
            MediaActionStatus::Applied
        );
    }

    #[test]
    fn native_transport_directions_do_not_imply_fixed_or_absolute_seek() {
        let requester = MediaState::default();
        let host = MediaState::default();
        requester.bind_peer(Some([1; 16]));
        host.bind_peer(Some([2; 16]));
        let mut current = player(7, "Live show");
        current.position_ms = None;
        current.duration_ms = None;
        current.can_seek_forward = false;
        current.can_rewind = true;
        current.can_fast_forward = true;
        host.publish(vec![current.clone()]).unwrap();
        transfer(&host, &requester);
        let published = requester.data.lock().unwrap().remote.players[0].clone();
        assert!(published.supports(MediaAction::FastForward));
        assert!(published.supports(MediaAction::Rewind));
        assert!(!published.supports(MediaAction::SeekForward));
        assert!(!published.supports(MediaAction::SeekBackward));
        assert!(!published.supports(MediaAction::SeekTo));

        requester
            .request(7, MediaAction::FastForward, Instant::now())
            .unwrap();
        transfer(&requester, &host);
        current.can_fast_forward = false;
        host.publish(vec![current]).unwrap();
        assert!(host.take(Instant::now()).is_none());
        transfer(&host, &requester);
        assert_eq!(
            requester.data.lock().unwrap().status,
            MediaActionStatus::Unavailable
        );
        transfer(&host, &requester);
        assert!(requester
            .request(7, MediaAction::FastForward, Instant::now())
            .is_err());

        requester
            .request(7, MediaAction::Rewind, Instant::now())
            .unwrap();
        let [(kind, payload)] = frames(&requester, Instant::now())
            .try_into()
            .expect("one rewind packet");
        assert_eq!(kind, Kind::MediaCommand);
        assert_eq!(payload.len(), COMMAND_BYTES);
        host.receive(kind, &payload);
        let claimed = host.take(Instant::now()).unwrap();
        assert_eq!(claimed.action, MediaAction::Rewind);
        assert_eq!(claimed.seek, None);
        assert!(host.complete(claimed.request_id, MediaControlResult::Applied));
        host.receive(kind, &payload);
        assert!(host.take(Instant::now()).is_none());
        transfer(&host, &requester);
        assert_eq!(
            requester.data.lock().unwrap().status,
            MediaActionStatus::Applied
        );
    }

    #[test]
    fn quick_play_pause_actions_are_ordered_and_a_failed_action_is_reverted() {
        let start = Instant::now();
        let remote = MediaState::default();
        let host = MediaState::default();
        remote.bind_peer(Some([1; 16]));
        host.bind_peer(Some([2; 16]));
        host.publish(vec![player(42, "A")]).unwrap();
        for (kind, payload) in frames(&host, start) {
            remote.receive(kind, &payload);
        }
        assert_eq!(
            remote.data.lock().unwrap().projected_media(start).players[0].position_ms,
            Some(11_000)
        );
        assert_eq!(
            remote.data.lock().unwrap().projected_media(start).players[0].duration_ms,
            Some(25_000)
        );
        remote.request(42, MediaAction::PlayPause, start).unwrap();
        assert_eq!(
            remote.data.lock().unwrap().projected_media(start).players[0].playback,
            MediaPlayback::Paused
        );
        remote.request(42, MediaAction::PlayPause, start).unwrap();
        assert_eq!(
            remote.data.lock().unwrap().projected_media(start).players[0].playback,
            MediaPlayback::Playing
        );

        let transfer = |sender: &MediaState, receiver: &MediaState| {
            for (kind, payload) in frames(sender, Instant::now()) {
                receiver.receive(kind, &payload);
            }
        };
        transfer(&remote, &host);
        let pause = host.wait_for_control(Duration::ZERO).unwrap();
        assert_eq!(pause.action, MediaAction::Pause);
        assert!(host.wait_for_control(Duration::ZERO).is_none());
        assert!(host.complete(pause.request_id, MediaControlResult::Applied));
        transfer(&host, &remote);
        transfer(&remote, &host);
        let play = host.wait_for_control(Duration::ZERO).unwrap();
        assert_eq!(play.action, MediaAction::Play);
        assert!(host.complete(play.request_id, MediaControlResult::Failed));
        transfer(&host, &remote);

        let data = remote.data.lock().unwrap();
        assert_eq!(data.status, MediaActionStatus::Failed);
        assert_eq!(
            data.projected_media(start).players[0].playback,
            MediaPlayback::Paused
        );
        assert_eq!(
            data.projected_media(start + CONFIRMATION_GRACE + Duration::from_millis(100))
                .players[0]
                .playback,
            MediaPlayback::Playing
        );
    }

    #[test]
    fn delayed_snapshot_cannot_revert_an_acknowledged_reversal() {
        let remote = MediaState::default();
        // Assemble and acknowledge the snapshots while delaying their delivery to the controls.
        let observer = MediaState::default();
        let host = MediaState::default();
        remote.bind_peer(Some([1; 16]));
        observer.bind_peer(Some([1; 16]));
        host.bind_peer(Some([2; 16]));
        let mut actual = player(42, "A");
        host.publish(vec![actual.clone()]).unwrap();
        transfer(&host, &remote);
        let now = Instant::now();

        remote.request(42, MediaAction::PlayPause, now).unwrap();
        remote.request(42, MediaAction::PlayPause, now).unwrap();
        transfer(&remote, &host);
        let pause = host.take(now).unwrap();
        assert_eq!(pause.action, MediaAction::Pause);
        assert!(host.complete(pause.request_id, MediaControlResult::Applied));
        transfer(&host, &remote);

        actual.position_ms = Some(11_200);
        host.publish(vec![actual.clone()]).unwrap();
        let [(still_playing, pre_pause)] = transfer(&host, &observer).try_into().unwrap();
        actual.playback = MediaPlayback::Paused;
        host.publish(vec![actual.clone()]).unwrap();
        let [(paused, intermediate)] = transfer(&host, &observer).try_into().unwrap();
        assert_eq!(
            (still_playing, paused),
            (Kind::MediaSnapshot, Kind::MediaSnapshot)
        );

        transfer(&remote, &host);
        let play = host.take(now).unwrap();
        assert_eq!(play.action, MediaAction::Play);
        assert!(host.complete(play.request_id, MediaControlResult::Applied));
        transfer(&host, &remote);
        remote.receive(still_playing, &pre_pause);
        remote.receive(paused, &intermediate);
        let playback = |at| remote.data.lock().unwrap().projected_media(at).players[0].playback;
        assert_eq!(
            remote.data.lock().unwrap().status,
            MediaActionStatus::Applied
        );
        assert_eq!(playback(Instant::now()), MediaPlayback::Playing);
        assert_eq!(
            playback(Instant::now() + CONFIRMATION_GRACE),
            MediaPlayback::Paused
        );

        actual.playback = MediaPlayback::Playing;
        host.publish(vec![actual.clone()]).unwrap();
        transfer(&host, &remote);
        assert!(remote.data.lock().unwrap().acknowledged.is_empty());

        actual.playback = MediaPlayback::Paused;
        host.publish(vec![actual]).unwrap();
        transfer(&host, &remote);
        assert_eq!(playback(Instant::now()), MediaPlayback::Paused);
    }

    #[test]
    fn multiple_reversals_wait_for_ordered_provider_states() {
        for count in [3, 4] {
            let remote = MediaState::default();
            let observer = MediaState::default();
            let host = MediaState::default();
            remote.bind_peer(Some([1; 16]));
            observer.bind_peer(Some([1; 16]));
            host.bind_peer(Some([2; 16]));
            let mut actual = player(42, "A");
            host.publish(vec![actual.clone()]).unwrap();
            transfer(&host, &remote);
            let now = Instant::now();
            for _ in 0..count {
                remote.request(42, MediaAction::PlayPause, now).unwrap();
            }

            let mut delayed = Vec::new();
            for press in 0..count {
                transfer(&remote, &host);
                let action = host.take(now).unwrap();
                let expected = if press % 2 == 0 {
                    MediaAction::Pause
                } else {
                    MediaAction::Play
                };
                assert_eq!(action.action, expected);
                assert!(host.complete(action.request_id, MediaControlResult::Applied));
                transfer(&host, &remote);
                actual.playback = target_playback(action.action).unwrap();
                host.publish(vec![actual.clone()]).unwrap();
                delayed.extend(transfer(&host, &observer));
            }
            assert_eq!(delayed.len(), count);
            for (kind, snapshot) in delayed {
                assert_eq!(kind, Kind::MediaSnapshot);
                remote.receive(kind, &snapshot);
                assert_eq!(
                    remote
                        .data
                        .lock()
                        .unwrap()
                        .projected_media(Instant::now())
                        .players[0]
                        .playback,
                    actual.playback,
                    "after {count} presses"
                );
            }
            assert!(remote.data.lock().unwrap().acknowledged.is_empty());
        }
    }

    #[test]
    fn coalesced_reversal_expires_without_inventing_a_confirmation() {
        let mut media = MediaData::default();
        let player = player(42, "A");
        let now = Instant::now();
        media.replace_snapshot(vec![player.clone()]);
        media.confirm_playback(42, MediaPlayback::Playing, now);
        assert!(media.acknowledged.is_empty());
        media.confirm_playback(42, MediaPlayback::Paused, now);
        media.confirm_playback(42, MediaPlayback::Playing, now);
        media.confirm_playback(42, MediaPlayback::Playing, now);
        assert_eq!(media.acknowledged[0].remaining_transitions, 2);

        media.replace_snapshot(vec![player.clone()]);
        let mut paused = player;
        paused.playback = MediaPlayback::Paused;
        media.replace_snapshot(vec![paused]);
        assert_eq!(
            media.projected_media(now).players[0].playback,
            MediaPlayback::Playing
        );
        assert_eq!(
            media.projected_media(now + CONFIRMATION_GRACE).players[0].playback,
            MediaPlayback::Paused
        );
        media.replace_snapshot(Vec::new());
        assert!(media.acknowledged.is_empty());
    }

    #[test]
    fn timed_out_result_cannot_restart_projection() {
        let remote = MediaState::default();
        let host = MediaState::default();
        remote.bind_peer(Some([1; 16]));
        host.bind_peer(Some([2; 16]));
        host.publish(vec![player(42, "A")]).unwrap();
        transfer(&host, &remote);

        let now = Instant::now();
        remote.request(42, MediaAction::Pause, now).unwrap();
        transfer(&remote, &host);
        let pause = host.take(now).unwrap();
        assert!(host.complete(pause.request_id, MediaControlResult::Applied));
        let [(kind, ack)] = frames(&host, Instant::now()).try_into().unwrap();
        assert_eq!(kind, Kind::MediaAck);

        let mut state = remote.data.lock().unwrap();
        let deadline = now + COMMAND_TIMEOUT;
        state.ingest_ack(&ack, deadline);
        assert_eq!(state.status, MediaActionStatus::TimedOut);
        assert_eq!(
            state.projected_media(deadline).players[0].playback,
            MediaPlayback::Playing
        );
    }

    #[test]
    fn snapshot_is_atomic_under_loss_and_text_is_sanitized() {
        let now = Instant::now();
        let sender = MediaState::default();
        let receiver = MediaState::default();
        sender.bind_peer(Some([1; 16]));
        receiver.bind_peer(Some([2; 16]));
        let mut first = player(1, &"🎶".repeat(100));
        first.name = "\u{1b}Player\nA\u{202e} ".to_owned();
        sender.publish(vec![first, player(2, "B")]).unwrap();

        let dropped = frames(&sender, now);
        assert_eq!(dropped.len(), 1);
        for (kind, payload) in frames(&sender, now + PART_INTERVAL) {
            receiver.receive(kind, &payload);
        }
        assert!(!receiver.data.lock().unwrap().remote.supported);
        let retry = now + PART_INTERVAL + SNAPSHOT_RETRY;
        for (kind, payload) in frames(&sender, retry) {
            receiver.receive(kind, &payload);
        }
        let snapshot = receiver.data.lock().unwrap().remote.clone();
        assert!(snapshot.supported);
        assert_eq!(snapshot.players.len(), 2);
        assert_eq!(snapshot.players[0].name, "PlayerA");
        assert_eq!(
            snapshot.players[0].title.as_ref().unwrap().len(),
            MAX_TITLE_BYTES
        );
        assert_eq!(snapshot.players[1].title.as_deref(), Some("B"));
        let [(kind, receipt)] = frames(&receiver, retry).try_into().unwrap();
        assert_eq!(kind, Kind::MediaSnapshotReceipt);
        sender.receive_at(kind, &receipt, retry);
        assert!(frames(&sender, retry + MEDIA_IDLE_WAIT).is_empty());
    }

    #[test]
    fn changing_one_player_does_not_starve_other_players_in_the_snapshot() {
        let now = Instant::now();
        let sender = MediaState::default();
        let receiver = MediaState::default();
        sender.bind_peer(Some([1; 16]));
        receiver.bind_peer(Some([2; 16]));
        let original = vec![player(1, "First"), player(2, "Second"), player(3, "Third")];
        let mut latest = original.clone();
        for part in 0..3 {
            latest[0].position_ms = Some(11_000 + u64::from(part));
            sender.publish(latest.clone()).unwrap();
            for (kind, payload) in frames(&sender, now + PART_INTERVAL * part) {
                let at = now + PART_INTERVAL * part;
                receiver.receive_at(kind, &payload, at);
                if let Some(receipt) = receiver.data.lock().unwrap().snapshot_receipt(at) {
                    sender.receive_at(Kind::MediaSnapshotReceipt, &receipt, at);
                }
            }
        }
        assert_eq!(receiver.data.lock().unwrap().remote.players, original);
        for part in 3..6 {
            for (kind, payload) in frames(&sender, now + PART_INTERVAL * part) {
                let at = now + PART_INTERVAL * part;
                receiver.receive_at(kind, &payload, at);
                if let Some(receipt) = receiver.data.lock().unwrap().snapshot_receipt(at) {
                    sender.receive_at(Kind::MediaSnapshotReceipt, &receipt, at);
                }
            }
        }
        assert_eq!(receiver.data.lock().unwrap().remote.players, latest);

        latest[0].position_ms = Some(12_000);
        sender.publish(latest).unwrap();
        for (kind, payload) in frames(&sender, now + PART_INTERVAL * 6) {
            receiver.receive(kind, &payload);
        }
        sender.publish(Vec::new()).unwrap();
        for (kind, payload) in frames(&sender, now + PART_INTERVAL * 7) {
            receiver.receive(kind, &payload);
        }
        assert!(receiver.data.lock().unwrap().remote.players.is_empty());
    }

    #[test]
    fn first_rtt_reschedules_an_already_lost_initial_snapshot() {
        let sender = MediaState::default();
        let receiver = MediaState::default();
        sender.bind_peer(Some([1; 16]));
        receiver.bind_peer(Some([2; 16]));
        let start = Instant::now();
        sender.publish(vec![player(42, "Latest")]).unwrap();
        let [(kind, lost)] = frames(&sender, start).try_into().unwrap();
        assert_eq!(kind, Kind::MediaSnapshot);
        assert_eq!(sender.wait_time(start), SNAPSHOT_RETRY);

        let observed = start + Duration::from_millis(15);
        assert!(sender.observe_link(start, observed, None));
        let probe = observed + sender.wait_time(observed);
        assert_eq!(probe, start + Duration::from_millis(38));
        let [(kind, recovered)] = frames(&sender, probe).try_into().unwrap();
        assert_eq!(recovered, lost);
        receiver.receive_at(kind, &recovered, probe);
        let [(kind, receipt)] = frames(&receiver, probe).try_into().unwrap();
        assert_eq!(kind, Kind::MediaSnapshotReceipt);
        sender.receive_at(kind, &receipt, probe);
        assert!(frames(&sender, probe + MEDIA_IDLE_WAIT).is_empty());
    }

    #[test]
    fn short_rtt_with_audio_loss_recovers_a_missing_snapshot_or_receipt() {
        for (rtt_ms, error_permille) in [(12, 30), (15, 300)] {
            for lose_snapshot in [true, false] {
                let publisher = MediaState::default();
                let viewer = MediaState::default();
                publisher.bind_peer(Some([1; 16]));
                viewer.bind_peer(Some([2; 16]));
                let sent = Instant::now();
                let rtt = Duration::from_millis(rtt_ms);
                let now = sent + rtt;
                for peer in [&publisher, &viewer] {
                    peer.observe_link(sent, now, Some(error_permille));
                }
                let players = if lose_snapshot {
                    vec![player(7, "Title")]
                } else {
                    Vec::new()
                };
                publisher.publish(players.clone()).unwrap();
                let [(snapshot, first)] = frames(&publisher, now).try_into().unwrap();
                assert_eq!(snapshot, Kind::MediaSnapshot);
                if !lose_snapshot {
                    let arrived = now + rtt / 2;
                    viewer.receive_at(snapshot, &first, arrived);
                    let [(kind, _lost)] = frames(&viewer, arrived).try_into().unwrap();
                    assert_eq!(kind, Kind::MediaSnapshotReceipt);
                }
                let delay = publisher.wait_time(now);
                assert_eq!(delay, Duration::from_millis(40));
                let probe = now + delay;
                let [(kind, part)] = frames(&publisher, probe).try_into().unwrap();
                assert_eq!((kind, &part), (snapshot, &first));
                assert!(publisher.wait_time(probe) >= delay * 2);
                let arrived = probe + rtt / 2;
                viewer.receive_at(kind, &part, arrived);
                let [(kind, receipt)] = frames(&viewer, arrived).try_into().unwrap();
                assert_eq!(kind, Kind::MediaSnapshotReceipt);
                assert_eq!(&receipt[8..], &[0, 0]);
                publisher.receive_at(kind, &receipt, probe + rtt);
                assert!(frames(&publisher, probe + MEDIA_IDLE_WAIT).is_empty());
                assert_eq!(
                    viewer.data.lock().unwrap().remote,
                    MediaSnapshot {
                        supported: true,
                        players
                    }
                );
            }
        }
    }

    #[test]
    fn rebind_ignores_a_late_probe_and_a_sender_turn_for_the_previous_epoch() {
        let state = MediaState::default();
        state.bind_peer(Some([1; 16]));
        let sent = Instant::now();
        state.bind_peer(Some([2; 16]));
        assert!(!state.observe_link(sent, sent + Duration::from_millis(15), None));
        state.transmit([1; 16], sent, |_, _| {
            panic!("stale sender consumed new publication")
        });
        let [(kind, _)] = frames(&state, sent).try_into().unwrap();
        assert_eq!(kind, Kind::MediaSnapshot);
        assert_eq!(state.wait_time(sent), SNAPSHOT_RETRY);
    }

    #[test]
    fn local_command_or_result_loss_recovers_once_and_precedes_due_metadata() {
        for action in [
            MediaAction::Play,
            MediaAction::Next,
            MediaAction::SeekForward,
        ] {
            for lose_command in [true, false] {
                let sender = MediaState::default();
                let host = MediaState::default();
                sender.bind_peer(Some([1; 16]));
                host.bind_peer(Some([2; 16]));
                host.publish(vec![player(42, "A")]).unwrap();
                let probe = Instant::now();
                let now = probe + Duration::from_millis(15);
                transfer(&host, &sender);
                sender.observe_link(probe, now, None);
                sender.request(42, action, now).unwrap();
                let [(kind, command)] = frames(&sender, now).try_into().unwrap();
                assert_eq!(kind, Kind::MediaCommand);
                let [(meta, _)] = frames(&sender, now).try_into().unwrap();
                assert_eq!(meta, Kind::MediaSnapshot);
                if !lose_command {
                    host.receive_at(kind, &command, now);
                    let request = host.take(now).unwrap();
                    assert_eq!(request.action, action);
                    assert!(host.complete(request.request_id, MediaControlResult::Applied));
                    let [(ack, _)] = frames(&host, now).try_into().unwrap();
                    assert_eq!(ack, Kind::MediaAck);
                }
                let delay = sender.wait_time(now);
                assert!((Duration::from_millis(20)..=Duration::from_millis(50)).contains(&delay));
                let [(kind, retry)] = frames(&sender, now + delay).try_into().unwrap();
                assert_eq!((kind, &retry), (Kind::MediaCommand, &command));
                host.receive_at(kind, &retry, now + delay);
                host.receive_at(kind, &retry, now + delay);
                if lose_command {
                    let request = host.take(now + delay).unwrap();
                    assert_eq!(request.action, action);
                    assert!(host.complete(request.request_id, MediaControlResult::Applied));
                }
                assert!(host.take(now + delay).is_none());
                let [(ack, ack_body)] = frames(&host, now + delay).try_into().unwrap();
                assert_eq!(ack, Kind::MediaAck);
                sender.receive_at(ack, &ack_body, now + delay);
                assert_eq!(
                    sender.data.lock().unwrap().status,
                    MediaActionStatus::Applied
                );
            }
        }
    }

    #[test]
    fn weak_link_slows_metadata_and_unanswered_commands_back_off() {
        for (sample, error) in [(None, None), (Some(250), None), (Some(15), Some(180))] {
            let state = MediaState::default();
            state.bind_peer(Some([1; 16]));
            let sent = Instant::now();
            let now = sent + Duration::from_millis(sample.unwrap_or(0));
            if sample.is_some() {
                state.observe_link(sent, now, error);
            }
            let local = vec![player(1, "A"), player(2, "B")];
            state.publish(local.clone()).unwrap();
            assert_eq!(frames(&state, now).len(), 1);
            let part = state.wait_time(now);
            if sample.is_some() {
                assert!(part >= PART_INTERVAL * 2);
            } else {
                assert_eq!(part, PART_INTERVAL);
            }
            assert_eq!(frames(&state, now + part).len(), 1);
            let repeat = state.wait_time(now + part);
            match sample {
                None => assert_eq!(repeat, SNAPSHOT_RETRY),
                Some(15) => assert_eq!(repeat, part * 2 + Duration::from_millis(15)),
                Some(_) => assert!(repeat >= Duration::from_millis(500)),
            }

            let mut data = state.data.lock().unwrap();
            data.replace_snapshot(local);
            drop(data);
            state.request(1, MediaAction::Next, now).unwrap();
            let mut sends = Vec::new();
            for step in 0..=3000 {
                let at = now + Duration::from_millis(step);
                if frames(&state, at)
                    .iter()
                    .any(|(kind, _)| *kind == Kind::MediaCommand)
                {
                    sends.push(step);
                }
            }
            assert_eq!(sends[0], 0);
            match sample {
                Some(250) => assert!(sends[1] >= 500),
                None => assert_eq!(sends[1], COMMAND_RETRY.as_millis() as u64),
                _ => {}
            }
            assert!(sends[2] - sends[1] > sends[1], "{sends:?}");
            assert!(sends.len() <= 10, "{sends:?}");
            assert_eq!(
                state.data.lock().unwrap().status,
                MediaActionStatus::TimedOut
            );
        }
    }

    #[test]
    fn negotiated_artist_remains_atomic_and_legacy_snapshots_keep_full_titles() {
        let sender = MediaState::default();
        let receiver = MediaState::default();
        sender.bind_peer(Some([1; 16]));
        receiver.bind_peer(Some([1; 16]));
        let mut row = player(42, &"T".repeat(MAX_TITLE_BYTES));
        row.name = "N".repeat(MAX_NAME_BYTES);
        row.artist = Some("é".repeat(MAX_ARTIST_BYTES / 2 + 1));
        sender.publish(vec![row.clone()]).unwrap();
        let now = Instant::now();
        let mut state = sender.data.lock().unwrap();
        let legacy = state.snapshot_part(now).unwrap();
        assert_eq!(legacy.kind, Kind::MediaSnapshot);
        assert_eq!(legacy.len, MAX_SNAPSHOT_BYTES);
        receiver.receive_at(legacy.kind, &legacy.body[..legacy.len], now);
        let legacy_row = receiver.data.lock().unwrap().remote.players[0].clone();
        assert_eq!(legacy_row.artist, None);
        assert_eq!(legacy_row.title, row.title);
        state.snapshots.artist_supported = true;
        state.snapshots.refresh();
        state.snapshot_id += 1;
        let rich = state.snapshot_part(now).unwrap();
        assert_eq!(rich.kind, Kind::MediaSnapshotArtist);
        assert_eq!(rich.len, MAX_PLAYER_PACKET_BYTES);
        let mut invalid = rich.body;
        invalid[rich.len - 1] = 0xff;
        assert!(!receiver.receive_at(rich.kind, &invalid[..rich.len], now));
        assert_eq!(receiver.data.lock().unwrap().remote.players[0], legacy_row);
        receiver.receive_at(rich.kind, &rich.body[..rich.len], now);
        let remote = receiver.data.lock().unwrap();
        assert_eq!(
            remote.remote.players[0].artist,
            Some("é".repeat(MAX_ARTIST_BYTES / 2))
        );
        assert_eq!(remote.remote.players[0].title, row.title);
    }

    #[test]
    fn authenticated_session_roundtrips_media_and_ack() {
        let bind = SocketAddr::from(([127, 0, 0, 1], 0));
        let key = PairingKey::generate().unwrap();
        let host = Session::start(Config {
            bind,
            mode: Mode::Host,
            key: key.clone(),
        })
        .unwrap();
        let join_config = Config {
            bind,
            mode: Mode::Join(host.local_addr()),
            key,
        };
        let mut second = player(8, "Second");
        second.seek_token = Some(18);
        second.artist = Some("Source artist".into());
        let published = vec![player(7, "First"), second, player(9, "Third")];
        host.publish_media_with_items(published.clone(), &[(8, 41)])
            .unwrap();

        let image = include_bytes!("media/test-cover.jpg");
        host.publish_media_artwork(8, Some(image)).unwrap();
        let join = Session::start(join_config).unwrap();
        wait(|| join.remote_media().players == published);
        // Keep PCM flowing while authenticated JPEG chunks and their
        // receipts cross the same pair of UDP endpoints.
        wait(|| {
            host.push_capture(&[1200; crate::codec::FRAME_SAMPLES]);
            let installed = join
                .inner
                .media
                .data
                .lock()
                .unwrap()
                .snapshots
                .remote_items
                .get(&8)
                .copied();
            installed == Some(41)
                && join.remote_media_artwork(&published[1]).as_deref() == Some(image.as_slice())
                && join.stats().received_signal_packets > 0
        });
        let generation = join.remote_media_artwork_generation(&published[1]);
        assert_ne!(generation, 0);
        let (supported, players) = join.remote_media_with_artwork_generations();
        assert!(supported);
        assert_eq!(players[1], (published[1].clone(), generation));
        assert_eq!(
            join.remote_media_artwork_at(
                8,
                Some("Second"),
                Some("Source artist"),
                Some(18),
                generation
            )
            .as_deref(),
            Some(image.as_slice())
        );
        assert!(join
            .remote_media_artwork_at(
                8,
                Some("Second"),
                Some("Other artist"),
                Some(18),
                generation
            )
            .is_none());
        let (snapshot_player, snapshot_generation) = &players[1];
        let lookup_snapshot_cover = || {
            join.remote_media_artwork_at(
                snapshot_player.id,
                snapshot_player.title.as_deref(),
                snapshot_player.artist.as_deref(),
                snapshot_player.seek_token,
                *snapshot_generation,
            )
        };
        let mut revised = published.clone();
        for (position, token) in [(None, None), (Some(14000), Some(19))] {
            revised[1].position_ms = position;
            revised[1].seek_token = token;
            host.publish_media_with_items(revised.clone(), &[(8, 41)])
                .unwrap();
            wait(|| join.remote_media().players == revised);
            assert_eq!(
                join.remote_media_artwork_generation(&revised[1]),
                generation
            );
            // The UI can resolve an older row after a newer snapshot arrived.
            assert_eq!(lookup_snapshot_cover().as_deref(), Some(image.as_slice()));
            assert!(join
                .request_media_seek(
                    8,
                    MediaSeek {
                        track_token: 18,
                        position_ms: 1000
                    }
                )
                .is_err());
        }
        host.publish_media_with_items(revised.clone(), &[(8, 42)])
            .unwrap();
        wait(|| {
            let data = join.inner.media.data.lock().unwrap();
            data.snapshots.remote_items.get(&8) == Some(&42)
                && data.artwork.complete_generation(8) == 0
        });
        // Item 42 replaced item 41 without changing the visible row.
        assert!(lookup_snapshot_cover().is_none());
        let old_track = published[1].clone();
        // A complete receipt releases the next revision on the same authenticated link.
        let mut updated = published;
        updated[1].title = Some("Changed title".into());
        host.publish_media(updated.clone()).unwrap();
        wait(|| join.remote_media().players == updated);
        assert!(join.remote_media_artwork(&updated[1]).is_none());
        assert!(join.remote_media_artwork(&old_track).is_none());
        assert_eq!(join.remote_media_artwork_generation(&old_track), 0);
        assert!(join
            .remote_media_artwork_at(
                8,
                Some("Second"),
                Some("Source artist"),
                Some(18),
                generation
            )
            .is_none());
        wait(|| host.remote_media().supported);
        assert!(host.remote_media().players.is_empty());
        join.request_media_action(7, MediaAction::Pause).unwrap();
        let request = host.wait_for_media_control(Duration::from_secs(2)).unwrap();
        assert_eq!(request.player_id, 7);
        assert_eq!(request.action, MediaAction::Pause);
        assert!(host.take_media_controls().is_empty());
        host.complete_media_control(request.request_id, MediaControlResult::Applied);
        wait(|| join.media_action_status() == MediaActionStatus::Applied);
        assert_eq!(
            join.request_media_action(7, MediaAction::SeekTo)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        let seek = MediaSeek {
            track_token: 18,
            position_ms: 4500,
        };
        assert!(join.request_media_seek(9, seek).is_err());
        join.request_media_seek(8, seek).unwrap();
        let request = host.wait_for_media_control(Duration::from_secs(2)).unwrap();
        assert_eq!(request.player_id, 8);
        assert_eq!(request.seek, Some(seek));
        host.complete_media_control(request.request_id, MediaControlResult::Applied);
        wait(|| join.media_action_status() == MediaActionStatus::Applied);
        join.request_media_action(9, MediaAction::SeekForward)
            .unwrap();
        let request = host.wait_for_media_control(Duration::from_secs(2)).unwrap();
        assert_eq!(request.player_id, 9);
        assert_eq!(request.action, MediaAction::SeekForward);
        host.complete_media_control(request.request_id, MediaControlResult::Applied);
        wait(|| join.media_action_status() == MediaActionStatus::Applied);

        // Unscoped rows still require the exact token even for a complete cover.
        host.publish_media_artwork(9, Some(image)).unwrap();
        let unscoped = &updated[2];
        wait(|| join.remote_media_artwork_generation(unscoped) != 0);
        let unscoped_generation = join.remote_media_artwork_generation(unscoped);
        let lookup_unscoped_cover = |seek_token| {
            join.remote_media_artwork_at(
                unscoped.id,
                unscoped.title.as_deref(),
                unscoped.artist.as_deref(),
                seek_token,
                unscoped_generation,
            )
        };
        assert_eq!(
            lookup_unscoped_cover(unscoped.seek_token).as_deref(),
            Some(image.as_slice())
        );
        assert!(lookup_unscoped_cover(Some(21)).is_none());
    }
}
