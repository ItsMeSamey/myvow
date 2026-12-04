use std::{
    collections::{BTreeMap, VecDeque},
    io,
    sync::{atomic::{AtomicU8, Ordering}, Arc, Condvar, Mutex, MutexGuard, TryLockError},
    time::{Duration, Instant},
};

use crate::{wire::Kind, Session};

pub(crate) mod artwork;
mod jpeg;
mod snapshot;
pub use artwork::{MAX_MEDIA_ARTWORK_BYTES, MAX_MEDIA_ARTWORK_EDGE};
use snapshot::SnapshotDelivery;

#[cfg(test)]
mod command_retry_tests;
#[cfg(test)]
mod playback_projection_tests;
#[cfg(test)]
mod snapshot_tests;

#[cfg(test)]
mod sender_contention_tests;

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
const MAX_INBOUND_CONTROLS: usize = MAX_QUEUED_CONTROLS + 1;
// A successful local ACK submission cannot tell us whether the requester got it.
// Reserve result retention at admission, including when published players change.
const MAX_RECEIPTS_PER_PLAYER: usize = 128;
const MAX_RECEIPTS: usize = 512;
// Only outstanding socket callbacks need this storage. Bound it independently
// of callbacks whose original control has since left its lane.
const MAX_PENDING_OFFERS: usize = MAX_RECEIPTS + MAX_QUEUED_CONTROLS;
const MEDIA_CONTENTION_RECHECK: Duration = Duration::from_millis(10);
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
    #[cfg(test)]
    sender_contentions: std::sync::atomic::AtomicU64,
}

#[derive(Default)]
struct MediaData {
    pending_offers: Vec<PendingOffer>,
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
    outbound: VecDeque<Outbound>,
    waiting_for_ack: Vec<PendingReply>,
    batch_failure: Option<MediaActionStatus>,
    acknowledged: Vec<PlaybackConfirmation>,
    playback_handoffs: Vec<PlaybackHandoff>,
    inbound: VecDeque<Inbound>,
    next_control_class: ControlClass,
    last_ack_id: [u64; 2],
    saved_results: Vec<SavedResult>,
    saved_ack_work: bool,
    next_saved_expiry: Option<Instant>,
    highest_received_id: u64,
    player_watermarks: Vec<(u32, u64)>,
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
    fn presentation_changed(&mut self) {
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
    uncertainty: PlaybackUncertainty,
}

impl PlaybackConfirmation {
    fn active(&self, now: Instant) -> bool {
        now < self.expires && (self.remaining_transitions != 0 || self.uncertainty.is_uncertain())
    }
}

#[derive(Default)]
struct PlaybackUncertainty {
    // Accepted sends can affect snapshot order throughout the existing grace.
    // Unresolved first offers count provisionally and settle by command ID.
    accepted_until: Option<Instant>,
    pending_offers: Vec<PlaybackOffer>,
}

#[derive(Clone, Copy)]
struct PlaybackOffer {
    id: u64,
    admit_until: Instant,
}

struct PlaybackHandoff {
    player_id: u32,
    // Older ACKs cannot consume a handoff made by a newer retired request.
    through_id: u64,
    uncertainty: PlaybackUncertainty,
}

impl PlaybackUncertainty {
    fn is_uncertain(&self) -> bool {
        self.accepted_until.is_some() || !self.pending_offers.is_empty()
    }

    fn add_offer(&mut self, offer: PlaybackOffer, first_offer_pending: bool) {
        if !first_offer_pending {
            self.mark_accepted(offer.admit_until);
        } else if self.accepted_until < Some(offer.admit_until)
            && !self.pending_offers.iter().any(|pending| pending.id == offer.id)
        {
            self.pending_offers.push(offer);
        }
    }

    fn merge(&mut self, other: Self) {
        if self.is_uncertain() {
            self.extend(&other, None);
        } else {
            *self = other;
        }
    }

    fn extend(&mut self, other: &Self, admitted_at: Option<Instant>) {
        if let Some(until) = other.accepted_until.filter(|until| admitted_at.is_none_or(|at| at < *until)) {
            self.mark_accepted(until);
        }
        for &offer in &other.pending_offers {
            if admitted_at.is_none_or(|at| at < offer.admit_until) {
                self.add_offer(offer, true);
            }
        }
    }

    fn prune_admission(&mut self, now: Instant) {
        self.accepted_until = self.accepted_until.filter(|until| now < *until);
        self.pending_offers.retain(|offer| now < offer.admit_until);
    }

    fn allows_admission(&self, now: Instant) -> bool {
        self.accepted_until.is_some_and(|until| now < until)
            || self.pending_offers.iter().any(|offer| now < offer.admit_until)
    }

    fn mark_accepted(&mut self, admit_until: Instant) {
        self.accepted_until = self.accepted_until.max(Some(admit_until));
        self.pending_offers.retain(|offer| admit_until < offer.admit_until);
    }

    fn resolve_offer(&mut self, id: u64, accepted: bool) {
        if let Some(index) = self.pending_offers.iter().position(|pending| pending.id == id) {
            let offer = self.pending_offers.swap_remove(index);
            if accepted {
                self.mark_accepted(offer.admit_until);
            }
        }
    }
}

struct Outbound {
    id: u64,
    player_id: u32,
    action: MediaAction,
    seek: Option<MediaSeek>,
    absolute_playback: bool,
    playback_current: bool,
    playback_uncertainty: PlaybackUncertainty,
    deadline: Instant,
    service_until: Instant,
    last_sent: Option<Instant>,
    retry_base: Duration,
    backoff: u32,
    offer: CommandOffer,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CommandOffer {
    Ready,
    InFlight,
    RefusedUntil(Instant),
}

enum ControlToken {
    Command { id: u64, first: bool },
    Ack(u64),
}

struct PendingOffer {
    token: ControlToken,
    offered_at: Instant,
    // A unique cell belongs to this exact offer, even after its work is retired.
    // 0 is still in the callback, 1 refused, and 2 accepted.
    result: Arc<AtomicU8>,
}

struct PendingReply {
    id: u64,
    player_id: u32,
    playback: Option<MediaPlayback>,
    first_offer_pending: bool,
    playback_uncertainty: PlaybackUncertainty,
    deadline: Instant,
}

impl Outbound {
    fn new(
        id: u64,
        player_id: u32,
        action: MediaAction,
        seek: Option<MediaSeek>,
        absolute_playback: bool,
        deadline: Instant,
    ) -> Self {
        Self {
            id,
            player_id,
            action,
            seek,
            absolute_playback,
            playback_current: true,
            playback_uncertainty: PlaybackUncertainty::default(),
            deadline,
            service_until: deadline,
            last_sent: None,
            retry_base: COMMAND_RETRY,
            backoff: 1,
            offer: CommandOffer::Ready,
        }
    }

    fn retry_at(&self) -> Instant {
        match self.offer {
            CommandOffer::InFlight => return self.service_until,
            CommandOffer::RefusedUntil(at) => return at,
            CommandOffer::Ready => {}
        }
        let Some(sent) = self.last_sent else { return self.deadline - COMMAND_TIMEOUT };
        let delay = if self.backoff == 1 {
            // Reserve a retry even when the RTT is long or the first send ran late.
            let remaining = self.service_until.saturating_duration_since(sent);
            self.retry_base.min(remaining - remaining / 2)
        } else {
            (self.retry_base * self.backoff).min(self.retry_base.max(Duration::from_secs(1)))
        };
        sent + delay
    }

    fn may_have_reached_peer(&self) -> bool {
        self.last_sent.is_some() || self.offer == CommandOffer::InFlight
    }

    fn playback_offer(&self) -> PlaybackOffer {
        PlaybackOffer { id: self.id, admit_until: self.deadline }
    }
}

struct Inbound {
    control: MediaControl,
    taken: bool,
    result: Option<MediaControlResult>,
    ack: AckDelivery,
}

// Preserve the terminal outcome without its provider action or seek arguments.
struct SavedResult {
    player_id: u32,
    result: MediaControlResult,
    ack: AckDelivery,
}

#[derive(Clone, Copy, Default)]
enum ControlClass {
    Command,
    #[default]
    FirstResult,
    ReplayResult,
}

impl ControlClass {
    fn next(self) -> Self {
        match self {
            Self::Command => Self::FirstResult,
            Self::FirstResult => Self::ReplayResult,
            Self::ReplayResult => Self::Command,
        }
    }
}

struct AckDelivery {
    remote_id: u64,
    token: u64,
    deadline: Instant,
    due: bool,
    retry_after: Option<Instant>,
    in_flight: bool,
    in_round: bool,
    retry_in_scope: bool,
    replay: bool,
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
        !self.taken && self.result.is_none() && now < self.ack.deadline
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
    fn signal_control_ready(&self, data: &mut MediaData) {
        data.observer.control_ready();
        self.control_ready.notify_one();
    }

    fn notify_ready(&self, data: &mut MediaData, before: [u64; MAX_INBOUND_CONTROLS], now: Instant) {
        let gained = data.claimable(now).any(|(_, r)| !before.contains(&r.control.request_id));
        if gained {
            self.signal_control_ready(data);
        }
    }

    fn expire_and_notify(&self, data: &mut MediaData, now: Instant) {
        if data.inbound.iter().any(|r| r.result.is_none() && now >= r.ack.deadline) {
            let before = data.ready_ids(now);
            data.expire_inbound(now);
            self.notify_ready(data, before, now);
        }
    }

    fn start_media_event_observer(&self) -> u64 {
        let mut data = self.data.lock().unwrap();
        let now = Instant::now();
        self.expire_and_notify(&mut data, now);
        let pending = MediaEvents {
            control_ready: data.connected && data.claimable(now).next().is_some(),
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
        for command in &mut data.outbound {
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
            data.inbound.clear();
            data.saved_results.clear();
            data.next_saved_expiry = None;
            data.highest_received_id = 0;
            for (_, watermark) in &mut data.player_watermarks {
                *watermark = 0;
            }
            data.dedup_epoch = epoch;
            data.peer_revision = data.peer_revision.wrapping_add(1);
        }
        for request in &mut data.inbound {
            request.expire();
        }
        // Retain admitted IDs across loss of the same epoch for deduplication.
        for (request, _) in data.ack_records_mut(true) {
            request.due = false;
            request.in_round = false;
            // A callback already running may return after a rebind. Its failure
            // must not rearm an unsolicited ACK for the new binding.
            request.retry_in_scope = false;
            request.retry_after = None;
        }
        data.next_control_class = ControlClass::default();
        data.last_ack_id = [0; 2];
        data.saved_ack_work = false;
        data.observer.pending.control_ready = false;
        data.observer.pending.media_changed = false;
        if !data.outbound.is_empty() || !data.waiting_for_ack.is_empty() {
            data.status = MediaActionStatus::Disconnected;
            data.observer.action_result();
        }
        data.outbound.clear();
        data.waiting_for_ack.clear();
        data.batch_failure = None;
        data.acknowledged.clear();
        data.playback_handoffs.clear();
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
        // A reappearing player starts above previously observed IDs. The wire
        // cannot date a never-observed packet from an earlier publication.
        data.player_watermarks.retain(|(id, _)| players.iter().any(|p| p.id == *id));
        let floor = data.highest_received_id;
        for player in &players {
            if !data.player_watermarks.iter().any(|(id, _)| *id == player.id) {
                data.player_watermarks.push((player.id, floor));
            }
        }
        data.local = players.into();
        let now = crate::return_probe::control_now();
        let before = data.ready_ids(now);
        data.reject_unavailable_control();
        self.notify_ready(&mut data, before, now);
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
        data.expire_commands(now);
        let snapshot = data.projected_media_for_control(now);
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
        let absolute_playback = matches!(action, MediaAction::Play | MediaAction::Pause);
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
        // Only a directly adjacent desired-state request can be superseded.
        // A toggle, relative command or different player is an ordering barrier.
        let tail = data.outbound.back();
        let replace = absolute_playback && tail.is_some_and(|old| {
            old.id == data.outgoing_id && old.absolute_playback && old.playback_current
                && old.player_id == player_id && now < old.deadline
        });
        if let Some(old) = tail.filter(|old| replace && old.action == action) {
            return if now < old.service_until
                && (old.offer == CommandOffer::InFlight || old.retry_at() < old.service_until) {
                Ok(())
            } else {
                Err(io::Error::new(io::ErrorKind::ResourceBusy,
                    "The previous media action is still awaiting its result"))
            };
        }
        let occupied = data.outbound.len() + data.waiting_for_ack.len();
        if !replace && occupied >= MAX_QUEUED_CONTROLS + 1 {
            return Err(io::Error::new(
                io::ErrorKind::ResourceBusy,
                "The media action queue is full",
            ));
        }
        data.outgoing_id = next_id(data.outgoing_id)?;
        let mut request = Outbound::new(data.outgoing_id, player_id, action, seek,
            absolute_playback, now + COMMAND_TIMEOUT);
        if let Some(handoff) = data.playback_handoffs.iter().find(|old| old.player_id == player_id) {
            request.playback_uncertainty.extend(&handoff.uncertainty, Some(now));
        }
        for old in &data.waiting_for_ack {
            if old.player_id == player_id && old.playback.is_some() {
                request.playback_uncertainty.extend(&old.playback_uncertainty, Some(now));
                request.playback_uncertainty.add_offer(
                    PlaybackOffer { id: old.id, admit_until: old.deadline },
                    old.first_offer_pending,
                );
            }
        }
        if replace {
            let old = data.outbound.back_mut().unwrap();
            old.playback_uncertainty.prune_admission(now);
            request.playback_uncertainty.merge(std::mem::take(&mut old.playback_uncertainty));
            if old.may_have_reached_peer() {
                request.playback_uncertainty.add_offer(old.playback_offer(), old.last_sent.is_none());
            }
            *old = request;
        } else {
            data.outbound.push_back(request);
        }
        data.share_command_time(player_id, now);
        data.status = MediaActionStatus::Pending;
        Ok(())
    }

    fn take(&self, now: Instant) -> Option<MediaControl> {
        self.take_excluding(now, &[])
    }

    fn take_excluding(&self, now: Instant, excluded: &[u32]) -> Option<MediaControl> {
        let mut data = self.data.lock().unwrap();
        self.expire_and_notify(&mut data, now);
        self.claim_control(&mut data, now, excluded)
    }

    fn claim_control(&self, data: &mut MediaData, now: Instant, excluded: &[u32]) -> Option<MediaControl> {
        let (slot, _) = data.claimable(now)
            .find(|(_, r)| !excluded.contains(&r.control.player_id))?;
        let request = &mut data.inbound[slot];
        request.taken = true;
        let control = request.control;
        // Platform observers consume one coalesced hint and claim one command.
        // A remaining player needs another turn, including a deferred readback.
        if data.claimable(now).next().is_some() {
            self.signal_control_ready(data);
        }
        Some(control)
    }

    fn wait_for_control(&self, timeout: Duration) -> Option<MediaControl> {
        let start = Instant::now();
        let mut data = self.data.lock().unwrap();
        loop {
            let now = Instant::now();
            self.expire_and_notify(&mut data, now);
            if !data.connected {
                return None;
            }
            if let Some(control) = self.claim_control(&mut data, now, &[]) {
                return Some(control);
            }
            let remaining = timeout.saturating_sub(now.saturating_duration_since(start));
            if remaining.is_zero() {
                return None;
            }
            let wait = data.inbound.iter().find(|r| r.result.is_none())
                .map_or(remaining, |r| remaining.min(r.ack.deadline.saturating_duration_since(now)));
            (data, _) = self.control_ready.wait_timeout(data, wait).unwrap();
        }
    }

    fn complete(&self, request_id: u64, result: MediaControlResult) -> bool {
        self.complete_at(request_id, result, crate::return_probe::control_now())
    }

    fn complete_at(&self, request_id: u64, result: MediaControlResult, now: Instant) -> bool {
        let mut data = self.data.lock().unwrap();
        let before = data.ready_ids(now);
        let Some(request) = data.inbound.iter_mut().find(|r| r.control.request_id == request_id) else {
            return false;
        };
        if !request.taken || request.result.is_some() {
            return false;
        }
        if now < request.ack.deadline {
            request.result = Some(result);
        } else {
            request.expire();
        }
        request.ack.due = true;
        self.notify_ready(&mut data, before, now);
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
                        observer.presentation_changed();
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
                    data.observer.presentation_changed();
                }
                wake
            }
            Kind::MediaCommand => {
                let before = data.ready_ids(now);
                data.expire_inbound(now);
                data.ingest_command(payload, now);
                self.notify_ready(&mut data, before, now);
                let wake = data.ack_records(data.saved_ack_work).any(|(ack, _)| ack.due);
                wake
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
        let (packet, control_token) = {
            let mut data = self.data.lock().unwrap();
            data.settle_pending_offers();
            self.prepare_transmission(&mut data, epoch, now, true)
        };
        if let Some(packet) = packet {
            let sent = send(packet.kind, &packet.body[..packet.len]);
            if let Some(token) = control_token {
                self.data.lock().unwrap().finish_control_offer(token, sent, now);
            }
        }
    }

    fn prepare_transmission(
        &self, data: &mut MediaData, epoch: [u8; 16], now: Instant, controls_fit: bool,
    ) -> (Option<Packet>, Option<ControlToken>) {
        if !data.connected || data.dedup_epoch != Some(epoch) { return (None, None); }
        self.expire_and_notify(data, now);
        data.expire_commands(now);
        data.prune_saved_results(now);
        // Decide capacity before selecting a control or advancing fairness.
        // A full callback set can still service independent snapshot work.
        if let Some((packet, token)) = controls_fit.then(|| data.next_control(now)).flatten() {
            return (Some(packet), Some(token));
        }
        let packet = data.snapshot_receipt(now)
            .map(|body| Packet::short(Kind::MediaSnapshotReceipt, body))
            .or_else(|| std::mem::take(&mut data.snapshots.advertise_state)
                .then(|| Packet::short(Kind::MediaStateCapability, [])))
            .or_else(|| data.snapshots.item_capability(now))
            .or_else(|| data.snapshot_part(now));
        (packet, None)
    }

    fn try_sender_data(&self) -> Option<MutexGuard<'_, MediaData>> {
        match self.data.try_lock() {
            Ok(data) => Some(data),
            Err(TryLockError::WouldBlock) => {
                #[cfg(test)]
                self.sender_contentions.fetch_add(1, Ordering::Release);
                None
            }
            Err(TryLockError::Poisoned(error)) => panic!("media state poisoned: {error}"),
        }
    }

    /// Ordinary outgoing service must not wait behind a platform media reader.
    /// Completion stays shared so another service owner can finish the exact
    /// offer after this sender stops, or after the same peer is rebound.
    pub(crate) fn try_transmit(
        &self,
        epoch: [u8; 16],
        now: Instant,
        mut send: impl FnMut(Kind, &[u8]) -> bool,
    ) {
        let (packet, result) = {
            let Some(mut data) = self.try_sender_data() else { return; };
            data.settle_pending_offers();
            let controls_fit = data.pending_offers.len() < MAX_PENDING_OFFERS;
            let (packet, token) = self.prepare_transmission(&mut data, epoch, now, controls_fit);
            let result = token.map(|token| {
                let result = Arc::new(AtomicU8::new(0));
                data.pending_offers.push(PendingOffer {
                    token, offered_at: now, result: Arc::clone(&result),
                });
                result
            });
            (packet, result)
        };
        if let Some(packet) = packet {
            let sent = send(packet.kind, &packet.body[..packet.len]);
            if let Some(result) = result {
                result.store(if sent { 2 } else { 1 }, Ordering::Release);
                if let Some(mut data) = self.try_sender_data() {
                    data.settle_pending_offers();
                }
            }
        }
    }

    pub(crate) fn try_transmit_artwork(
        &self, epoch: [u8; 16], now: Instant, mut send: impl FnMut(Kind, &[u8]) -> bool,
    ) {
        let Some(mut data) = self.try_sender_data() else { return; };
        data.settle_pending_offers();
        if !data.connected || data.dedup_epoch != Some(epoch) { return; }
        data.artwork.transmit(now, |p| send(p.kind, &p.body[..p.len]));
    }

    pub(crate) fn sender_wait_time(&self, now: Instant) -> Duration {
        let Some(mut data) = self.try_sender_data() else { return MEDIA_CONTENTION_RECHECK; };
        data.settle_pending_offers();
        let artwork = data.artwork.deadline(now)
            .map_or(MEDIA_IDLE_WAIT, |due| due.saturating_duration_since(now));
        if data.pending_offers.len() == MAX_PENDING_OFFERS {
            // An immediately due control cannot be selected until a callback
            // returns. Do not turn that state into a zero-duration busy loop.
            return artwork.min(MEDIA_CONTENTION_RECHECK).max(Duration::from_millis(1));
        }
        let wait = data.wait_time(now).min(artwork);
        if data.pending_offers.is_empty() { wait } else { wait.min(MEDIA_CONTENTION_RECHECK) }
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
    fn finish_control_offer(&mut self, token: ControlToken, sent: bool, now: Instant) {
        match token {
            ControlToken::Command { id, first } => self.finish_command_offer(id, first, sent, now),
            ControlToken::Ack(token) => {
                if let Some((request, _)) = self.ack_records_mut(true)
                    .find(|(r, _)| r.token == token && r.in_flight)
                {
                    request.in_flight = false;
                    if sent && request.retry_in_scope {
                        request.replay = true;
                    } else if !sent && request.retry_in_scope && now < request.deadline {
                        request.due = true;
                        request.retry_after = Some((now + COMMAND_RETRY).min(request.deadline));
                    }
                };
                if self.saved_ack_work {
                    self.saved_ack_work = self.saved_results.iter().any(|r| r.ack.due || r.ack.in_flight);
                }
            }
        }
    }

    fn settle_pending_offers(&mut self) {
        let mut index = 0;
        while index < self.pending_offers.len() {
            let result = self.pending_offers[index].result.load(Ordering::Acquire);
            if result == 0 { index += 1; continue; }
            let offer = self.pending_offers.remove(index);
            // Existing IDs never reset or wrap. Across a rebind an absent
            // command is ignored, while an exact surviving ACK loses only its
            // in-flight claim when its old retry authority has been withdrawn.
            self.finish_control_offer(offer.token, result == 2, offer.offered_at);
        }
    }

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
        for (_, outbound) in self.active_commands() {
            deadline = deadline.min(outbound.service_until).min(outbound.retry_at());
        }
        for request in &self.waiting_for_ack {
            deadline = deadline.min(request.deadline);
        }
        for (inbound, result) in self.ack_records(self.saved_ack_work) {
            if inbound.due && !inbound.in_flight {
                deadline = deadline.min(inbound.retry_after.unwrap_or(now));
            }
            if result.is_none() {
                deadline = deadline.min(inbound.deadline);
            }
        }
        deadline.saturating_duration_since(now)
    }
}

impl MediaData {
    fn projected_media(&self, now: Instant) -> MediaSnapshot {
        let mut snapshot = self.projected_media_for_control(now);
        for (player, raw) in snapshot.players.iter_mut().zip(&self.remote.players) {
            // An optimistic command does not make the provider observable again.
            if raw.playback == MediaPlayback::Unknown {
                player.playback = MediaPlayback::Unknown;
            }
        }
        snapshot
    }

    fn projected_media_for_control(&self, now: Instant) -> MediaSnapshot {
        // Preserve pending toggle intent independently of displayed provider state.
        let mut snapshot = self.remote.clone();
        for confirmation in &self.acknowledged {
            if confirmation.active(now) {
                set_playback(
                    &mut snapshot.players,
                    confirmation.player_id,
                    confirmation.playback,
                );
            }
        }
        for old in &self.waiting_for_ack {
            if let Some(playback) = old.playback.filter(|_| now < old.deadline) {
                set_playback(&mut snapshot.players, old.player_id, playback);
            }
        }
        let actions = self
            .outbound
            .iter()
            .filter(|request| now < request.deadline && request.playback_current);
        for request in actions {
            if let Some(playback) = target_playback(request.action) {
                set_playback(&mut snapshot.players, request.player_id, playback);
            }
        }
        snapshot
    }

    fn claimable(&self, now: Instant) -> impl Iterator<Item = (usize, &Inbound)> {
        self.inbound.iter().enumerate().filter(move |(index, request)| {
            self.connected && request.ready(now) && !self.inbound.iter().take(*index).any(|older| {
                older.control.player_id == request.control.player_id && older.result.is_none()
            })
        })
    }

    fn ready_ids(&self, now: Instant) -> [u64; MAX_INBOUND_CONTROLS] {
        let mut ids = [0; MAX_INBOUND_CONTROLS];
        for (id, (_, request)) in ids.iter_mut().zip(self.claimable(now)) {
            *id = request.control.request_id;
        }
        ids
    }

    fn expire_inbound(&mut self, now: Instant) {
        for request in &mut self.inbound {
            if request.result.is_none() && now >= request.ack.deadline {
                request.expire();
                request.ack.due = true;
            }
        }
    }

    fn active_commands(&self) -> impl Iterator<Item = (usize, &Outbound)> {
        self.outbound.iter().enumerate().filter(move |(index, request)| {
            !self.outbound.iter().take(*index).any(|older| older.player_id == request.player_id)
        })
    }

    fn share_command_time(&mut self, player_id: u32, now: Instant) {
        let mut lane = self.outbound.iter_mut().filter(|r| r.player_id == player_id);
        if let Some(active) = lane.next() {
            let turns = 1 + lane.count() as u32;
            let remaining = active.deadline.saturating_duration_since(now);
            active.service_until = active.service_until.min(now + remaining / turns);
        }
    }

    fn record_result(&mut self, status: MediaActionStatus) {
        if status != MediaActionStatus::Applied {
            self.batch_failure.get_or_insert(status);
        }
        if self.outbound.is_empty() && self.waiting_for_ack.is_empty() {
            self.status = self.batch_failure.take().unwrap_or(status);
            self.observer.action_result();
        }
    }

    fn expire_old_replies(&mut self, now: Instant) {
        let previous = self.waiting_for_ack.len();
        self.waiting_for_ack.retain(|request| now < request.deadline);
        if self.waiting_for_ack.len() != previous {
            self.record_result(MediaActionStatus::TimedOut);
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
        let present = |id| players.iter().any(|player| player.id == id);
        self.playback_handoffs.retain(|handoff| present(handoff.player_id));
        for command in &mut self.outbound {
            if !present(command.player_id) {
                command.playback_current = false;
                command.playback_uncertainty = PlaybackUncertainty::default();
            }
        }
        for reply in &mut self.waiting_for_ack {
            if !present(reply.player_id) {
                reply.playback = None;
                reply.playback_uncertainty = PlaybackUncertainty::default();
            }
        }
        self.acknowledged.retain_mut(|confirmation| {
            let Some(player) = players
                .iter()
                .find(|player| player.id == confirmation.player_id)
            else {
                return false;
            };
            // A first offer can still be refused. Track the ordinary confirmation
            // in parallel so a refusal can release an already observed transition.
            if confirmation.next_playback == player.playback
                && confirmation.remaining_transitions != 0
            {
                confirmation.remaining_transitions -= 1;
                confirmation.next_playback = if player.playback == MediaPlayback::Playing {
                    MediaPlayback::Paused
                } else {
                    MediaPlayback::Playing
                };
            }
            confirmation.active(now)
        });
        self.observer
            .snapshot_replaced(&self.remote.players, &players);
        self.remote = MediaSnapshot {
            supported: true,
            players,
        };
    }

    fn reject_unavailable_control(&mut self) {
        for request in self.inbound.iter_mut().filter(|r| !r.taken && r.result.is_none()) {
            if !supports(&self.local, request.control.player_id, request.control.action, request.control.seek) {
                request.result = Some(MediaControlResult::Unavailable);
                request.ack.due = true;
            }
        }
    }

    fn retire_command(&mut self, index: usize, now: Instant) {
        let active = self.outbound.remove(index).unwrap();
        let may_have_reached_peer = active.may_have_reached_peer();
        let playback = target_playback(active.action).filter(|_| active.playback_current);
        let first_offer_pending = active.last_sent.is_none();
        self.handoff_playback(active.id, active.player_id, &active.playback_uncertainty, now);
        if may_have_reached_peer && playback.is_some() {
            for pending in &mut self.outbound {
                if pending.player_id == active.player_id && pending.playback_current {
                    // This lane was already queued when the previous command
                    // yielded. Its own command window still permits completion.
                    pending.playback_uncertainty.add_offer(active.playback_offer(), first_offer_pending);
                }
            }
        }
        if now < active.deadline && may_have_reached_peer {
            // Yield the wire to the next ID. A reply already in flight still
            // resolves this request until its original deadline.
            self.waiting_for_ack.push(PendingReply {
                id: active.id,
                player_id: active.player_id,
                playback,
                first_offer_pending,
                playback_uncertainty: active.playback_uncertainty,
                deadline: active.deadline,
            });
        } else {
            self.record_result(MediaActionStatus::TimedOut);
        }
        self.share_command_time(active.player_id, now);
    }

    fn handoff_playback(
        &mut self,
        id: u64,
        player_id: u32,
        uncertainty: &PlaybackUncertainty,
        now: Instant,
    ) {
        if !uncertainty.is_uncertain() {
            return;
        }
        for request in &mut self.outbound {
            if request.id > id && request.player_id == player_id && request.playback_current {
                request.playback_uncertainty.extend(uncertainty, Some(request.deadline - COMMAND_TIMEOUT));
            }
        }
        if !uncertainty.allows_admission(now) {
            return;
        }
        // At most one handoff per published player. Each inherited cutoff
        // belongs to its original command and is never renewed by a handoff.
        if let Some(handoff) = self.playback_handoffs.iter_mut().find(|item| item.player_id == player_id) {
            handoff.uncertainty.prune_admission(now);
            handoff.uncertainty.extend(uncertainty, Some(now));
            handoff.through_id = handoff.through_id.max(id);
        } else {
            let mut handoff = PlaybackHandoff {
                player_id,
                through_id: id,
                uncertainty: PlaybackUncertainty::default(),
            };
            handoff.uncertainty.extend(uncertainty, Some(now));
            self.playback_handoffs.push(handoff);
        }
    }

    fn expire_commands(&mut self, now: Instant) {
        self.expire_old_replies(now);
        loop {
            let expired = self.active_commands()
                .find(|(_, r)| now >= r.service_until).map(|(index, _)| index);
            let Some(index) = expired else { break };
            self.retire_command(index, now);
        }
    }

    fn next_control(&mut self, now: Instant) -> Option<(Packet, ControlToken)> {
        let mut class = self.next_control_class;
        for _ in 0..3 {
            let selected = match class {
                ControlClass::Command => self.next_command(now),
                ControlClass::FirstResult | ControlClass::ReplayResult => {
                    self.next_ack(now, matches!(class, ControlClass::ReplayResult))
                        .map(|(body, token)| (Packet::short(Kind::MediaAck, body), ControlToken::Ack(token)))
                }
            };
            if selected.is_some() {
                // Spend one class opportunity for an offered datagram, even if
                // the transport later refuses it. Empty classes consume no turn.
                self.next_control_class = class.next();
                return selected;
            }
            class = class.next();
        }
        None
    }

    fn next_command(&mut self, now: Instant) -> Option<(Packet, ControlToken)> {
        // Choose the oldest due send across players. Newly admitted commands
        // cannot starve a retry, and a pending ACK cannot delay another player.
        let (index, _) = self.active_commands()
            .filter(|(_, r)| now >= r.retry_at())
            .min_by_key(|(_, r)| (r.retry_at(), r.id))?;
        let pacing = self.pacing(now);
        let command = &mut self.outbound[index];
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
        let first = command.last_sent.is_none();
        if first {
            command.retry_base = pacing.command;
        }
        command.offer = CommandOffer::InFlight;
        Some((packet, ControlToken::Command { id: command.id, first }))
    }

    fn finish_command_offer(&mut self, id: u64, first: bool, sent: bool, now: Instant) {
        if let Some(command) = self.outbound.iter_mut().find(|r| r.id == id) {
            if sent {
                if !first {
                    command.backoff = (command.backoff * 2).min(64);
                }
                command.last_sent = Some(now);
                command.offer = CommandOffer::Ready;
            } else {
                let delay = command.retry_base.min(COMMAND_RETRY);
                command.offer = CommandOffer::RefusedUntil((now + delay).min(command.service_until));
            }
        } else if first && !sent {
            // Its lane may have yielded while the first offer was in flight.
            // Once refused, that offer cannot produce a reply.
            if let Some(index) = self.waiting_for_ack.iter().position(|r| r.id == id) {
                self.waiting_for_ack.remove(index);
                self.record_result(MediaActionStatus::TimedOut);
            }
        }
        if first {
            self.resolve_playback_offer(id, sent, now);
        }
    }

    fn resolve_playback_offer(&mut self, id: u64, accepted: bool, now: Instant) {
        for command in &mut self.outbound {
            command.playback_uncertainty.resolve_offer(id, accepted);
        }
        for reply in &mut self.waiting_for_ack {
            if reply.id == id && accepted {
                reply.first_offer_pending = false;
            }
            reply.playback_uncertainty.resolve_offer(id, accepted);
        }
        self.playback_handoffs.retain_mut(|handoff| {
            handoff.uncertainty.resolve_offer(id, accepted);
            handoff.uncertainty.prune_admission(now);
            handoff.uncertainty.is_uncertain()
        });
        let mut released = false;
        self.acknowledged.retain_mut(|confirmation| {
            let was_active = confirmation.active(now);
            confirmation.uncertainty.resolve_offer(id, accepted);
            let active = confirmation.active(now);
            released |= was_active && !active;
            active
        });
        if released {
            self.observer.presentation_changed();
        }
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
        self.prune_saved_results(now);
        self.inbound.retain(|r| now < r.ack.deadline || r.result.is_none() || r.ack.due || r.ack.in_flight);
        if let Some(previous) = self.inbound.iter_mut().find(|r| r.ack.remote_id == remote_id) {
            previous.ack.due = previous.result.is_some();
            return;
        }
        if let Some(saved) = self.saved_results.iter_mut().find(|r| r.ack.remote_id == remote_id) {
            saved.ack.due = true;
            self.saved_ack_work = true;
            return;
        }
        let watermark = self.player_watermarks.iter().find(|(id, _)| *id == player_id)
            .map_or(self.highest_received_id, |(_, watermark)| *watermark);
        if remote_id <= watermark {
            return;
        }
        let Ok(request_id) = next_id(self.local_control_id) else {
            return;
        };
        // Keep every admitted result available for its original receiver window.
        // A refused request may retry without advancing its player watermark.
        let total = self.inbound.len() + self.saved_results.len();
        let for_player = self.inbound.iter().filter(|r| r.control.player_id == player_id).count()
            + self.saved_results.iter().filter(|r| r.player_id == player_id).count();
        if total >= MAX_RECEIPTS || for_player >= MAX_RECEIPTS_PER_PLAYER {
            return;
        }
        if self.inbound.len() == MAX_INBOUND_CONTROLS {
            let Some(at) = self.inbound.iter()
                .position(|r| r.result.is_some() && !r.ack.due && !r.ack.in_flight) else {
                return;
            };
            let old = self.inbound.remove(at).unwrap();
            if now < old.ack.deadline {
                let expiry = old.ack.deadline;
                self.next_saved_expiry = Some(self.next_saved_expiry.map_or(expiry, |at| at.min(expiry)));
                self.saved_results.push(SavedResult {
                    player_id: old.control.player_id,
                    result: old.result.unwrap(),
                    ack: old.ack,
                });
            }
        }
        self.highest_received_id = self.highest_received_id.max(remote_id);
        if let Some((_, watermark)) = self.player_watermarks.iter_mut().find(|(id, _)| *id == player_id) {
            *watermark = remote_id;
        }
        self.local_control_id = request_id;
        let result = (!supports(&self.local, player_id, action, seek))
            .then_some(MediaControlResult::Unavailable);
        self.inbound.push_back(Inbound {
            control: MediaControl {
                request_id,
                player_id,
                action,
                seek,
            },
            taken: false,
            result,
            ack: AckDelivery {
                remote_id,
                token: request_id,
                deadline: now + COMMAND_TIMEOUT,
                due: result.is_some(),
                retry_after: None,
                in_flight: false,
                in_round: false,
                retry_in_scope: false,
                replay: false,
            },
        });
    }

    fn prune_saved_results(&mut self, now: Instant) {
        if self.next_saved_expiry.is_some_and(|at| now >= at) {
            self.saved_results.retain(|r| now < r.ack.deadline || r.ack.due || r.ack.in_flight);
            self.next_saved_expiry = self.saved_results.iter()
                .map(|r| r.ack.deadline).min();
        }
    }

    fn ack_records(&self, include_saved: bool) -> impl Iterator<Item = (&AckDelivery, Option<MediaControlResult>)> {
        let saved = if include_saved { self.saved_results.len() } else { 0 };
        self.inbound.iter().map(|r| (&r.ack, r.result))
            .chain(self.saved_results[..saved].iter().map(|r| (&r.ack, Some(r.result))))
    }

    fn ack_records_mut(&mut self, include_saved: bool) -> impl Iterator<Item = (&mut AckDelivery, Option<MediaControlResult>)> {
        let saved = if include_saved { self.saved_results.len() } else { 0 };
        self.inbound.iter_mut().map(|r| (&mut r.ack, r.result))
            .chain(self.saved_results[..saved].iter_mut().map(|r| (&mut r.ack, Some(r.result))))
    }

    fn next_ack(&mut self, now: Instant, replay: bool) -> Option<([u8; ACK_BYTES], u64)> {
        let ready = |r: &AckDelivery| {
            r.replay == replay && r.due && !r.in_flight && r.retry_after.is_none_or(|at| now >= at)
        };
        let saved = self.saved_ack_work;
        if !self.ack_records(saved).any(|(r, _)| ready(r)) {
            return None;
        }
        // Freeze each round. New results and duplicate-triggered ACKs cannot
        // overtake members of an existing round indefinitely.
        if !self.ack_records(saved).any(|(r, _)| r.in_round && ready(r)) {
            for (r, _) in self.ack_records_mut(saved).filter(|(r, _)| r.replay == replay) {
                r.in_round = ready(r);
            }
        }
        let cursor = usize::from(replay);
        let last = self.last_ack_id[cursor];
        let (request, result) = self.ack_records_mut(saved).filter(|(r, _)| r.in_round && ready(r))
            .min_by_key(|(r, _)| (r.remote_id <= last, r.remote_id))?;
        let result = result?;
        request.in_round = false;
        request.due = false;
        request.in_flight = true;
        request.retry_in_scope = true;
        request.retry_after = None;
        let mut buffer = [0; ACK_BYTES];
        buffer[..8].copy_from_slice(&request.remote_id.to_le_bytes());
        buffer[8] = result as u8;
        let token = request.token;
        let remote_id = request.remote_id;
        self.last_ack_id[cursor] = remote_id;
        Some((buffer, token))
    }

    fn ingest_ack(&mut self, payload: &[u8], now: Instant) {
        let Ok(payload) = <&[u8; ACK_BYTES]>::try_from(payload) else {
            return;
        };
        let Some(result) = MediaControlResult::from_wire(payload[8]) else {
            return;
        };
        let id = u64::from_le_bytes(payload[..8].try_into().unwrap());
        self.expire_old_replies(now);
        // An ACK proves that its offer reached the peer, even when that offer
        // was superseded before the local callback could report its result.
        self.resolve_playback_offer(id, true, now);
        if let Some(index) = self.waiting_for_ack.iter().position(|old| old.id == id) {
            let old = self.waiting_for_ack.remove(index);
            if let Some(playback) = old.playback.filter(|_| result == MediaControlResult::Applied) {
                self.acknowledge_playback(old.id, old.player_id, playback, old.playback_uncertainty, now);
            }
            self.record_result(result.into());
            return;
        }
        let Some(index) = self.outbound.iter().position(|r| r.id == id && r.may_have_reached_peer()) else {
            return;
        };
        if now >= self.outbound[index].deadline {
            self.retire_command(index, now);
            self.resolve_playback_offer(id, true, now);
            return;
        }
        let request = self.outbound.remove(index).unwrap();
        if let Some(playback) = target_playback(request.action)
            .filter(|_| request.playback_current && result == MediaControlResult::Applied)
        {
            self.acknowledge_playback(id, request.player_id, playback, request.playback_uncertainty, now);
        } else {
            self.handoff_playback(id, request.player_id, &request.playback_uncertainty, now);
        }
        self.share_command_time(request.player_id, now);
        self.record_result(result.into());
    }

    fn acknowledge_playback(&mut self, id: u64, player_id: u32, playback: MediaPlayback,
        uncertainty: PlaybackUncertainty, now: Instant) {
        for old in &mut self.waiting_for_ack {
            if old.id < id && old.player_id == player_id {
                old.playback = None;
                old.playback_uncertainty = PlaybackUncertainty::default();
            }
        }
        self.playback_handoffs.retain(|handoff| handoff.player_id != player_id || id < handoff.through_id);
        self.confirm_playback(player_id, playback, uncertainty, now);
    }

    fn confirm_playback(
        &mut self,
        player_id: u32,
        playback: MediaPlayback,
        uncertainty: PlaybackUncertainty,
        now: Instant,
    ) {
        self.acknowledged
            .retain(|confirmation| confirmation.active(now));
        let expires = now + CONFIRMATION_GRACE;
        let needs_confirmation = self
            .remote
            .players
            .iter()
            .any(|player| player.id == player_id && player.playback != playback);
        if let Some(confirmation) = self
            .acknowledged
            .iter_mut()
            .find(|item| item.player_id == player_id)
        {
            // Playback transitions alternate between Playing and Paused. Keep their order so an
            // earlier matching snapshot cannot confirm the latest reversal. If intermediate
            // states are coalesced, the ordinary grace period still bounds the projection.
            if confirmation.remaining_transitions == 0 {
                confirmation.remaining_transitions = u32::from(needs_confirmation);
                confirmation.next_playback = playback;
            } else if confirmation.playback != playback {
                confirmation.remaining_transitions =
                    confirmation.remaining_transitions.saturating_add(1);
            }
            confirmation.playback = playback;
            confirmation.uncertainty.merge(uncertainty);
            confirmation.expires = expires;
        } else if needs_confirmation || uncertainty.is_uncertain() {
            // An earlier admitted send can reorder snapshots even if the
            // current snapshot already agrees with the latest ACK.
            self.acknowledged.push(PlaybackConfirmation {
                player_id,
                playback,
                expires,
                next_playback: playback,
                remaining_transitions: u32::from(needs_confirmation),
                uncertainty,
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
                (data.outgoing_id, data.outbound.len(), data.waiting_for_ack.len(), data.status)
            };
            let error = receiver.request_control_for_revision(
                Some(old_revision), 7, action, seek, Instant::now(),
            ).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
            let after = {
                let data = receiver.data.lock().unwrap();
                (data.outgoing_id, data.outbound.len(), data.waiting_for_ack.len(), data.status)
            };
            assert_eq!(before, after);
            receiver.request_control_for_revision(
                Some(current_revision), 7, action, seek, Instant::now(),
            ).unwrap();
            assert_eq!(receiver.data.lock().unwrap().outbound.len(), 1);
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
        let acknowledged = now + Duration::from_millis(10);
        for (kind, payload) in frames(&peer, acknowledged) {
            local.receive_at(kind, &payload, acknowledged);
        }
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
            .claimable(Instant::now()).next().is_some());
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
        media.confirm_playback(42, MediaPlayback::Playing, PlaybackUncertainty::default(), now);
        assert!(media.acknowledged.is_empty());
        media.confirm_playback(42, MediaPlayback::Paused, PlaybackUncertainty::default(), now);
        media.confirm_playback(42, MediaPlayback::Playing, PlaybackUncertainty::default(), now);
        media.confirm_playback(42, MediaPlayback::Playing, PlaybackUncertainty::default(), now);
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
    fn long_rtt_allows_one_retry_before_expiry_even_after_a_late_first_turn() {
        for first_delay in [Duration::ZERO, Duration::from_secs(2)] {
            let sender = MediaState::default();
            let host = MediaState::default();
            sender.bind_peer(Some([1; 16]));
            host.bind_peer(Some([2; 16]));
            host.publish(vec![player(42, "A")]).unwrap();
            transfer(&host, &sender);
            let probe = Instant::now();
            let rtt = Duration::from_millis(1496);
            let admitted = probe + rtt;
            sender.request(42, MediaAction::SeekForward, admitted).unwrap();
            let first = admitted + first_delay;
            sender.observe_link(first - rtt, first, None);
            let [(kind, bytes)] = frames(&sender, first).try_into().unwrap();
            assert_eq!(kind, Kind::MediaCommand);
            host.receive_at(kind, &bytes, first);
            let action = host.take(first).unwrap();
            assert_eq!(action.action, MediaAction::SeekForward);
            assert!(host.complete(action.request_id, MediaControlResult::Applied));
            let [(ack, _)] = frames(&host, first).try_into().unwrap();
            assert_eq!(ack, Kind::MediaAck); // This reply is lost.

            let retry = first + (COMMAND_TIMEOUT - first_delay) / 2;
            assert!(!frames(&sender, retry - Duration::from_millis(1))
                .iter().any(|(kind, _)| *kind == Kind::MediaCommand));
            let [(again, copy)] = frames(&sender, retry).try_into().unwrap();
            assert_eq!((again, &copy), (kind, &bytes));
            host.receive_at(again, &copy, retry);
            assert!(host.take(retry).is_none());
            let [(ack, result)] = frames(&host, retry).try_into().unwrap();
            assert_eq!(ack, Kind::MediaAck);
            sender.receive_at(ack, &result, retry);
            assert_eq!(sender.data.lock().unwrap().status, MediaActionStatus::Applied);
        }
    }

    #[test]
    fn ordered_toggles_share_time_and_account_for_each_reply_until_original_expiry() {
        for delayed_reply in [false, true] {
            let sender = MediaState::default();
            let host = MediaState::default();
            sender.bind_peer(Some([1; 16]));
            host.bind_peer(Some([2; 16]));
            host.publish(vec![player(42, "A")]).unwrap();
            transfer(&host, &sender);
            let now = Instant::now();
            sender.request(42, MediaAction::PlayPause, now).unwrap();
            sender.request(42, MediaAction::PlayPause, now).unwrap();
            let [(kind, pause)] = frames(&sender, now).try_into().unwrap();
            assert_eq!(kind, Kind::MediaCommand);
            host.receive_at(kind, &pause, now);
            let action = host.take(now).unwrap();
            assert_eq!(action.action, MediaAction::Pause);
            assert!(host.complete(action.request_id, MediaControlResult::Applied));
            let [(ack, old_result)] = frames(&host, now).try_into().unwrap();
            assert_eq!(ack, Kind::MediaAck);

            let promoted = now + COMMAND_TIMEOUT / 2;
            let [(kind, play)] = frames(&sender, promoted).try_into().unwrap();
            assert_eq!(kind, Kind::MediaCommand);
            assert_ne!(&pause[..8], &play[..8]);
            assert_eq!(sender.data.lock().unwrap().status, MediaActionStatus::Pending);
            // The first Play is lost. Its retransmission keeps the original request ID.
            let retry = promoted + COMMAND_RETRY;
            let [(again, copy)] = frames(&sender, retry).try_into().unwrap();
            assert_eq!((again, &copy), (kind, &play));
            host.receive_at(again, &copy, retry);
            host.receive_at(kind, &pause, retry);
            let action = host.take(retry).unwrap();
            assert_eq!(action.action, MediaAction::Play);
            assert!(host.take(retry).is_none());
            assert!(host.complete(action.request_id, MediaControlResult::Applied));
            // Hold the duplicate Pause acknowledgement until the following Next.
            let [(replay_kind, pause_replay)] = frames(&host, retry).try_into().unwrap();
            assert_eq!((replay_kind, &pause_replay), (Kind::MediaAck, &old_result));
            let [(ack, result)] = frames(&host, retry).try_into().unwrap();
            assert_eq!((ack, &result[..8]), (Kind::MediaAck, &play[..8]));
            let applied = retry + Duration::from_millis(55);
            sender.receive_at(ack, &result, applied);
            let mut paused = player(42, "A");
            paused.playback = MediaPlayback::Paused;
            {
                let mut data = sender.data.lock().unwrap();
                data.replace_snapshot(vec![paused]);
                assert_eq!(data.status, MediaActionStatus::Pending);
                assert_eq!(data.projected_media(applied).players[0].playback, MediaPlayback::Playing);
            }
            let settled = if delayed_reply {
                let at = applied + Duration::from_millis(10);
                sender.receive_at(ack, &old_result, at);
                assert_eq!(sender.data.lock().unwrap().status, MediaActionStatus::Applied);
                at
            } else {
                let at = now + COMMAND_TIMEOUT;
                frames(&sender, at);
                sender.receive_at(ack, &old_result, at);
                assert_eq!(sender.data.lock().unwrap().status, MediaActionStatus::TimedOut);
                at
            };
            sender.request(42, MediaAction::Next, settled).unwrap();
            let [(kind, command)] = frames(&sender, settled).try_into().unwrap();
            assert_eq!(kind, Kind::MediaCommand);
            assert_ne!(&command[..8], &play[..8]);
            host.receive_at(kind, &command, settled);
            let next = host.take(settled).unwrap();
            assert_eq!(next.action, MediaAction::Next);
            assert!(host.complete_at(next.request_id, MediaControlResult::Applied, settled));
            sender.receive_at(replay_kind, &pause_replay, settled);
            assert_eq!(sender.data.lock().unwrap().status, MediaActionStatus::Pending);
            let [(ack, result)] = frames(&host, settled).try_into().unwrap();
            assert_eq!((ack, &result[..8]), (Kind::MediaAck, &command[..8]));
            sender.receive_at(ack, &result, settled);
            assert_eq!(sender.data.lock().unwrap().status, MediaActionStatus::Applied);
        }
    }

    #[test]
    fn expired_queued_seek_is_never_revived_by_a_late_worker() {
        let sender = MediaState::default();
        sender.bind_peer(Some([1; 16]));
        sender.data.lock().unwrap().replace_snapshot(vec![player(42, "A")]);
        let now = Instant::now();
        sender.request(42, MediaAction::Pause, now).unwrap();
        sender.request(42, MediaAction::SeekForward, now).unwrap();
        assert!(frames(&sender, now).iter().any(|(kind, _)| *kind == Kind::MediaCommand));
        let late = now + COMMAND_TIMEOUT;
        assert!(!frames(&sender, late).iter().any(|(kind, _)| *kind == Kind::MediaCommand));
        let data = sender.data.lock().unwrap();
        assert!(data.outbound.is_empty());
        assert_eq!(data.status, MediaActionStatus::TimedOut);
    }

    #[test]
    fn fresh_absolute_play_supersedes_pause_and_fences_reordered_commands_and_replies() {
        for pause_taken in [false, true] {
            let sender = MediaState::default();
            let host = MediaState::default();
            sender.bind_peer(Some([1; 16]));
            host.bind_peer(Some([2; 16]));
            host.publish(vec![player(42, "A")]).unwrap();
            transfer(&host, &sender);
            let now = Instant::now();
            sender.request(42, MediaAction::Pause, now).unwrap();
            let [(kind, pause)] = frames(&sender, now).try_into().unwrap();
            let old = if pause_taken {
                host.receive_at(kind, &pause, now);
                Some(host.take(now).unwrap())
            } else { None };
            let press = now + Duration::from_millis(10);
            sender.request(42, MediaAction::Play, press).unwrap();
            let [(play_kind, play)] = frames(&sender, press).try_into().unwrap();
            assert_eq!(play_kind, Kind::MediaCommand);
            assert_eq!(play[12], MediaAction::Play as u8);
            assert!(u64::from_le_bytes(play[..8].try_into().unwrap())
                > u64::from_le_bytes(pause[..8].try_into().unwrap()));
            let id = sender.data.lock().unwrap().outgoing_id;
            sender.request(42, MediaAction::Play, press).unwrap();
            assert_eq!(sender.data.lock().unwrap().outgoing_id, id);
            host.receive_at(play_kind, &play, press);
            host.receive_at(kind, &pause, press);
            if let Some(old) = old {
                assert!(host.take(press).is_none());
                assert!(host.complete_at(old.request_id, MediaControlResult::Applied, press));
                let [(ack, old_result)] = frames(&host, press).try_into().unwrap();
                assert_eq!((ack, &old_result[..8]), (Kind::MediaAck, &pause[..8]));
                sender.receive_at(ack, &old_result, press);
            }
            let current = host.take(press).unwrap();
            assert_eq!(current.action, MediaAction::Play);
            assert!(host.complete(current.request_id, MediaControlResult::Applied));
            let [(ack, result)] = frames(&host, press).try_into().unwrap();
            let mut stale = result.clone();
            stale[..8].copy_from_slice(&pause[..8]);
            sender.receive_at(ack, &stale, press);
            assert_eq!(sender.data.lock().unwrap().status, MediaActionStatus::Pending);
            sender.receive_at(ack, &result, press);
            let mut row = player(42, "A");
            row.playback = MediaPlayback::Paused;
            let mut data = sender.data.lock().unwrap();
            data.replace_snapshot(vec![row]);
            assert_eq!(data.status, MediaActionStatus::Applied);
            assert_eq!(data.projected_media(press).players[0].playback, MediaPlayback::Playing);
            assert_eq!(data.projected_media(press + CONFIRMATION_GRACE).players[0].playback,
                MediaPlayback::Paused);
        }
    }

    #[test]
    fn pending_pause_stays_with_its_player_before_and_after_a_delayed_ack() {
        let sender = MediaState::default();
        sender.bind_peer(Some([1; 16]));
        let rows = vec![player(1, "A"), player(2, "B")];
        sender.data.lock().unwrap().replace_snapshot(rows.clone());
        let now = Instant::now();
        sender.request(1, MediaAction::Pause, now).unwrap();
        sender.request(2, MediaAction::Next, now).unwrap();
        let [(kind, pause)] = frames(&sender, now).try_into().unwrap();
        assert_eq!(kind, Kind::MediaCommand);
        let yielded = now + COMMAND_TIMEOUT / 2;
        let [(kind, next)] = frames(&sender, yielded).try_into().unwrap();
        assert_eq!(kind, Kind::MediaCommand);
        assert_eq!(next[12], MediaAction::Next as u8);
        {
            let mut data = sender.data.lock().unwrap();
            data.replace_snapshot(rows.clone());
            assert_eq!(data.projected_media(yielded).players[0].playback, MediaPlayback::Paused);
        }
        let mut ack = [MediaControlResult::Applied as u8; ACK_BYTES];
        ack[..8].copy_from_slice(&pause[..8]);
        sender.receive_at(Kind::MediaAck, &ack, yielded);
        let at = yielded + Duration::from_millis(5);
        sender.data.lock().unwrap().replace_snapshot(rows);
        sender.request(1, MediaAction::PlayPause, at).unwrap();
        ack[..8].copy_from_slice(&next[..8]);
        sender.receive_at(Kind::MediaAck, &ack, at);
        let [(kind, play)] = frames(&sender, at).try_into().unwrap();
        assert_eq!((kind, play[12]), (Kind::MediaCommand, MediaAction::Play as u8));
    }

    #[test]
    fn late_pause_ack_retires_before_the_worker_and_keeps_successor_confirmation() {
        let sender = MediaState::default();
        sender.bind_peer(Some([1; 16]));
        sender.data.lock().unwrap().replace_snapshot(vec![player(42, "A")]);
        let now = Instant::now();
        sender.request(42, MediaAction::PlayPause, now).unwrap();
        let [(kind, pause)] = frames(&sender, now).try_into().unwrap();
        assert_eq!(kind, Kind::MediaCommand);
        let deadline = now + COMMAND_TIMEOUT;
        sender.request(42, MediaAction::PlayPause, deadline - Duration::from_millis(100)).unwrap();
        let mut ack = [MediaControlResult::Applied as u8; ACK_BYTES];
        ack[..8].copy_from_slice(&pause[..8]);
        sender.receive_at(Kind::MediaAck, &ack, deadline);
        let [(kind, play)] = frames(&sender, deadline).try_into().unwrap();
        assert_eq!((kind, play[12]), (Kind::MediaCommand, MediaAction::Play as u8));
        ack[..8].copy_from_slice(&play[..8]);
        sender.receive_at(Kind::MediaAck, &ack, deadline);
        let mut row = player(42, "A");
        row.playback = MediaPlayback::Paused;
        let mut data = sender.data.lock().unwrap();
        data.replace_snapshot(vec![row]);
        assert_eq!(data.projected_media(deadline).players[0].playback, MediaPlayback::Playing);
        assert_eq!(data.status, MediaActionStatus::TimedOut);
    }

    #[test]
    fn late_identical_absolute_request_reports_busy_without_reissuing_the_provider_action() {
        let sender = MediaState::default();
        sender.bind_peer(Some([1; 16]));
        sender.data.lock().unwrap().replace_snapshot(vec![player(42, "A")]);
        let probe = Instant::now();
        let now = probe + Duration::from_millis(1500);
        sender.observe_link(probe, now, None);
        sender.request(42, MediaAction::Pause, now).unwrap();
        let [(kind, first)] = frames(&sender, now).try_into().unwrap();
        let [(again, copy)] = frames(&sender, now + COMMAND_TIMEOUT / 2).try_into().unwrap();
        assert_eq!((kind, &first), (again, &copy));
        let late = now + COMMAND_TIMEOUT - Duration::from_millis(10);
        assert_eq!(sender.request(42, MediaAction::Pause, late).unwrap_err().kind(),
            io::ErrorKind::ResourceBusy);
        assert!(!frames(&sender, late).iter().any(|(kind, _)| *kind == Kind::MediaCommand));
        frames(&sender, now + COMMAND_TIMEOUT);
        assert_eq!(sender.data.lock().unwrap().status, MediaActionStatus::TimedOut);
    }

    #[test]
    fn admitted_relative_seeks_keep_their_claims_and_both_acknowledgements() {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        enum First { Late, Untaken, Taken, Completed, AckInFlight }
        for state in [First::Late, First::Untaken, First::Taken, First::Completed, First::AckInFlight] {
            let sender = MediaState::default();
            let host = MediaState::default();
            sender.bind_peer(Some([1; 16]));
            host.bind_peer(Some([2; 16]));
            let mut row = player(42, "A");
            row.can_seek_backward = true;
            host.publish(vec![row]).unwrap();
            transfer(&host, &sender);
            let now = Instant::now();
            sender.request(42, MediaAction::SeekForward, now).unwrap();
            sender.request(42, MediaAction::SeekBackward, now).unwrap();
            let [(kind, first)] = frames(&sender, now).try_into().unwrap();
            assert_eq!((kind, first[12]), (Kind::MediaCommand, MediaAction::SeekForward as u8));
            if state != First::Late { host.receive_at(kind, &first, now); }
            let claim = match state {
                First::Late | First::Untaken => None,
                _ => Some(host.take(now).unwrap()),
            };
            if matches!(state, First::Completed | First::AckInFlight) {
                assert!(host.complete(claim.unwrap().request_id, MediaControlResult::Applied));
            }
            let old_ack = if state == First::AckInFlight {
                let [(ack, bytes)] = frames(&host, now).try_into().unwrap();
                assert_eq!((ack, &bytes[..8]), (Kind::MediaAck, &first[..8]));
                Some(bytes)
            } else { None };
            let due = now + COMMAND_TIMEOUT / 2;
            let [(kind, second)] = frames(&sender, due).try_into().unwrap();
            assert_eq!((kind, second[12]), (Kind::MediaCommand, MediaAction::SeekBackward as u8));
            assert_ne!(&first[..8], &second[..8]);
            host.receive_at(kind, &second, due);
            host.receive_at(kind, &first, due);
            host.receive_at(kind, &second, due);
            match state {
                First::Untaken => {
                    let first_claim = host.take(due).unwrap();
                    assert_eq!(first_claim.action, MediaAction::SeekForward);
                    assert!(host.take(due).is_none());
                    assert!(host.complete_at(first_claim.request_id, MediaControlResult::Applied, due));
                }
                First::Taken => {
                    assert!(host.take(due).is_none());
                    assert!(host.complete_at(claim.unwrap().request_id, MediaControlResult::Applied, due));
                }
                _ => {}
            }
            let second_claim = host.take(due).unwrap();
            assert_eq!(second_claim.action, MediaAction::SeekBackward);
            assert!(host.take(due).is_none());
            assert!(host.complete_at(second_claim.request_id, MediaControlResult::Applied, due));
            // Deliver the second reply first, preserving the ID of each real ACK.
            let mut replies = frames(&host, due);
            if state != First::Late {
                replies.extend(frames(&host, due));
            }
            assert!(replies.iter().all(|(kind, _)| *kind == Kind::MediaAck));
            let ack2 = &replies.iter().find(|(_, b)| b[..8] == second[..8]).unwrap().1;
            sender.receive_at(Kind::MediaAck, ack2, due);
            assert_eq!(sender.data.lock().unwrap().status, MediaActionStatus::Pending);
            if state == First::Late {
                assert_eq!(replies.len(), 1);
                frames(&sender, now + COMMAND_TIMEOUT);
                assert_eq!(sender.data.lock().unwrap().status, MediaActionStatus::TimedOut);
            } else {
                let ack1 = &replies.iter().find(|(_, b)| b[..8] == first[..8]).unwrap().1;
                if let Some(earlier) = old_ack {
                    assert_eq!(ack1, &earlier);
                }
                sender.receive_at(Kind::MediaAck, ack1, due + Duration::from_millis(55));
                assert_eq!(sender.data.lock().unwrap().status, MediaActionStatus::Applied);
                assert!(host.take(due + Duration::from_millis(55)).is_none());
            }
        }
    }

    #[test]
    fn relative_seeks_dispatch_on_a_short_rtt_with_one_bounded_same_id_retry() {
        for lose_ack in [false, true] {
            let sender = MediaState::default();
            let host = MediaState::default();
            sender.bind_peer(Some([1; 16]));
            host.bind_peer(Some([2; 16]));
            host.publish(vec![player(42, "A")]).unwrap();
            transfer(&host, &sender);
            let probe = Instant::now();
            let rtt = Duration::from_millis(55);
            let now = probe + rtt;
            sender.observe_link(probe, now, None);
            sender.request(42, MediaAction::SeekForward, now).unwrap();
            sender.request(42, MediaAction::SeekForward, now).unwrap();
            let [(kind, first)] = frames(&sender, now).try_into().unwrap();
            let at = now + rtt / 2;
            host.receive_at(kind, &first, at);
            let one = host.take(at).unwrap();
            assert!(host.complete_at(one.request_id, MediaControlResult::Applied, at));
            let [(ack, result)] = frames(&host, at).try_into().unwrap();
            let released = if lose_ack {
                let retry = now + Duration::from_millis(118);
                let [(kind, copy)] = frames(&sender, retry).try_into().unwrap();
                assert_eq!((kind, &copy), (Kind::MediaCommand, &first));
                host.receive_at(kind, &copy, retry + rtt / 2);
                assert!(host.take(retry + rtt / 2).is_none());
                let [(again, repeat)] = frames(&host, retry + rtt / 2).try_into().unwrap();
                assert_eq!((again, &repeat), (ack, &result));
                sender.receive_at(again, &repeat, retry + rtt);
                retry + rtt
            } else {
                sender.receive_at(ack, &result, now + rtt);
                now + rtt
            };
            let [(kind, second)] = frames(&sender, released).try_into().unwrap();
            assert_eq!((kind, second[12]), (Kind::MediaCommand, MediaAction::SeekForward as u8));
            assert_ne!(&second[..8], &first[..8]);
            let at = released + rtt / 2;
            host.receive_at(kind, &second, at);
            let two = host.take(at).unwrap();
            assert_ne!(one.request_id, two.request_id);
            assert!(host.complete_at(two.request_id, MediaControlResult::Applied, at));
            let [(ack, result)] = frames(&host, at).try_into().unwrap();
            sender.receive_at(ack, &result, released + rtt);
            assert_eq!(sender.data.lock().unwrap().status, MediaActionStatus::Applied);
        }
    }

    fn seek_packet(id: u64) -> [u8; COMMAND_BYTES] {
        let mut bytes = [0; COMMAND_BYTES];
        bytes[..8].copy_from_slice(&id.to_le_bytes());
        bytes[8..12].copy_from_slice(&42_u32.to_le_bytes());
        bytes[12] = MediaAction::SeekForward as u8;
        bytes
    }

    #[test]
    fn excluded_or_claimed_player_preserves_its_order_while_another_player_advances() {
        for take_first in [false, true] {
            let host = MediaState::default();
            host.bind_peer(Some([2; 16]));
            host.publish(vec![player(42, "A"), player(43, "B")]).unwrap();
            let observer = host.start_media_event_observer();
            let poll = || host.wait_media_events(observer, Some(Duration::ZERO)).unwrap().control_ready;
            let now = Instant::now();
            let admit = |id, player_id: u32| {
                let mut packet = seek_packet(id);
                packet[8..12].copy_from_slice(&player_id.to_le_bytes());
                host.receive_at(Kind::MediaCommand, &packet, now);
            };
            admit(1, 42);
            assert!(poll());
            let first = take_first.then(|| host.take(now).unwrap());
            admit(2, 42);
            assert!(!poll());
            assert!(host.take_excluding(now, &[42]).is_none());

            admit(3, 43);
            assert!(poll());
            admit(4, 43);
            assert!(!poll());
            let third = if take_first {
                host.wait_for_control(Duration::ZERO).unwrap()
            } else {
                host.take_excluding(now, &[42]).unwrap()
            };
            assert_eq!(third.player_id, 43);
            // An unclaimed A must get another observer turn for deferred readback.
            assert_eq!(poll(), !take_first);
            assert!(host.take_excluding(now, &[42]).is_none());
            assert!(!poll());
            assert!(host.complete_at(third.request_id, MediaControlResult::Applied, now));
            assert!(poll());
            let fourth = host.take_excluding(now, &[42]).unwrap();
            assert_eq!(fourth.player_id, 43);
            assert!(fourth.request_id > third.request_id);
            assert!(host.complete_at(fourth.request_id, MediaControlResult::Applied, now));

            let first = first.unwrap_or_else(|| host.take(now).unwrap());
            assert_eq!(first.player_id, 42);
            assert!(host.take(now).is_none());
            assert!(host.complete_at(first.request_id, MediaControlResult::Applied, now));
            let second = host.take(now).unwrap();
            assert_eq!(second.player_id, 42);
            assert!(first.request_id < second.request_id && second.request_id < third.request_id);
            assert!(host.complete_at(second.request_id, MediaControlResult::Applied, now));
            assert!(host.take(now).is_none());
        }
    }

    #[test]
    fn another_player_sends_on_the_next_turn_and_accepts_reordered_first_delivery() {
        for (deliver_a_first, recover_a) in [(true, true), (false, true), (false, false)] {
            let sender = MediaState::default();
            let host = MediaState::default();
            sender.bind_peer(Some([1; 16]));
            host.bind_peer(Some([2; 16]));
            host.publish(vec![player(42, "A"), player(43, "B")]).unwrap();
            let start = Instant::now();
            for at in [start, start + PART_INTERVAL] {
                for (kind, packet) in frames(&host, at) {
                    sender.receive_at(kind, &packet, at);
                }
            }
            let now = start + PART_INTERVAL * 2;
            sender.request(42, MediaAction::SeekForward, now).unwrap();
            let [(kind_a, a)] = frames(&sender, now).try_into().unwrap();
            assert_eq!(kind_a, Kind::MediaCommand);
            let claimed = deliver_a_first.then(|| {
                host.receive_at(kind_a, &a, now);
                host.take(now).unwrap()
            });
            let next_turn = now + Duration::from_millis(1);
            sender.request(43, MediaAction::Pause, next_turn).unwrap();
            assert_eq!(sender.wait_time(next_turn), Duration::ZERO);
            let [(kind_b, b)] = frames(&sender, next_turn).try_into().unwrap();
            assert_eq!(kind_b, Kind::MediaCommand);
            assert!(u64::from_le_bytes(b[..8].try_into().unwrap()) > u64::from_le_bytes(a[..8].try_into().unwrap()));
            host.receive_at(kind_b, &b, next_turn);
            let b_claim = host.take_excluding(next_turn, &[42]).unwrap();
            assert_eq!((b_claim.player_id, b_claim.action), (43, MediaAction::Pause));
            assert!(host.complete_at(b_claim.request_id, MediaControlResult::Applied, next_turn));
            let [(ack, result)] = frames(&host, next_turn).try_into().unwrap();
            assert_eq!((ack, &result[..8]), (Kind::MediaAck, &b[..8]));
            sender.receive_at(ack, &result, next_turn);
            assert_eq!(sender.data.lock().unwrap().status, MediaActionStatus::Pending);

            let retry = now + COMMAND_RETRY;
            let [(kind, copy)] = frames(&sender, retry).try_into().unwrap();
            assert_eq!((kind, &copy), (kind_a, &a));
            if recover_a {
                host.receive_at(kind_a, &a, retry);
                host.receive_at(kind, &copy, retry);
                let old = claimed.unwrap_or_else(|| host.take(retry).unwrap());
                assert_eq!((old.player_id, old.action), (42, MediaAction::SeekForward));
                assert!(host.take(retry).is_none());
                assert!(host.complete_at(old.request_id, MediaControlResult::Applied, retry));
                let [(ack, result)] = frames(&host, retry).try_into().unwrap();
                assert_eq!((ack, &result[..8]), (Kind::MediaAck, &a[..8]));
                sender.receive_at(ack, &result, retry);
                assert_eq!(sender.data.lock().unwrap().status, MediaActionStatus::Applied);
            } else {
                frames(&sender, now + COMMAND_TIMEOUT);
                assert_eq!(sender.data.lock().unwrap().status, MediaActionStatus::TimedOut);
            }
        }
    }

    #[test]
    fn an_admitted_result_recovers_after_newer_same_or_other_player_results() {
        for (same_player, first_result) in [(false, MediaControlResult::Applied), (true, MediaControlResult::Failed)] {
            let sender = MediaState::default();
            let host = MediaState::default();
            sender.bind_peer(Some([1; 16]));
            host.bind_peer(Some([2; 16]));
            host.publish(vec![player(42, "A"), player(43, "B")]).unwrap();
            let start = Instant::now();
            for at in [start, start + PART_INTERVAL] {
                for (kind, packet) in frames(&host, at) { sender.receive_at(kind, &packet, at); }
            }
            let now = start + PART_INTERVAL * 2;
            sender.request(42, MediaAction::SeekForward, now).unwrap();
            if same_player {
                sender.request(42, MediaAction::SeekForward, now).unwrap();
            }
            let [(kind, first)] = frames(&sender, now).try_into().unwrap();
            host.receive_at(kind, &first, now);
            let original = host.take(now).unwrap();
            assert!(host.complete_at(original.request_id, first_result, now));
            let [(ack, lost)] = frames(&host, now).try_into().unwrap();
            assert_eq!((ack, &lost[..8]), (Kind::MediaAck, &first[..8]));
            let start_burst = if same_player { now + COMMAND_TIMEOUT / 2 } else { now + Duration::from_millis(1) };
            let held_retry = same_player.then(|| {
                let [(kind, copy)] = frames(&sender, now + COMMAND_RETRY).try_into().unwrap();
                assert_eq!((kind, &copy), (Kind::MediaCommand, &first));
                copy
            });
            for i in 0..=MAX_INBOUND_CONTROLS {
                let at = start_burst + Duration::from_millis(i as u64);
                let player_id = if same_player { 42 } else { 43 };
                if !same_player || i != 0 {
                    sender.request(player_id, MediaAction::SeekForward, at).unwrap();
                }
                let [(kind, command)] = frames(&sender, at).try_into().unwrap();
                assert_eq!(kind, Kind::MediaCommand);
                host.receive_at(kind, &command, at);
                let next = host.take(at).unwrap();
                assert_eq!(next.player_id, player_id);
                assert_ne!(next.request_id, original.request_id);
                assert!(host.complete_at(next.request_id, MediaControlResult::Applied, at));
                let [(ack, result)] = frames(&host, at).try_into().unwrap();
                assert_eq!((ack, &result[..8]), (Kind::MediaAck, &command[..8]));
                sender.receive_at(ack, &result, at);
            }
            assert!(host.data.lock().unwrap().saved_results.iter().any(|r| r.ack.token == original.request_id));
            let at = if same_player { start_burst + Duration::from_millis(20) } else { now + COMMAND_RETRY };
            let retry = held_retry.unwrap_or_else(|| {
                let [(kind, copy)] = frames(&sender, at).try_into().unwrap();
                assert_eq!(kind, Kind::MediaCommand);
                copy
            });
            assert_eq!(retry, first);
            host.receive_at(Kind::MediaCommand, &retry, at);
            assert!(host.take(at).is_none());
            let [(kind, recovered)] = frames(&host, at).try_into().unwrap();
            assert_eq!((kind, &recovered), (Kind::MediaAck, &lost));
            sender.receive_at(kind, &recovered, at);
            assert_eq!(sender.data.lock().unwrap().status, MediaActionStatus::from(first_result));
        }
    }

    #[test]
    fn bidirectional_commands_and_first_results_progress_during_archived_replays() {
        let local = MediaState::default();
        let peer = MediaState::default();
        for state in [&local, &peer] {
            state.bind_peer(Some([1; 16]));
            state.publish(vec![player(42, "A")]).unwrap();
        }
        transfer(&local, &peer);
        transfer(&peer, &local);
        let now = Instant::now();
        let mut history = Vec::new();
        for _ in 0..=MAX_INBOUND_CONTROLS {
            peer.request(42, MediaAction::SeekForward, now).unwrap();
            let [(kind, packet)] = frames(&peer, now).try_into().unwrap();
            local.receive_at(kind, &packet, now);
            let claim = local.take(now).unwrap();
            assert_eq!(claim.action, MediaAction::SeekForward);
            assert!(local.complete_at(claim.request_id, MediaControlResult::Applied, now));
            let [(ack, bytes)] = frames(&local, now).try_into().unwrap();
            peer.receive_at(ack, &bytes, now);
            history.push((packet, bytes));
        }
        assert!(!local.data.lock().unwrap().saved_results.is_empty());

        peer.request(42, MediaAction::Next, now).unwrap();
        let [(kind, next)] = frames(&peer, now).try_into().unwrap();
        local.receive_at(kind, &next, now);
        let claim = local.take(now).unwrap();
        assert_eq!(claim.action, MediaAction::Next);
        assert!(local.complete_at(claim.request_id, MediaControlResult::Failed, now));
        local.request(42, MediaAction::Play, now).unwrap();

        let mut play_id = None;
        for turn in 0..3 {
            // Keep the old replies eligible. Replaying one must neither
            // repeat its provider effect nor settle a newer action.
            for (old, _) in &history {
                local.receive_at(Kind::MediaCommand, old, now);
            }
            assert!(local.take(now).is_none());
            let offered = if turn == 0 {
                let mut offers = Vec::new();
                local.transmit([1; 16], now, |kind, bytes| {
                    offers.push((kind, bytes.to_vec()));
                    false
                });
                offers
            } else {
                frames(&local, now)
            };
            let [(kind, bytes)] = offered.try_into().unwrap();
            match turn {
                0 => {
                    assert_eq!((kind, &bytes), (Kind::MediaAck, &history[0].1));
                    assert_eq!(peer.data.lock().unwrap().status, MediaActionStatus::Pending);
                }
                1 => {
                    assert_eq!((kind, bytes[12]), (Kind::MediaCommand, MediaAction::Play as u8));
                    play_id = Some(bytes[..8].to_vec());
                    peer.receive_at(kind, &bytes, now);
                    let play = peer.take(now).unwrap();
                    assert_eq!((play.player_id, play.action), (42, MediaAction::Play));
                    assert!(peer.complete_at(play.request_id, MediaControlResult::Applied, now));
                    assert_eq!(local.data.lock().unwrap().status, MediaActionStatus::Pending);
                }
                _ => {
                    assert_eq!((kind, &bytes[..8], bytes[8]),
                        (Kind::MediaAck, &next[..8], MediaControlResult::Failed as u8));
                    peer.receive_at(kind, &bytes, now);
                    assert_eq!(peer.data.lock().unwrap().status, MediaActionStatus::Failed);
                }
            }
        }
        let [(ack, bytes)] = frames(&peer, now).try_into().unwrap();
        assert_eq!((ack, &bytes[..8]), (Kind::MediaAck, play_id.as_deref().unwrap()));
        local.receive_at(ack, &bytes, now);
        assert_eq!(local.data.lock().unwrap().status, MediaActionStatus::Applied);
        let [(ack, bytes)] = frames(&local, now).try_into().unwrap();
        assert_eq!((ack, &bytes), (Kind::MediaAck, &history[1].1));
        peer.receive_at(ack, &bytes, now);
        assert_eq!(peer.data.lock().unwrap().status, MediaActionStatus::Failed);
    }

    #[test]
    fn original_expiry_notifies_on_a_turn_offering_only_an_ack() {
        let state = MediaState::default();
        let epoch = [1; 16];
        state.bind_peer(Some(epoch));
        let players = vec![player(42, "A")];
        state.publish(players.clone()).unwrap();
        state.data.lock().unwrap().replace_snapshot(players);
        let now = Instant::now();
        let observer = state.start_media_event_observer();
        state.request(42, MediaAction::SeekForward, now).unwrap();
        let [(kind, _)] = frames(&state, now).try_into().unwrap();
        assert_eq!(kind, Kind::MediaCommand);
        let due = now + COMMAND_TIMEOUT;
        let at = due - Duration::from_millis(1);
        state.receive_at(Kind::MediaCommand, &seek_packet(71), at);
        let claim = state.take(at).unwrap();
        assert!(state.complete_at(claim.request_id, MediaControlResult::Applied, at));
        state.wait_media_events(observer, Some(Duration::ZERO)).unwrap();
        state.transmit([2; 16], due, |_, _| panic!("old binding must not transmit"));
        assert_eq!(state.data.lock().unwrap().status, MediaActionStatus::Pending);
        let [(ack, result)] = frames(&state, due).try_into().unwrap();
        assert_eq!((ack, &result[..8]), (Kind::MediaAck, &71_u64.to_le_bytes()[..]));
        assert_eq!(state.data.lock().unwrap().status, MediaActionStatus::TimedOut);
        assert!(state.wait_media_events(observer, Some(Duration::ZERO)).unwrap().action_result);
    }

    #[test]
    fn an_existing_ack_round_finishes_before_newer_player_results() {
        let host = MediaState::default();
        host.bind_peer(Some([1; 16]));
        host.publish(vec![player(42, "A"), player(43, "B")]).unwrap();
        let now = Instant::now();
        let complete_b = |id| {
            let mut packet = seek_packet(id);
            packet[8..12].copy_from_slice(&43_u32.to_le_bytes());
            host.receive_at(Kind::MediaCommand, &packet, now);
            let control = host.take_excluding(now, &[42]).unwrap();
            assert!(host.complete_at(control.request_id, MediaControlResult::Applied, now));
        };
        let next_id = || {
            let [(kind, ack)] = frames(&host, now).try_into().unwrap();
            assert_eq!(kind, Kind::MediaAck);
            u64::from_le_bytes(ack[..8].try_into().unwrap())
        };
        host.receive_at(Kind::MediaCommand, &seek_packet(1), now);
        let a = host.take(now).unwrap();
        complete_b(2);
        assert_eq!(next_id(), 2);
        assert!(host.complete_at(a.request_id, MediaControlResult::Applied, now));
        complete_b(3);
        assert_eq!(next_id(), 3);
        complete_b(4);
        assert_eq!(next_id(), 1);
        assert_eq!(next_id(), 4);
    }

    #[test]
    fn receipt_capacity_reserves_unconfirmed_results_until_the_original_expiry() {
        let host = MediaState::default();
        host.bind_peer(Some([1; 16]));
        host.publish(vec![player(42, "A"), player(43, "B")]).unwrap();
        let now = Instant::now();
        for n in 0..MAX_RECEIPTS_PER_PLAYER {
            let at = now + Duration::from_millis(n as u64);
            host.receive_at(Kind::MediaCommand, &seek_packet(n as u64 + 1), at);
            let command = host.take(at).unwrap();
            assert!(host.complete_at(command.request_id, MediaControlResult::Applied, at));
            let [(kind, _)] = frames(&host, at).try_into().unwrap();
            assert_eq!(kind, Kind::MediaAck);
        }
        let refused_id = MAX_RECEIPTS_PER_PLAYER as u64 + 1;
        let refused = seek_packet(refused_id);
        let at = now + Duration::from_millis(200);
        host.receive_at(Kind::MediaCommand, &refused, at);
        assert!(host.take(at).is_none());
        let mut other = seek_packet(refused_id + 1);
        other[8..12].copy_from_slice(&43_u32.to_le_bytes());
        host.receive_at(Kind::MediaCommand, &other, at);
        assert_eq!(host.take(at).unwrap().player_id, 43);
        let expiry = now + COMMAND_TIMEOUT;
        host.receive_at(Kind::MediaCommand, &refused, expiry);
        assert_eq!(host.take(expiry).unwrap().player_id, 42);
        let data = host.data.lock().unwrap();
        assert!(data.inbound.len() <= MAX_INBOUND_CONTROLS);
        assert!(data.ack_records(true).count() <= MAX_RECEIPTS);
    }

    #[test]
    fn forty_relative_presses_per_second_for_three_seconds_keep_each_step() {
        let sender = MediaState::default();
        let host = MediaState::default();
        sender.bind_peer(Some([1; 16]));
        host.bind_peer(Some([2; 16]));
        host.publish(vec![player(42, "A"), player(43, "B")]).unwrap();
        let start = Instant::now();
        for at in [start, start + PART_INTERVAL] {
            for (kind, packet) in frames(&host, at) { sender.receive_at(kind, &packet, at); }
        }
        let now = start + PART_INTERVAL * 2;
        sender.request(43, MediaAction::Pause, now).unwrap();
        let [(kind, b)] = frames(&sender, now).try_into().unwrap();
        host.receive_at(kind, &b, now);
        let other = host.take(now).unwrap();
        assert!(host.complete_at(other.request_id, MediaControlResult::Applied, now));
        let [(ack, lost)] = frames(&host, now).try_into().unwrap();
        assert_eq!((ack, &lost[..8]), (Kind::MediaAck, &b[..8]));
        let mut previous = u64::from_le_bytes(b[..8].try_into().unwrap());
        for tick in 0..120 {
            if tick == 4 {
                let retry = now + COMMAND_RETRY;
                let [(kind, copy)] = frames(&sender, retry).try_into().unwrap();
                assert_eq!(copy, b);
                host.receive_at(kind, &copy, retry);
                assert!(host.take(retry).is_none());
                let [(ack, received)] = frames(&host, retry).try_into().unwrap();
                assert_eq!(received, lost);
                sender.receive_at(ack, &received, retry);
            }
            let at = now + Duration::from_millis(1 + 25 * tick);
            sender.request(42, MediaAction::SeekForward, at).unwrap();
            let [(kind, packet)] = frames(&sender, at).try_into().unwrap();
            assert_eq!(kind, Kind::MediaCommand);
            let id = u64::from_le_bytes(packet[..8].try_into().unwrap());
            assert!(id > previous);
            previous = id;
            let claim_at = at + Duration::from_millis(2);
            host.receive_at(kind, &packet, claim_at);
            let claim = host.take(claim_at).unwrap();
            assert_eq!((claim.player_id, claim.action), (42, MediaAction::SeekForward));
            assert!(host.complete_at(claim.request_id, MediaControlResult::Applied, claim_at));
            let [(ack, result)] = frames(&host, claim_at).try_into().unwrap();
            assert_eq!((ack, &result[..8]), (Kind::MediaAck, &packet[..8]));
            sender.receive_at(ack, &result, at + Duration::from_millis(4));
        }
        assert_eq!(sender.data.lock().unwrap().status, MediaActionStatus::Applied);
        let data = host.data.lock().unwrap();
        assert_eq!(data.ack_records(true).count(), 121);
        assert!(!data.saved_ack_work);
    }

    #[test]
    fn global_receipt_limit_releases_an_original_slot_at_equality() {
        let host = MediaState::default();
        host.bind_peer(Some([1; 16]));
        host.publish((1..=5).map(|id| player(id, "A")).collect()).unwrap();
        let now = Instant::now();
        let mut command = seek_packet(1);
        for index in 0..MAX_RECEIPTS {
            let player_id = (index / MAX_RECEIPTS_PER_PLAYER + 1) as u32;
            command[..8].copy_from_slice(&(index as u64 + 1).to_le_bytes());
            command[8..12].copy_from_slice(&player_id.to_le_bytes());
            let at = now + Duration::from_micros(index as u64);
            host.receive_at(Kind::MediaCommand, &command, at);
            let claim = host.take(at).unwrap();
            assert!(host.complete_at(claim.request_id, MediaControlResult::Applied, at));
            assert!(frames(&host, at).iter().any(|(kind, _)| *kind == Kind::MediaAck));
        }
        command[..8].copy_from_slice(&(MAX_RECEIPTS as u64 + 1).to_le_bytes());
        command[8..12].copy_from_slice(&5_u32.to_le_bytes());
        let due = now + COMMAND_TIMEOUT;
        host.receive_at(Kind::MediaCommand, &command, due - Duration::from_micros(1));
        assert!(host.take(due - Duration::from_micros(1)).is_none());
        {
            let data = host.data.lock().unwrap();
            assert_eq!(data.ack_records(true).count(), MAX_RECEIPTS);
            assert_eq!(data.highest_received_id, MAX_RECEIPTS as u64);
        }
        host.receive_at(Kind::MediaCommand, &command, due);
        assert_eq!(host.take(due).unwrap().player_id, 5);
        assert_eq!(host.data.lock().unwrap().ack_records(true).count(), MAX_RECEIPTS);
        assert!(std::mem::size_of::<SavedResult>() <= 64);
        assert!(std::mem::size_of::<Inbound>() <= 112);
    }

    #[test]
    fn failed_final_ack_at_original_expiry_stops_without_another_worker_retry() {
        for archived in [false, true] {
            let host = MediaState::default();
            let epoch = [1; 16];
            host.bind_peer(Some(epoch));
            host.publish(vec![player(42, "A")]).unwrap();
            let now = Instant::now();
            let count = if archived { MAX_INBOUND_CONTROLS + 1 } else { 1 };
            for id in 1..=count as u64 {
                host.receive_at(Kind::MediaCommand, &seek_packet(id), now);
                let claim = host.take(now).unwrap();
                assert!(host.complete_at(claim.request_id, MediaControlResult::Applied, now));
                assert!(frames(&host, now).iter().any(|(kind, _)| *kind == Kind::MediaAck));
            }
            let expiry = now + COMMAND_TIMEOUT;
            let just_before = expiry - Duration::from_millis(1);
            host.receive_at(Kind::MediaCommand, &seek_packet(1), just_before);
            let attempts = std::cell::Cell::new(0);
            let refuse = |kind: Kind, bytes: &[u8]| {
                assert_eq!((kind, &bytes[..8]), (Kind::MediaAck, &1_u64.to_le_bytes()[..]));
                attempts.set(attempts.get() + 1);
                false
            };
            host.transmit(epoch, just_before, refuse);
            assert_eq!(attempts.get(), 1);
            assert!(!frames(&host, just_before).iter().any(|(kind, _)| *kind == Kind::MediaAck));
            host.transmit(epoch, expiry, refuse);
            assert_eq!(attempts.get(), 2);
            for at in [expiry, expiry + COMMAND_RETRY] {
                assert!(!frames(&host, at).iter().any(|(kind, _)| *kind == Kind::MediaAck));
                assert!(!host.data.lock().unwrap().ack_records(true).any(|(r, _)| r.due || r.in_flight));
            }
        }
    }

    #[test]
    fn retired_player_watermarks_prevent_replay_after_cache_eviction_and_republication() {
        let host = MediaState::default();
        host.bind_peer(Some([1; 16]));
        let rows = vec![player(42, "A"), player(43, "B")];
        host.publish(rows.clone()).unwrap();
        let now = Instant::now();
        for id in 1..=(MAX_INBOUND_CONTROLS + 1) as u64 {
            let mut command = seek_packet(id);
            if id != 1 { command[8..12].copy_from_slice(&43_u32.to_le_bytes()); }
            host.receive_at(Kind::MediaCommand, &command, now);
            let control = host.take(now).unwrap();
            assert!(host.complete_at(control.request_id, MediaControlResult::Applied, now));
            let [(kind, _)] = frames(&host, now).try_into().unwrap();
            assert_eq!(kind, Kind::MediaAck);
        }
        assert!(host.data.lock().unwrap().inbound.iter().all(|r| r.ack.remote_id != 1));
        let now = now + COMMAND_TIMEOUT;
        frames(&host, now);
        assert!(!host.data.lock().unwrap().saved_results.iter().any(|r| r.ack.remote_id == 1));
        for publication in [rows.clone(), vec![rows[1].clone()], rows] {
            host.publish(publication).unwrap();
            host.receive_at(Kind::MediaCommand, &seek_packet(1), now);
            assert!(host.take(now).is_none());
        }
        host.bind_peer(Some([2; 16]));
        host.receive_at(Kind::MediaCommand, &seek_packet(1), now);
        assert_eq!(host.take(now).unwrap().player_id, 42);
    }

    #[test]
    fn full_receiver_keeps_admitted_controls_until_their_replies_are_offered() {
        let host = MediaState::default();
        let epoch = [2; 16];
        host.bind_peer(Some(epoch));
        host.publish(vec![player(42, "A")]).unwrap();
        let now = Instant::now();
        let limit = (MAX_QUEUED_CONTROLS + 1) as u64;
        for id in 1..=limit + 1 {
            host.receive_at(Kind::MediaCommand, &seek_packet(id), now);
        }
        assert_eq!(host.data.lock().unwrap().inbound.back().unwrap().ack.remote_id, limit);
        assert!(host.take_excluding(now, &[42]).is_none());
        let one = host.take(now).unwrap();
        assert!(host.complete_at(one.request_id, MediaControlResult::Applied, now));
        host.transmit(epoch, now, |kind, bytes| {
            assert_eq!((kind, &bytes[..8]), (Kind::MediaAck, &1_u64.to_le_bytes()[..]));
            false
        });
        let early = now + COMMAND_RETRY - Duration::from_millis(1);
        host.receive_at(Kind::MediaCommand, &seek_packet(limit + 1), early);
        assert_eq!(host.data.lock().unwrap().inbound.front().unwrap().ack.remote_id, 1);
        assert!(!frames(&host, early).iter().any(|(kind, _)| *kind == Kind::MediaAck));
        let due = now + COMMAND_RETRY;
        let [(kind, bytes)] = frames(&host, due).try_into().unwrap();
        assert_eq!((kind, &bytes[..8]), (Kind::MediaAck, &1_u64.to_le_bytes()[..]));
        host.receive_at(Kind::MediaCommand, &seek_packet(limit + 1), due);
        host.receive_at(Kind::MediaCommand, &seek_packet(1), due);
        let data = host.data.lock().unwrap();
        assert_eq!(data.inbound.len(), limit as usize);
        assert_eq!(data.inbound.front().unwrap().ack.remote_id, 2);
        assert_eq!(data.inbound.back().unwrap().ack.remote_id, limit + 1);
    }

    #[test]
    fn receiver_original_expiry_releases_successor_without_a_transmit_turn() {
        for (taken, complete_first) in [(false, false), (true, false), (true, true)] {
            let host = MediaState::default();
            host.bind_peer(Some([2; 16]));
            host.publish(vec![player(42, "A")]).unwrap();
            let now = Instant::now();
            host.receive_at(Kind::MediaCommand, &seek_packet(1), now);
            let old = taken.then(|| host.take(now).unwrap());
            let later = now + Duration::from_secs(1);
            host.receive_at(Kind::MediaCommand, &seek_packet(2), later);
            host.receive_at(Kind::MediaCommand, &seek_packet(1), later);
            let due = now + COMMAND_TIMEOUT;
            if complete_first {
                assert!(host.complete_at(old.unwrap().request_id, MediaControlResult::Applied, due));
            }
            let next = host.take(due).unwrap();
            if let Some(old) = old {
                assert_ne!(old.request_id, next.request_id);
                assert!(!host.complete_at(old.request_id, MediaControlResult::Applied, due));
            }
            let [(kind, bytes)] = frames(&host, due).try_into().unwrap();
            let result = if taken { MediaControlResult::Failed } else { MediaControlResult::Unavailable };
            assert_eq!((kind, &bytes[..8], bytes[8]), (Kind::MediaAck, &1_u64.to_le_bytes()[..], result as u8));
            assert!(host.complete_at(next.request_id, MediaControlResult::Applied, due));
        }
    }

    #[test]
    fn retired_ack_callback_cannot_rearm_a_same_epoch_reconnect() {
        for duplicate in [false, true] {
            let host = MediaState::default();
            let epoch = [2; 16];
            host.bind_peer(Some(epoch));
            host.publish(vec![player(42, "A")]).unwrap();
            let now = Instant::now();
            let packet = seek_packet(1);
            host.receive_at(Kind::MediaCommand, &packet, now);
            let one = host.take(now).unwrap();
            assert!(host.complete_at(one.request_id, MediaControlResult::Applied, now));
            host.transmit(epoch, now, |kind, _| {
                assert_eq!(kind, Kind::MediaAck);
                host.bind_peer(None);
                host.bind_peer(Some(epoch));
                if duplicate {
                    host.receive_at(Kind::MediaCommand, &packet, now);
                }
                assert!(!frames(&host, now).iter().any(|(kind, _)| *kind == Kind::MediaAck));
                false
            });
            let packets = frames(&host, now + COMMAND_RETRY);
            assert_eq!(packets.iter().any(|(kind, _)| *kind == Kind::MediaAck), duplicate);
            assert!(host.take(now + COMMAND_RETRY).is_none());
        }
    }

    #[test]
    fn desired_state_coalesces_only_at_the_tail_and_fences_relative_seeks_and_other_players() {
        let sender = MediaState::default();
        sender.bind_peer(Some([1; 16]));
        sender.data.lock().unwrap().replace_snapshot(vec![player(1, "A"), player(2, "B")]);
        let now = Instant::now();
        for (id, action) in [
            (1, MediaAction::Pause), (1, MediaAction::SeekForward),
            (1, MediaAction::Play), (2, MediaAction::Pause), (1, MediaAction::Pause),
            (1, MediaAction::Play),
        ] {
            sender.request(id, action, now).unwrap();
        }
        let data = sender.data.lock().unwrap();
        let requests: Vec<_> = data.outbound.iter().collect();
        let actions: Vec<_> = requests.iter().map(|r| (r.player_id, r.action)).collect();
        assert_eq!(actions, [
            (1, MediaAction::Pause), (1, MediaAction::SeekForward), (1, MediaAction::Play),
            (2, MediaAction::Pause), (1, MediaAction::Play),
        ]);
        assert!(requests.iter().all(|r| r.deadline == now + COMMAND_TIMEOUT));
        assert_eq!(requests[0].service_until, now + COMMAND_TIMEOUT / 4);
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
