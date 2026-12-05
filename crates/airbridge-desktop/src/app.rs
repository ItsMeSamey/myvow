use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    net::UdpSocket,
    ops::Deref,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Weak,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use airbridge_core::SendCodecPreference;
use airbridge_core::{
    discovery::{Device as Peer, DeviceKind as PeerKind, Discovery, DiscoveryConfig, Event, Offer},
    AudioDiagnostics, AudioPreferenceField, AudioPreferenceRegister, AudioPreferenceSnapshot,
    AudioPreferences, AudioRoute, AudioRouteIntent, AudioRouteRequest, AudioRouteResult,
    AudioRouteStatus, Config, LatencyObservation, LatencyOrigin, LatencyScope, LatencySnapshot,
    MediaAction, MediaActionStatus, MediaPlayback, MediaPlayer, MediaSeek, MediaSnapshot,
    OpusSignal, SendChannels, SendCodec, Session, SoftTimeoutState, Stats, UnboundRetirement,
    PLAYBACK_GAIN_MAX_PERCENT, PLAYBACK_GAIN_MIN_PERCENT, SEND_CODEC_BITRATES_KBPS,
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde::{Deserialize, Serialize};
use unicode_width::UnicodeWidthStr;

use crate::audio::{self, audio_endpoint, Device, DeviceKind, Devices, Phase, Route, Worker};
use crate::service::ServiceStatus;

#[path = "app_preferences.rs"]
mod preference_engine;

const DEFAULT_AUDIO_PORT: u16 = 49760;
const DEFAULT_CONTROL_PORT: u16 = 49760;
const AUDIO_START_TIMEOUT: Duration = Duration::from_secs(10);
const SOFT_RECOVERY_WINDOW: Duration = Duration::from_millis(1500);
const FIRST_RECOVERY_RETRY: Duration = Duration::from_millis(500);
const MAX_RECOVERY_RETRY: Duration = Duration::from_secs(8);
const ACTIVE_PEER_STORAGE_RETRY: Duration = Duration::from_secs(5);
const ACTIVE_PEER_RESTORE_ERROR: &str = "Could not restore the active connection.";
const STABLE_LINK_WINDOW: Duration = Duration::from_secs(5);
const DISCOVERY_REFRESH_INTERVAL: Duration = Duration::from_secs(30);
const NEARBY_SCAN_WINDOW: Duration = Duration::from_millis(800);
const PEER_NOTICE_WINDOW: Duration = Duration::from_secs(8);
const DIRECTION_CONFIRMATION_WINDOW: Duration = Duration::from_secs(1);
const PEER_ROUTE_REQUEST_WINDOW: Duration = Duration::from_secs(60);
const AUDIO_REFRESH_INTERVAL: Duration = Duration::from_secs(5);
const VOW_STREAM_REFRESH_INTERVAL: Duration = Duration::from_secs(1);
const SEEK_PREVIEW_WINDOW: Duration = Duration::from_secs(2);
const SEEK_CONFIRMATION_TOLERANCE_MS: u64 = 500;
// Allow two regular media scans for a fresh observation before holding the display.
const PLAYBACK_PROJECTION_LIMIT_MS: u64 = 3_000;
const LATENCY_HISTORY: Duration = Duration::from_secs(30);
const ERROR_STATUS_MAX_AGE: Duration = Duration::from_millis(750);
const NORMAL_PLAYBACK_RATE: u64 = 1_000;
const MIN_RATE_SAMPLE_MS: u64 = 500;
const MAX_PROGRESS_HOLD_MS: u64 = 1_200;
const MAX_AUDIO_PREFERENCES_BYTES: u64 = 64 * 1024;
const HEADPHONES_GUIDANCE: &str = "Confirm headphones for duplex.";
const INPUT_GUIDANCE: &str = "No input source is available. Check Source for this device.";
const OUTPUT_GUIDANCE: &str = "No output device is available. Check Settings.";
pub const REPOSITORY_URL: &str = "https://github.com/ItsMeSamey/VOW-Voiceover-Wi-Fi";
const REPOSITORY_OPEN_ERROR: &str = "Could not open GitHub. The address is shown in About.";

pub fn media_actions(
    player: &MediaPlayer,
) -> impl Iterator<Item = (&'static str, MediaAction)> + '_ {
    let play_pause = if player.playback == MediaPlayback::Playing {
        ("Ⅱ", MediaAction::Pause)
    } else {
        ("▶", MediaAction::Play)
    };
    [
        ("⏮", MediaAction::Previous),
        ("⏪", MediaAction::Rewind),
        ("↶10", MediaAction::SeekBackward),
        play_pause,
        ("10↷", MediaAction::SeekForward),
        ("⏩", MediaAction::FastForward),
        ("⏭", MediaAction::Next),
    ]
    .into_iter()
    .filter(|&(_, action)| player.playback != MediaPlayback::Unknown && player.supports(action))
}

pub fn seek_window(player: &MediaPlayer) -> Option<(u32, u64, u64)> {
    if player.playback == MediaPlayback::Unknown {
        return None;
    }
    let token = player.seek_token.filter(|&value| value != 0)?;
    let position = player.position_ms?;
    let duration = player.duration_ms?;
    (duration > 0 && position <= duration).then_some((token, position, duration))
}

pub(crate) const UNKNOWN_MEDIA_TIME: &str = "—";

pub(crate) fn media_time(milliseconds: u64) -> String {
    let seconds = milliseconds / 1000;
    let hours = seconds / 3600;
    let minutes = seconds / 60 % 60;
    let seconds = seconds % 60;
    if hours == 0 {
        format!("{minutes}:{seconds:02}")
    } else {
        format!("{hours}:{minutes:02}:{seconds:02}")
    }
}

// Sampled time-label widths for reserving space after track metadata is cleared.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MediaTimelineShape {
    Progress {
        elapsed_columns: usize,
        total_columns: usize,
    },
    Elapsed {
        time_columns: usize,
    },
}

// Frontend paint history only: never a MediaPlayer or a command capability cache.
// One current presentation owner and at most the protocol's sixteen player rows.
const MAX_MEDIA_CONTROL_LAYOUTS: usize = 16;

pub(crate) struct MediaControlLayout {
    pub(crate) actions: Vec<(&'static str, MediaAction)>,
    pub(crate) seekable: bool,
    pub(crate) position_ms: Option<u64>,
    pub(crate) duration_ms: Option<u64>,
    pub(crate) trackless_timeline: Option<MediaTimelineShape>,
    // Validation only; these never enter RecoveryMediaRow or a command.
    track_name: String,
    track_title: Option<String>,
    track_token: Option<u32>,
    unavailable: bool,
}

impl MediaControlLayout {
    fn from_known(player: &MediaPlayer) -> Self {
        Self {
            actions: media_actions(player).collect(),
            seekable: seek_window(player).is_some(),
            position_ms: player.position_ms,
            duration_ms: player.duration_ms.filter(|&duration| duration > 0),
            trackless_timeline: None,
            track_name: player.name.chars().take(64).collect(),
            track_title: player.title.as_ref().map(|title| title.chars().take(148).collect()),
            track_token: player.seek_token,
            unavailable: false,
        }
    }

    fn retain_transport_only(&mut self, sampled_position_ms: Option<u64>) {
        self.actions.retain(|(_, action)| matches!(action,
            MediaAction::Play | MediaAction::Pause | MediaAction::Previous | MediaAction::Next));
        match (sampled_position_ms, self.duration_ms) {
            (position, Some(duration)) => {
                self.trackless_timeline = Some(MediaTimelineShape::Progress {
                    elapsed_columns: position.map_or(UNKNOWN_MEDIA_TIME.width(), |position| {
                        media_time(position.min(duration)).len()
                    }),
                    total_columns: media_time(duration).len(),
                });
            }
            (Some(position), None) => {
                self.trackless_timeline = Some(MediaTimelineShape::Elapsed {
                    time_columns: media_time(position).len(),
                });
            }
            // Repeated trackless snapshots leave the existing shape in place.
            (None, None) => (),
        }
        self.seekable = false;
        self.position_ms = None;
        self.duration_ms = None;
        // A later Unknown must never recover the cleared track identity or time values.
        self.track_title = None;
        self.track_token = None;
        self.unavailable = true;
    }

    fn matches_unknown_track(&self, player: &MediaPlayer) -> bool {
        self.track_name == player.name && self.track_title == player.title
            && (self.track_title.as_ref().is_some_and(|title| !title.is_empty())
                || self.track_token.zip(player.seek_token).is_some_and(|(old, new)| old == new))
            && player.seek_token.is_none_or(|token| self.track_token == Some(token))
    }
}

// Inert paint data only. Unlike live media rows, this has no player identity,
// action enum, seek token, or advancing clock that an input handler could reuse.
pub(crate) struct RecoveryMediaRow {
    pub(crate) name: String,
    pub(crate) title: String,
    pub(crate) controls: [Vec<&'static str>; 3],
    pub(crate) seek_shape: bool,
    pub(crate) position_ms: Option<u64>,
    pub(crate) duration_ms: Option<u64>,
}

#[derive(Clone)]
struct RecoveryMediaSelection {
    link_id: String,
    peer_id: String,
    direction: Direction,
    capture: Option<String>,
    duplex_capture: Option<String>,
    output: Option<String>,
    headphones: bool,
}

impl RecoveryMediaSelection {
    fn current(state: &DaemonSnapshot) -> Option<Self> {
        let link = state.selected_link()?;
        Some(Self {
            link_id: link.id.clone(), peer_id: link.peer.id.clone(),
            direction: state.direction, capture: state.capture.clone(),
            duplex_capture: state.duplex_capture.clone(), output: state.output.clone(),
            headphones: state.headphones,
        })
    }

    fn matches(&self, state: &DaemonSnapshot) -> bool {
        state.selected_link().is_some_and(|link| {
            link.id == self.link_id && link.peer.id == self.peer_id
        }) && state.direction == self.direction && state.capture == self.capture
            && state.duplex_capture == self.duplex_capture && state.output == self.output
            && state.headphones == self.headphones
    }

    fn owns_live(&self, live: &Live) -> bool {
        live.id == self.link_id && live.peer.as_ref().is_some_and(|peer| peer.id == self.peer_id)
    }

    fn invalidated_by(&self, command: &DaemonCommand) -> bool {
        match command {
            DaemonCommand::Disconnect { link_id } => link_id == &self.link_id,
            DaemonCommand::SetPeerInput { peer_id, .. }
            | DaemonCommand::SetPeerSend { peer_id, .. }
            | DaemonCommand::SetPeerReceive { peer_id, .. }
            | DaemonCommand::SetSavedPeerAudio { peer_id, .. } => peer_id == &self.peer_id,
            DaemonCommand::SetOutput(_) | DaemonCommand::SetHeadphones(_)
            | DaemonCommand::Respond { .. } | DaemonCommand::RespondCapture { .. }
            | DaemonCommand::Connect { .. } => true,
            _ => false,
        }
    }
}

struct RecoveryMediaRetirement {
    selection: RecoveryMediaSelection,
    session_id: Option<String>,
}

struct RecoveryMediaDisplay {
    selection: RecoveryMediaSelection,
    // Private lifetime evidence, separate from the inert rows given to the painter.
    source_session_id: String,
    rows: Vec<RecoveryMediaRow>,
}

impl RecoveryMediaDisplay {
    fn matches_selection(&self, state: &DaemonSnapshot) -> bool {
        self.selection.matches(state) && state.pending.as_ref().is_none_or(|pending| {
            // Remembered reciprocal recovery can be auto-approved Incoming.
            // Approval and unchanged selection/peer matter, not offer direction.
            pending.device.id == self.selection.peer_id && state.approved
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum OfferDirection {
    Incoming,
    Outgoing,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pending {
    pub id: String,
    pub device: Peer,
    pub direction: OfferDirection,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Direction {
    Send,
    Receive,
    Duplex,
    Paused,
}

impl Direction {
    pub fn capture(self) -> bool {
        matches!(self, Self::Send | Self::Duplex)
    }
    pub fn playback(self) -> bool {
        matches!(self, Self::Receive | Self::Duplex)
    }

    fn from_routes(send: bool, receive: bool) -> Self {
        match (send, receive) {
            (true, false) => Self::Send,
            (false, true) => Self::Receive,
            (true, true) => Self::Duplex,
            (false, false) => Self::Paused,
        }
    }

    fn with_route(self, route: AudioRoute, enabled: bool) -> Self {
        match route {
            AudioRoute::Send => Self::from_routes(enabled, self.playback()),
            AudioRoute::Receive => Self::from_routes(self.capture(), enabled),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Page {
    Home,
    Connections,
    PeerAudio,
    Settings,
    About,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Field {
    Home,
    Connections,
    About,
    Settings,
    OpenGitHub,
    Refresh,
    Peer(usize),
    PeerAudio,
    SavedPeerAudio(usize),
    Forget(usize),
    Accept,
    Decline,
    Cancel,
    PeerSend,
    PeerReceive,
    PeerPlaybackGain,
    PeerSendCodec,
    PeerReceiveCodec,
    PeerReceiveBitrate,
    PeerReceiveChannels,
    PeerReceiveOpusSignal,
    PeerSendBitrate,
    PeerSendChannels,
    PeerOpusSignal,
    PlaybackPriority,
    RetryAudioPreferences,
    Capture,
    AgreeCapture,
    DeclineCapture,
    Output,
    Headphones,
    RefreshAudio,
    Disconnect,
    Media(u32, MediaAction),
    Seek(u32),
    RunService,
    EnableService,
}

#[derive(Default)]
pub struct Scroll {
    pub offset: usize,
    pub follow: bool,
}

impl Scroll {
    pub fn reset(&mut self) {
        *self = Self {
            offset: 0,
            follow: true,
        };
    }

    pub fn shift(&mut self, lines: isize) {
        self.follow = false;
        self.offset = self.offset.saturating_add_signed(lines);
    }
}

#[derive(PartialEq, Eq)]
enum Value {
    SendCodecPreference {
        peer_id: String,
        incoming: bool,
        owner: u64,
        preference: SendCodecPreference,
    },
    Capture {
        peer_id: String,
        link_id: Option<String>,
        name: Option<String>,
        duplex: bool,
    },
    PlaybackGain {
        peer_id: String,
        percent: u16,
    },
    Output(Option<String>),
}

pub struct Choice {
    value: Value,
    pub label: String,
    pub detail: String,
}

fn send_quality_label(bitrate: u16) -> String {
    let label = match bitrate {
        32 => "Economy",
        64 => "Standard",
        96 => "High",
        128 => "Higher",
        160 => "Maximum",
        _ => "Custom",
    };
    format!("{label} · {bitrate} kb/s")
}

pub struct Picker {
    pub title: &'static str,
    pub choices: Vec<Choice>,
    pub index: usize,
    pub original: Option<usize>,
}

pub enum Overlay {
    Help,
    Picker(Picker),
}

use crate::virtual_audio::VirtualOutputStatus;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Notice {
    Info(String),
    Error(String),
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerNotice {
    pub peer: Peer,
    pub message: Notice,
}

struct ActionPeerNotice {
    notice: PeerNotice,
    until: Instant,
    connect_rejection: bool,
}

enum ActionTarget {
    Global,
    Peer(Option<Peer>),
}

pub struct QueuedAction {
    pub command: DaemonCommand,
    target: ActionTarget,
    media_attempt: Option<u64>,
    seek_attempt: Option<u64>,
    direction_attempt: Option<u64>,
    preference_attempt: Option<u64>,
    codec_attempt: Option<u64>,
}

impl QueuedAction {
    fn media_target(&self) -> Option<(&str, u32)> {
        match &self.command {
            DaemonCommand::MediaAction {
                session_id,
                player_id,
                ..
            }
            | DaemonCommand::SeekMedia {
                session_id,
                player_id,
                ..
            } => Some((session_id, *player_id)),
            _ => None,
        }
    }
}

struct PendingDirectionEdit {
    peer_id: String,
    link_id: Option<String>,
    route: AudioRoute,
    enabled: bool,
    attempt: u64,
    confirm_until: Option<Instant>,
}

impl PendingDirectionEdit {
    fn matches(&self, peer_id: &str, link_id: Option<&str>) -> bool {
        self.peer_id == peer_id && self.link_id.as_deref() == link_id
    }
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct Live {
    id: String,
    #[serde(default)]
    session_id: String,
    pub peer_name: String,
    #[serde(default)]
    pub peer: Option<Peer>,
    pub stats: Stats,
    #[serde(default)]
    codec_profiles_supported: bool,
    pub receive_latency: Option<LatencySnapshot>,
    pub send_latency: Option<LatencySnapshot>,
    #[serde(default)]
    pub media: MediaSnapshot,
    #[serde(default)]
    media_action_status: MediaActionStatus,
    pub route_notice: Option<String>,
    pub audio_error: Option<String>,
    phase: Phase,
    dropped_frames: u64,
}

impl Live {
    fn refresh_media(&mut self, session: &Session) {
        self.media_action_status = session.media_action_status();
        self.media = session.remote_media();
    }

    #[cfg(test)]
    fn phase(&self) -> Phase {
        if self.stats.peer.is_some() {
            self.phase
        } else {
            Phase::Waiting
        }
    }
    pub fn media_error(&self) -> Option<&'static str> {
        match self.media_action_status {
            MediaActionStatus::Unavailable => Some("That player control is unavailable."),
            MediaActionStatus::Failed => Some("The player could not perform that action."),
            MediaActionStatus::TimedOut => Some("The player did not respond."),
            _ => None,
        }
    }

    fn update_audio_failure(&mut self, failure: Option<String>, phase: Option<Phase>) -> bool {
        if let Some(failure) = failure {
            if self.audio_error.as_ref() == Some(&failure) {
                return false;
            }
            self.audio_error = Some(failure);
            return true;
        }
        matches!(phase, Some(Phase::Running | Phase::Paused)) && self.audio_error.take().is_some()
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct SelectedLink {
    id: String,
    peer: Peer,
    audio_warning: Option<String>,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct DaemonSnapshot {
    // Only the TUI worker sets this. Consume it before comparing daemon state.
    #[serde(skip)]
    pub(crate) request_started: Option<Instant>,
    pub direction: Direction,
    pub peers: Vec<Peer>,
    #[serde(default)]
    pub known_peers: Vec<Peer>,
    #[serde(default)]
    saved_audio: BTreeMap<String, PeerAudio>,
    #[serde(default)]
    saved_preferences: BTreeMap<String, PeerPreferenceView>,
    pub pending: Option<Pending>,
    pub discovery_error: Option<String>,
    listening: bool,
    nearby_refreshing: bool,
    scanning: bool,
    approved: bool,
    capture: Option<String>,
    duplex_capture: Option<String>,
    output: Option<String>,
    #[serde(default)]
    output_unreadable: bool,
    pub headphones: bool,
    pub live: Option<Live>,
    pub capture_request: Option<CaptureRequest>,
    #[serde(default)]
    recovering: Option<SelectedLink>,
    #[serde(default)]
    selected: Option<SelectedLink>,
    notice: Option<Notice>,
    peer_notice: Option<PeerNotice>,
    pub scan_error: Option<String>,
    pub devices: Devices,
    pub virtual_output: VirtualOutputStatus,
}

impl Default for DaemonSnapshot {
    fn default() -> Self {
        Self {
            request_started: None,
            direction: Direction::Send,
            peers: Vec::new(),
            known_peers: Vec::new(),
            saved_audio: BTreeMap::new(),
            saved_preferences: BTreeMap::new(),
            pending: None,
            discovery_error: None,
            listening: false,
            nearby_refreshing: false,
            scanning: false,
            approved: false,
            capture: None,
            duplex_capture: None,
            output: None,
            output_unreadable: false,
            headphones: false,
            live: None,
            capture_request: None,
            recovering: None,
            selected: None,
            notice: None,
            peer_notice: None,
            scan_error: None,
            devices: Devices::default(),
            virtual_output: VirtualOutputStatus::Starting,
        }
    }
}

impl DaemonSnapshot {
    pub fn send_codec_preference(&self, peer_id: &str) -> SendCodecPreference {
        self.saved_audio
            .get(peer_id)
            .and_then(|audio| audio.send_codec_preference)
            .unwrap_or_else(SendCodecPreference::preferred_default)
    }

    pub fn listening(&self) -> bool {
        self.listening
    }
    pub fn scanning(&self) -> bool {
        self.scanning
    }

    pub fn recovering(&self) -> Option<&Peer> {
        self.recovering.as_ref().map(|link| &link.peer)
    }

    pub fn active_live(&self) -> Option<&Live> {
        self.live
            .as_ref()
            .filter(|live| live.stats.peer.is_some() && self.recovering.is_none())
    }

    fn active_peer(&self) -> Option<&Peer> {
        self.active_live()?.peer.as_ref()
    }

    pub fn selected_device(&self) -> Option<&Peer> {
        self.selected_link()
            .map(|link| &link.peer)
            .or_else(|| self.live.as_ref().and_then(|live| live.peer.as_ref()))
    }

    pub fn selected_audio_warning(&self) -> Option<&'static str> {
        let warning = self
            .live
            .as_ref()
            .and_then(|live| live.audio_error.as_deref())
            .or_else(|| self.selected_link()?.audio_warning.as_deref())?;
        // The daemon snapshot retains the diagnosis. Worker errors may wrap
        // the same actionable route guidance in a readout of both directions.
        let guidance = [
            HEADPHONES_GUIDANCE,
            INPUT_GUIDANCE,
            OUTPUT_GUIDANCE,
            crate::audio::DESKTOP_AUDIO_GUIDANCE,
            crate::audio::PEER_OUTPUT_GUIDANCE,
        ]
        .into_iter()
        .find(|guidance| warning.contains(*guidance));
        Some(guidance.unwrap_or("Audio failed. Check the selected audio devices."))
    }

    pub fn peer_nearby(&self, peer_id: &str) -> bool {
        self.peers.iter().any(|peer| peer.id == peer_id)
    }

    fn saved_device(&self, peer_id: &str) -> Option<&Peer> {
        self.known_peers.iter().find(|peer| peer.id == peer_id)
    }

    fn selected_link(&self) -> Option<&SelectedLink> {
        self.recovering.as_ref().or(self.selected.as_ref())
    }

    fn audio_link_id(&self) -> Option<&str> {
        self.selected_link()
            .map(|link| link.id.as_str())
            .or_else(|| self.live.as_ref().map(|live| live.id.as_str()))
    }

    fn can_select_device(&self) -> bool {
        self.listening()
            && self.selected_link().is_none()
            && self.pending.is_none()
            && self.live.is_none()
    }

    fn available_captures(&self, direction: Direction) -> impl Iterator<Item = &Device> {
        self.devices.captures.iter().filter(move |device| {
            direction != Direction::Duplex
                || device.name != crate::virtual_audio::MONITOR_NAME
                || self.is_vow_monitor(device)
        })
    }

    fn is_vow_monitor(&self, device: &Device) -> bool {
        self.devices.vow_monitor_available
            && device.kind == DeviceKind::Monitor
            && device.name == crate::virtual_audio::MONITOR_NAME
    }

    fn auto_capture(&self, direction: Direction, send_source: Option<&str>) -> Option<&Device> {
        // Enabling the other direction keeps an explicitly chosen program output.
        // A microphone remains a separate duplex choice with its headphone guard.
        if let (Direction::Duplex, Some(name)) = (direction, send_source) {
            let selected = self
                .available_captures(direction)
                .find(|device| device.name == name)?;
            if selected.kind == DeviceKind::Monitor {
                return Some(selected);
            }
        }
        let vow_monitor = self
            .devices
            .captures
            .iter()
            .find(|device| self.is_vow_monitor(device));
        if self.devices.vow_has_playback && vow_monitor.is_some() {
            // Applications explicitly routed to VOW take precedence in either direction.
            return vow_monitor;
        }
        default_device(
            self.available_captures(direction)
                .filter(|device| device.kind == DeviceKind::Monitor),
        )
    }

    fn capture(&self) -> Option<&Device> {
        self.capture_for(self.direction)
    }

    fn capture_for(&self, direction: Direction) -> Option<&Device> {
        self.resolve_capture(
            direction,
            self.selected_capture(direction),
            self.capture.as_deref(),
        )
    }

    fn resolve_capture(
        &self,
        direction: Direction,
        selection: &Option<String>,
        send_source: Option<&str>,
    ) -> Option<&Device> {
        match selection {
            Some(name) => self
                .available_captures(direction)
                .find(|device| &device.name == name),
            None => self.auto_capture(direction, send_source),
        }
    }

    fn selected_capture(&self, direction: Direction) -> &Option<String> {
        if direction == Direction::Duplex {
            &self.duplex_capture
        } else {
            &self.capture
        }
    }

    pub fn duplex_uses_microphone(&self) -> bool {
        self.capture_for(Direction::Duplex)
            .is_some_and(|device| device.kind == DeviceKind::Input)
    }

    fn auto_output(&self) -> Option<&Device> {
        default_device(self.devices.outputs.iter())
    }

    fn output(&self) -> Option<&Device> {
        if self.output_unreadable {
            return None;
        }
        match &self.output {
            Some(name) => self
                .devices
                .outputs
                .iter()
                .find(|device| &device.name == name),
            None => self.auto_output(),
        }
    }

    pub fn capture_selection_label(&self) -> String {
        selection_label(
            self.selected_capture(self.direction).is_some(),
            self.capture(),
        )
    }

    pub fn output_selection_label(&self) -> String {
        selection_label(
            self.output.is_some() || self.output_unreadable,
            self.output(),
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Decision {
    Accept,
    Decline,
    Cancel,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptureRequest {
    pub session_id: String,
    pub request_id: u64,
    #[serde(skip)]
    intent: Option<AudioRouteIntent>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum DaemonCommand {
    RefreshPeers,
    Connect {
        peer_id: String,
    },
    Forget {
        peer_id: String,
    },
    Respond {
        offer_id: String,
        decision: Decision,
    },
    Disconnect {
        link_id: String,
    },
    MediaAction {
        session_id: String,
        player_id: u32,
        action: MediaAction,
    },
    SeekMedia {
        session_id: String,
        player_id: u32,
        track_token: u32,
        position_ms: u64,
    },
    SetPeerSend {
        peer_id: String,
        enabled: bool,
    },
    SetPeerReceive {
        peer_id: String,
        enabled: bool,
    },
    SetPeerPlaybackGain {
        peer_id: String,
        percent: u16,
    },
    SetPeerCodecProfile {
        peer_id: String,
        incoming: bool,
        owner: u64,
        preference: SendCodecPreference,
    },
    SetPeerSendCodecPreference {
        peer_id: String,
        preference: SendCodecPreference,
    },
    SetPeerAudioPreference {
        peer_id: String,
        field: AudioPreferenceField,
        value: u8,
        owner: u64,
    },
    RetryPeerAudioPreferences {
        peer_id: String,
        owner: u64,
    },
    SetPeerInput {
        peer_id: String,
        name: Option<String>,
        duplex: bool,
    },
    SetSavedPeerAudio {
        peer_id: String,
        edit: SavedAudioEdit,
    },
    RespondCapture {
        session_id: String,
        request_id: u64,
        allow: bool,
        with_headphones: bool,
    },
    SetOutput(Option<String>),
    SetHeadphones(bool),
    RefreshAudio,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SavedAudioEdit {
    Send(bool),
    Receive(bool),
    Source { name: Option<String>, duplex: bool },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServiceAction {
    ToggleRunning,
    ToggleEnabled,
}

struct SeekDraft {
    session_id: String,
    player_id: u32,
    track_token: u32,
    initial_ms: u64,
    position_ms: u64,
    duration_ms: u64,
    pointer: bool,
}

struct PendingSeek {
    attempt: u64,
    session_id: String,
    track_token: u32,
    position_ms: u64,
    reported_ms: u64,
    submitted_at: Instant,
    until: Instant,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
struct PeerPreferenceView {
    owner: u64,
    #[serde(default)]
    local_sender: Option<u8>,
    desired: AudioPreferences,
    persisted: AudioPreferences,
    save_state: PeerPreferenceSaveState,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
enum PeerPreferenceSaveState {
    #[default]
    Saved,
    Saving,
    Failed,
    Unavailable,
}

struct PreferenceDraft {
    peer_id: String,
    owner: u64,
    value: u8,
}

struct PendingPreferenceEdit {
    peer_id: String,
    owner: u64,
    value: u8,
    attempt: u64,
}

#[derive(Clone, Copy)]
struct PlaybackClock {
    position_ms: u64,
    displayed_floor_ms: u64,
    limit_ms: u64,
    advancing_since: Option<Instant>,
    rate: u64,
    rate_sample: Option<u64>,
}

impl PlaybackClock {
    fn from_sample(player: &MediaPlayer, position_ms: u64, now: Instant, rate: u64) -> Self {
        let limit_ms = position_ms
            .saturating_add(PLAYBACK_PROJECTION_LIMIT_MS * rate / NORMAL_PLAYBACK_RATE)
            .min(player.duration_ms.unwrap_or(u64::MAX));
        let position_ms = position_ms.min(limit_ms);
        Self {
            position_ms,
            displayed_floor_ms: position_ms,
            limit_ms,
            advancing_since: (player.playback == MediaPlayback::Playing).then_some(now),
            rate,
            rate_sample: None,
        }
    }

    fn at(self, now: Instant) -> u64 {
        let elapsed = self.advancing_since.map_or(0, |since| {
            now.saturating_duration_since(since)
                .min(Duration::from_millis(PLAYBACK_PROJECTION_LIMIT_MS))
                .as_millis() as u64
        });
        self.position_ms
            .saturating_add(elapsed * self.rate / NORMAL_PLAYBACK_RATE)
            .clamp(self.displayed_floor_ms, self.limit_ms)
    }

    fn observe_rate(self, from_ms: u64, to_ms: u64, now: Instant) -> Option<(u64, u64)> {
        let interval = now
            .saturating_duration_since(self.advancing_since?)
            .as_millis();
        if !(u128::from(MIN_RATE_SAMPLE_MS)..=u128::from(PLAYBACK_PROJECTION_LIMIT_MS))
            .contains(&interval)
        {
            return None;
        }
        let rate =
            u128::from(to_ms.checked_sub(from_ms)?) * u128::from(NORMAL_PLAYBACK_RATE) / interval;
        if !(250..=2_500).contains(&rate) {
            return None;
        }
        let rounded = ((rate as u64 + 25) / 50) * 50;
        // A single forward jump can be an external seek instead of a rate change.
        let mut estimate = self.rate_sample.map_or(self.rate, |previous| {
            if previous.abs_diff(rounded) <= (previous / 6).max(75) {
                let mean = (previous + rounded) / 2;
                if mean.abs_diff(self.rate) > self.rate / 10 {
                    return mean;
                }
            }
            self.rate
        });
        // Slowing provisionally bounds overshoot while the next sample corroborates the change.
        if rounded * 4 <= self.rate * 3 {
            estimate = rounded;
        }
        Some((estimate, rounded))
    }

    fn advance(self, now: Instant, current_ms: u64) -> Option<MediaAdvance> {
        let start = self.advancing_since?;
        let until = start + self.wall_time(self.limit_ms - self.position_ms);
        (now < until).then_some(MediaAdvance {
            clock: self,
            start,
            until,
            now,
            current_ms,
        })
    }

    fn wall_time(self, position_delta_ms: u64) -> Duration {
        // The largest possible delta is bounded by the projection horizon.
        Duration::from_millis((position_delta_ms * NORMAL_PLAYBACK_RATE).div_ceil(self.rate))
    }
}

#[derive(Clone, Copy)]
pub struct MediaAdvance {
    clock: PlaybackClock,
    start: Instant,
    until: Instant,
    now: Instant,
    current_ms: u64,
}

impl MediaAdvance {
    pub fn next_frame(self, position_delta_ms: u64, min_interval: Duration) -> Instant {
        let target = self
            .current_ms
            .saturating_add(position_delta_ms)
            .min(self.clock.limit_ms);
        (self.start + self.clock.wall_time(target - self.clock.position_ms))
            .max(self.now + min_interval)
            .min(self.until)
    }
}

#[derive(Clone, Copy)]
pub(crate) struct LastLatency {
    scope: LatencyScope,
    pub(crate) observation: LatencyObservation,
    pub(crate) until: Instant,
    pub(crate) in_snapshot: bool,
}

#[derive(Default, Clone, Copy)]
pub(crate) struct DisplayedMetrics {
    pub(crate) error_until: Option<Instant>,
    pub(crate) receive: Option<LastLatency>,
    pub(crate) send: Option<LastLatency>,
}

impl DisplayedMetrics {
    fn update(
        &mut self,
        before: &DaemonSnapshot,
        state: &DaemonSnapshot,
        now: Instant,
        now_ns: u64,
    ) {
        let Some(live) = state.active_live() else {
            *self = Self::default();
            return;
        };
        let same_session = before.active_live().is_some_and(|previous| {
            previous.session_id == live.session_id
                && previous.id == live.id
                && previous.peer.as_ref().map(|peer| &peer.id)
                    == live.peer.as_ref().map(|peer| &peer.id)
                && previous.stats.peer == live.stats.peer
                && previous.stats.sent_packets <= live.stats.sent_packets
                && previous.stats.received_packets <= live.stats.received_packets
                && previous.stats.lost_packets <= live.stats.lost_packets
                && previous.stats.late_packets <= live.stats.late_packets
        });
        for (last, enabled, same_route, current) in [
            (
                &mut self.receive,
                state.direction.playback(),
                audio_endpoint(before.output()) == audio_endpoint(state.output()),
                live.receive_latency,
            ),
            (
                &mut self.send,
                state.direction.capture(),
                audio_endpoint(before.capture()) == audio_endpoint(state.capture()),
                live.send_latency,
            ),
        ] {
            let Some(snapshot) = current.filter(|_| enabled) else {
                *last = None;
                continue;
            };
            if !same_session
                || !same_route
                || last.is_some_and(|prior| prior.scope != snapshot.scope)
            {
                *last = None;
            }
            if let Some(prior) = last {
                prior.in_snapshot = false;
            }
            let Some(observation) = snapshot.observation else {
                continue;
            };
            let origin_ns = match observation.event.origin {
                LatencyOrigin::PresentedAt(time) | LatencyOrigin::MappedEarliest(time) => time,
            };
            let reading = observation.reading;
            if reading.bounds.lower_ns > reading.bounds.upper_ns
                || origin_ns >= reading.expires_at_ns
            {
                continue;
            }
            let Some(age_ns) = now_ns.checked_sub(origin_ns) else {
                continue;
            };
            let age = Duration::from_nanos(age_ns);
            if age >= LATENCY_HISTORY {
                continue;
            }
            // Native snapshots return qualified measurements. A delayed reply can still
            // supply history, with its original presentation (or earliest mapped) time.
            let mut until = now + (LATENCY_HISTORY - age);
            if let Some(prior) = last {
                let event = observation.event;
                let previous = prior.observation.event;
                if event.id < previous.id {
                    continue;
                }
                if (event.id, event.source_time) == (previous.id, previous.source_time) {
                    // A clock refinement of the same event cannot renew its history.
                    until = until.min(prior.until);
                }
            }
            *last = Some(LastLatency {
                scope: snapshot.scope,
                observation,
                until,
                in_snapshot: true,
            });
        }
    }
}

pub struct App {
    state: DaemonSnapshot,
    pub(crate) displayed_metrics: DisplayedMetrics,
    attached: bool,
    status_stale: bool,
    pub page: Page,
    dialog_parent: Page,
    saved_audio_peer: Option<String>,
    pub focus: Field,
    pub overlay: Option<Overlay>,
    help_return: Option<Overlay>,
    pub body_scroll: Scroll,
    pub overlay_scroll: Scroll,
    pub notice: Option<Notice>,
    transport_notice: Option<Notice>,
    github_opener: Option<Child>,
    actions: Vec<QueuedAction>,
    service_actions: Vec<ServiceAction>,
    service_controls: (bool, bool),
    manual_refresh_until: Option<Instant>,
    action_peer_notices: BTreeMap<String, ActionPeerNotice>,
    seek: Option<SeekDraft>,
    preference_draft: Option<PreferenceDraft>,
    preference_edits: Vec<PendingPreferenceEdit>,
    next_preference_attempt: u64,
    codec_edits: BTreeMap<(String, bool), (u64, u64, SendCodecPreference)>,
    next_codec_attempt: u64,
    // The daemon's snapshot carries the player result after local IPC admission.
    pending_media_admissions: BTreeMap<u64, (String, u32)>,
    next_media_attempt: u64,
    pending_seeks: BTreeMap<u32, PendingSeek>,
    next_seek_attempt: u64,
    direction_edits: Vec<PendingDirectionEdit>,
    next_direction_attempt: u64,
    playback_clocks: BTreeMap<u32, PlaybackClock>,
    media_control_layouts: BTreeMap<u32, MediaControlLayout>,
    media_control_view: Option<Weak<()>>,
    recovery_media: Option<RecoveryMediaDisplay>,
    recovery_media_retired: Option<RecoveryMediaRetirement>,
    pub quit: bool,
}

impl Default for App {
    fn default() -> Self {
        Self {
            state: DaemonSnapshot::default(),
            displayed_metrics: DisplayedMetrics::default(),
            attached: false,
            status_stale: false,
            page: Page::Home,
            dialog_parent: Page::Home,
            saved_audio_peer: None,
            focus: Field::Refresh,
            overlay: None,
            help_return: None,
            body_scroll: Scroll::default(),
            overlay_scroll: Scroll::default(),
            notice: None,
            transport_notice: None,
            github_opener: None,
            actions: Vec::new(),
            service_actions: Vec::new(),
            service_controls: (false, false),
            manual_refresh_until: None,
            action_peer_notices: BTreeMap::new(),
            seek: None,
            preference_draft: None,
            preference_edits: Vec::new(),
            next_preference_attempt: 0,
            codec_edits: BTreeMap::new(),
            next_codec_attempt: 0,
            pending_media_admissions: BTreeMap::new(),
            next_media_attempt: 0,
            pending_seeks: BTreeMap::new(),
            next_seek_attempt: 0,
            direction_edits: Vec::new(),
            next_direction_attempt: 0,
            playback_clocks: BTreeMap::new(),
            media_control_layouts: BTreeMap::new(),
            media_control_view: None,
            recovery_media: None,
            recovery_media_retired: None,
            quit: false,
        }
    }
}

impl Deref for App {
    type Target = DaemonSnapshot;
    fn deref(&self) -> &DaemonSnapshot {
        &self.state
    }
}

impl App {
    pub fn new() -> Self {
        Self::default()
    }

    #[cfg(test)]
    pub fn apply_snapshot(&mut self, state: DaemonSnapshot) -> bool {
        self.apply_snapshot_at(state, Instant::now())
    }

    pub fn apply_status(&mut self, state: DaemonSnapshot, now: Instant) -> bool {
        // The IPC client delivers status only from a poll issued after all preceding
        // action replies, so this snapshot can settle edits whose requests timed out.
        let before = self.direction_edits.len();
        self.direction_edits
            .retain(|edit| edit.confirm_until.is_none());
        (self.direction_edits.len() != before) | self.apply_snapshot_at(state, now)
    }

    pub(crate) fn apply_snapshot_at(&mut self, state: DaemonSnapshot, now: Instant) -> bool {
        let first = !std::mem::replace(&mut self.attached, true);
        let was_stale = std::mem::take(&mut self.status_stale);
        let recovered = self.transport_notice.take().is_some();
        let error_was_current = self
            .displayed_metrics
            .error_until
            .is_some_and(|until| now < until);
        // A delayed worker reply can update the peer without reviving an old sample.
        let error_deadline = state.request_started.unwrap_or(now).min(now) + ERROR_STATUS_MAX_AGE;
        let error_is_current = now < error_deadline
            && state.direction != Direction::Paused
            && state
                .active_live()
                .and_then(|live| live.stats.audio_error_permille)
                .is_some_and(|rate| rate <= 1_000);
        self.displayed_metrics.error_until = error_is_current.then_some(error_deadline);
        first
            | was_stale
            | recovered
            | (error_was_current != error_is_current)
            | self.update_state(state, now)
            | self.refresh_codec_picker()
            | self.refresh_source_picker()
    }

    pub fn clear_daemon(&mut self) -> bool {
        self.daemon_unavailable(None)
    }

    pub fn daemon_unavailable(&mut self, message: Option<String>) -> bool {
        let notice = message.map(Notice::Error);
        let changed = self.transport_notice != notice;
        self.transport_notice = notice;
        self.detach_daemon() | changed
    }

    pub fn daemon_status_unavailable(&mut self, message: Option<String>) -> bool {
        let stale = self.attached;
        let entered_stale = stale && !self.status_stale;
        let changed = self.status_stale != stale;
        self.status_stale = stale;
        let notice = if stale {
            Some(Notice::Error(format!(
                "{} Showing last known status.",
                message.unwrap_or_else(|| "VOW status is unavailable.".into()),
            )))
        } else {
            message.map(Notice::Error)
        };
        let changed = changed | (self.transport_notice != notice);
        self.transport_notice = notice;
        if entered_stale {
            self.seek = None;
            self.pending_media_admissions.clear();
            // Drop commands queued before status was known to be stale. Later
            // explicit clicks still dispatch once through the action channel.
            // Keep settings edits and Stop.
            let seeks = &mut self.pending_seeks;
            self.actions.retain(|action| {
                if !matches!(
                    action.command,
                    DaemonCommand::MediaAction { .. } | DaemonCommand::SeekMedia { .. }
                ) {
                    return true;
                }
                if let DaemonCommand::SeekMedia { player_id, .. } = &action.command {
                    if seeks
                        .get(player_id)
                        .is_some_and(|pending| Some(pending.attempt) == action.seek_attempt)
                    {
                        seeks.remove(player_id);
                    }
                }
                false
            });
        }
        changed
    }

    pub fn status_is_stale(&self) -> bool {
        self.status_stale
    }

    pub fn visible_notice(&self) -> Option<&Notice> {
        if self.status_stale {
            self.transport_notice.as_ref().or(self.notice.as_ref())
        } else {
            self.notice.as_ref().or(self.transport_notice.as_ref())
        }
    }

    fn detach_daemon(&mut self) -> bool {
        self.status_stale = false;
        if !self.attached {
            return false;
        }
        self.attached = false;
        self.actions.clear();
        self.manual_refresh_until = None;
        self.overlay = None;
        self.help_return = None;
        self.pending_media_admissions.clear();
        self.pending_seeks.clear();
        self.preference_edits.clear();
        self.codec_edits.clear();
        self.direction_edits.clear();
        self.action_peer_notices.clear();
        self.update_state(DaemonSnapshot::default(), Instant::now());
        true
    }

    fn update_state(&mut self, mut state: DaemonSnapshot, now: Instant) -> bool {
        state.request_started = None;
        let disposed_layout = (!self.media_control_layouts.is_empty() || self.recovery_media.is_some())
            && self.media_control_view.as_ref().is_some_and(|view| view.strong_count() == 0);
        if disposed_layout {
            self.media_control_layouts.clear();
            self.recovery_media = None;
        }
        if self.state == state {
            return disposed_layout;
        }

        let before = std::mem::replace(&mut self.state, state);
        let current = &self.state;
        if let Some(peer) = current.active_peer() {
            // A remembered peer can reconnect without a new frontend action.
            self.action_peer_notices
                .retain(|id, notice| id != &peer.id || !notice.connect_rejection);
        }
        self.codec_edits.retain(|(peer_id, _), (_, owner, _)| {
            current.saved_device(peer_id).is_some()
                && current
                    .saved_preferences
                    .get(peer_id)
                    .is_some_and(|view| view.owner == *owner)
        });
        self.preference_edits.retain(|edit| {
            current.saved_device(&edit.peer_id).is_some()
                && current
                    .saved_preferences
                    .get(&edit.peer_id)
                    .is_some_and(|view| {
                        view.owner == edit.owner
                            && view.save_state != PeerPreferenceSaveState::Unavailable
                    })
        });
        self.actions.retain(|action| {
            action.preference_attempt.is_none_or(|attempt| {
                self.preference_edits
                    .iter()
                    .any(|edit| edit.attempt == attempt)
            })
        });
        self.direction_edits.retain(|edit| {
            if edit.link_id.is_some() {
                current
                    .selected_device()
                    .is_some_and(|peer| edit.matches(&peer.id, current.audio_link_id()))
            } else {
                current.can_select_device() && current.saved_device(&edit.peer_id).is_some()
            }
        });
        self.displayed_metrics
            .update(&before, &self.state, now, airbridge_core::monotonic_ns());
        self.update_recovery_media(&before, now);
        self.update_media_control_layouts(&before, now);
        self.update_playback_clocks(&before, now);
        if self
            .seek
            .as_ref()
            .is_some_and(|draft| self.current_seek_window(draft).is_none())
        {
            self.seek = None;
        }
        self.refresh_pending_seeks(now);
        if self
            .preference_draft
            .as_ref()
            .is_some_and(|draft| !self.preference_draft_current(draft))
        {
            self.preference_draft = None;
        }
        if before.notice != self.state.notice {
            self.notice = self.state.notice.clone();
        }
        let audio_target_changed = match self.saved_audio_peer.as_deref() {
            Some(peer_id) => !self.can_select_device() || self.saved_device(peer_id).is_none(),
            None => {
                before.selected_device().map(|peer| &peer.id)
                    != self.state.selected_device().map(|peer| &peer.id)
            }
        };
        if self.page == Page::PeerAudio && audio_target_changed {
            self.overlay = None;
            self.help_return = None;
            self.open_page(Page::Home);
        }
        if let Field::Peer(index) | Field::SavedPeerAudio(index) = self.focus {
            let for_peer = if matches!(self.focus, Field::SavedPeerAudio(_)) {
                Field::SavedPeerAudio
            } else {
                Field::Peer
            };
            let focus = before
                .peers
                .get(index)
                .and_then(|peer| {
                    self.peers
                        .iter()
                        .position(|candidate| candidate.id == peer.id)
                })
                .map_or(Field::Connections, for_peer);
            if focus != self.focus {
                self.focus(focus);
            }
        }
        if let Field::Forget(index) = self.focus {
            let focus = before
                .known_peers
                .get(index)
                .and_then(|peer| {
                    self.known_peers
                        .iter()
                        .position(|candidate| candidate.id == peer.id)
                })
                .map_or(Field::Home, Field::Forget);
            if focus != self.focus {
                self.focus(focus);
            }
        }
        if before.pending != self.state.pending {
            match (&before.pending, &self.state.pending) {
                (_, Some(pending))
                    if pending.direction == OfferDirection::Incoming && !self.approved =>
                {
                    self.overlay = None;
                    self.help_return = None;
                    self.open_page(Page::Home);
                    self.focus(Field::Decline);
                }
                (_, Some(_)) if matches!(self.focus, Field::Peer(_)) => {
                    self.focus(if self.selected_device().is_some() {
                        Field::Disconnect
                    } else {
                        Field::Cancel
                    });
                }
                (Some(ended), None)
                    if matches!(self.focus, Field::Accept | Field::Decline | Field::Cancel) =>
                {
                    self.focus_after_request(&ended.device.id);
                }
                _ => {}
            }
        } else if !before.approved && self.approved && self.focus == Field::Accept {
            self.focus(
                if self.selected_device().is_some() && self.page != Page::Settings {
                    Field::Disconnect
                } else {
                    Field::Cancel
                },
            );
        }
        self.keep_focus_valid();
        true
    }

    fn update_recovery_media(&mut self, before: &DaemonSnapshot, now: Instant) {
        let state = &self.state;
        if let Some(retired) = &mut self.recovery_media_retired {
            if retired.session_id.is_none() {
                // With no prior marker, the first observed active Session is only
                // a baseline, not proof that an old pending snapshot has been replaced.
                retired.session_id = state.active_live()
                    .filter(|live| !live.session_id.is_empty() && retired.selection.owns_live(live))
                    .map(|live| live.session_id.clone());
            }
            let new_active_session = retired.session_id.as_ref().is_some_and(|previous| {
                state.active_live().is_some_and(|live| {
                    !live.session_id.is_empty() && &live.session_id != previous
                        && retired.selection.owns_live(live)
                })
            });
            if retired.selection.matches(state) && !new_active_session {
                self.recovery_media = None;
                // Queue drain, same-session metadata and an unbound retry are not
                // acknowledgement. Without a prior Session marker stay conservative.
                return;
            }
            self.recovery_media_retired = None;
            self.recovery_media = None;
            // Releasing a local-intent fence never recycles its old rows. A later
            // valid inventory must establish the source for any new retained display.
            return;
        }
        let selection = RecoveryMediaSelection::current(state);
        let owns_inventory = |live: &Live| selection.as_ref().is_some_and(|owner| owner.owns_live(live));
        let new_consent = state.capture_request.as_ref().is_some_and(|request| {
            before.capture_request.as_ref() != Some(request)
                && state.live.as_ref().is_some_and(|live| {
                    live.session_id == request.session_id && owns_inventory(live)
                })
        });
        if new_consent {
            let prior_rows = before.active_live().is_some_and(|live| {
                owns_inventory(live) && live.media.supported && !live.media.players.is_empty()
            });
            if prior_rows || !self.media_control_layouts.is_empty() || self.recovery_media.is_some() {
                if let Some(selection) = selection.clone() {
                    self.recovery_media_retired = Some(RecoveryMediaRetirement {
                        selection,
                        session_id: state.live.as_ref().map(|live| live.session_id.clone())
                            .filter(|id| !id.is_empty()),
                    });
                }
            }
            self.recovery_media = None;
            return; // identical pending/cleanup snapshots cannot revive pre-consent rows
        }
        let fresh_media = state.live.as_ref().is_some_and(|live| {
            owns_inventory(live) && live.media.supported && (live.media.players.is_empty()
                || before.live.as_ref().is_none_or(|prior| {
                    prior.session_id != live.session_id || prior.media != live.media
                }))
        });
        let active_inventory = state.active_live().is_some_and(|live| {
            owns_inventory(live) && live.media.supported
        });
        if active_inventory || fresh_media
            || self.media_control_view.as_ref().is_some_and(|view| view.strong_count() == 0)
        {
            // A supported current-owner inventory is authoritative even when it
            // contains Unknown playback or no rows. Loading alone proves neither.
            self.recovery_media = None;
            return;
        }
        if let Some(display) = &self.recovery_media {
            if !display.matches_selection(state) {
                self.recovery_media = None;
            }
            return; // keep the same inert display through retries and loading
        }
        let Some(prior) = before.active_live().filter(|live| live.media.supported) else {
            return; // loading or a retained display cannot become a new source
        };
        let Some(peer) = &prior.peer else {
            return;
        };
        let Some(selection) = RecoveryMediaSelection::current(before) else {
            return;
        };
        if selection.link_id != prior.id || selection.peer_id != peer.id {
            return;
        }
        let mut display = RecoveryMediaDisplay {
            selection,
            source_session_id: prior.session_id.clone(),
            rows: Vec::new(),
        };
        if !display.matches_selection(state) {
            return;
        }
        for player in prior.media.players.iter().take(MAX_MEDIA_CONTROL_LAYOUTS) {
            let layout = self.media_control_layouts.get(&player.id).filter(|layout| {
                player.playback != MediaPlayback::Unknown || layout.matches_unknown_track(player)
            });
            let mut controls = [Vec::new(), Vec::new(), Vec::new()];
            if let Some(layout) = layout {
                for &(label, action) in &layout.actions {
                    let group = match action {
                        MediaAction::Previous | MediaAction::Rewind | MediaAction::SeekBackward => 0,
                        MediaAction::Play | MediaAction::Pause => 1,
                        _ => 2,
                    };
                    controls[group].push(label);
                }
            }
            let position_ms = layout.and_then(|layout| {
                if layout.unavailable {
                    layout.position_ms
                } else {
                    self.playback_clocks.get(&player.id).map(|clock| clock.at(now))
                        .or(layout.position_ms)
                }
            });
            display.rows.push(RecoveryMediaRow {
                // Valid wire names/titles already fit these limits; char caps also
                // bound malformed frontend data without splitting UTF-8.
                name: player.name.chars().take(64).collect(),
                title: player.title.as_deref().unwrap_or_default().chars().take(148).collect(),
                controls,
                // A current authoritative Unknown row without a matching validated
                // layout remains as text only; it cannot inherit an older item's faces.
                seek_shape: layout.is_some_and(|layout| layout.seekable),
                position_ms,
                duration_ms: layout.and_then(|layout| layout.duration_ms),
            });
        }
        if !display.rows.is_empty() {
            self.recovery_media = Some(display);
        }
    }

    pub(crate) fn recovery_media_rows(&self) -> Option<&[RecoveryMediaRow]> {
        self.recovery_media.as_ref()
            .filter(|display| display.matches_selection(&self.state)
                && !self.state.active_live().is_some_and(|live| {
                    display.selection.owns_live(live) && live.media.supported
                })
                && self.media_control_view.as_ref().is_none_or(|view| view.strong_count() > 0))
            .map(|display| display.rows.as_slice())
    }

    fn update_media_control_layouts(&mut self, before: &DaemonSnapshot, now: Instant) {
        let live = self.state.active_live().filter(|live| live.media.supported);
        let same_owner = live.is_some_and(|live| {
            before.active_live().is_some_and(|prior| {
                prior.session_id == live.session_id
                    && prior.id == live.id
                    && prior.peer.as_ref().map(|peer| &peer.id)
                        == live.peer.as_ref().map(|peer| &peer.id)
                    && prior.stats.peer == live.stats.peer
            })
        });
        let view_disposed = self.media_control_view.as_ref().is_some_and(|view| view.strong_count() == 0);
        if !same_owner || view_disposed {
            self.media_control_layouts.clear();
        }
        // A queued UI event must not survive an explicit unavailable row, removal,
        // or owner replacement. New input still consults current fields/capabilities.
        let media_target_current = |session_id: &str, player_id: u32| {
            same_owner
                && live.is_some_and(|live| {
                    live.session_id == session_id
                        && live.media.players.iter().any(|player| {
                            player.id == player_id && player.playback != MediaPlayback::Unknown
                        })
                })
        };
        self.actions.retain(|queued| {
            queued
                .media_target()
                .is_none_or(|(session_id, player_id)| media_target_current(session_id, player_id))
        });
        self.pending_media_admissions
            .retain(|_, (session_id, player_id)| media_target_current(session_id, *player_id));
        let Some(live) = live.filter(|_| !view_disposed) else {
            return;
        };
        self.media_control_layouts.retain(|id, _| {
            live.media.players.iter().any(|player| player.id == *id)
        });
        for player in &live.media.players {
            if player.playback == MediaPlayback::Unknown {
                if let Some(layout) = self.media_control_layouts.get_mut(&player.id) {
                    if !layout.matches_unknown_track(player) {
                        if layout.track_name == player.name && player.title.is_none() && player.seek_token.is_none() {
                            // At tiny widths the reservation follows this sample of the prior clock.
                            let position_ms = if layout.unavailable {
                                layout.position_ms
                            } else {
                                self.playback_clocks.get(&player.id)
                                    .map(|clock| clock.at(now))
                                    .or(layout.position_ms)
                            };
                            layout.retain_transport_only(position_ms);
                        } else {
                            self.media_control_layouts.remove(&player.id);
                        }
                        continue;
                    }
                }
                if let Some(layout) = self.media_control_layouts.get_mut(&player.id) {
                    if !layout.unavailable {
                        // Freeze once at admission of Unknown, before clock reconciliation.
                        // Repeated unavailable snapshots must never advance elapsed time.
                        if let Some(clock) = self.playback_clocks.get(&player.id) {
                            layout.position_ms = Some(clock.at(now));
                        }
                        layout.unavailable = true;
                    }
                }
            } else if self.media_control_layouts.contains_key(&player.id)
                || self.media_control_layouts.len() < MAX_MEDIA_CONTROL_LAYOUTS
            {
                self.media_control_layouts.insert(player.id, MediaControlLayout::from_known(player));
            }
        }
    }

    pub(crate) fn bind_media_control_view(&mut self, view: &Arc<()>) {
        let owner = Arc::downgrade(view);
        if self.media_control_view.as_ref().is_some_and(|prior| prior.ptr_eq(&owner)) {
            return;
        }
        self.media_control_view = Some(owner);
        self.media_control_layouts.clear();
        self.recovery_media = None;
        // A replacement painter may seed fresh known metadata, never old Unknown
        // geometry from a disposed view. No command or daemon state is changed.
        if let Some(live) = self.state.active_live().filter(|live| live.media.supported) {
            for player in live.media.players.iter()
                .filter(|player| player.playback != MediaPlayback::Unknown)
                .take(MAX_MEDIA_CONTROL_LAYOUTS)
            {
                self.media_control_layouts.insert(player.id, MediaControlLayout::from_known(player));
            }
        }
    }

    pub(crate) fn unavailable_media_layout(&self, player: &MediaPlayer) -> Option<&MediaControlLayout> {
        (player.playback == MediaPlayback::Unknown
            && self.media_control_view.as_ref().is_none_or(|view| view.strong_count() > 0))
            .then(|| self.media_control_layouts.get(&player.id))
            .flatten()
            .filter(|layout| layout.unavailable)
    }

    pub(crate) fn media_pending_feedback(&self) -> Option<&'static str> {
        let live = self.active_live()?;
        if self
            .pending_media_admissions
            .values()
            .any(|(session_id, _)| session_id == &live.session_id)
        {
            Some("Sending player command…")
        } else if !self.status_stale && live.media_action_status == MediaActionStatus::Pending {
            Some("Waiting for the player…")
        } else {
            None
        }
    }

    fn update_playback_clocks(&mut self, before: &DaemonSnapshot, now: Instant) {
        let clocks = &mut self.playback_clocks;
        let Some(live) = self.state.active_live().filter(|live| live.media.supported) else {
            clocks.clear();
            return;
        };
        let previous = before.active_live().filter(|prior| {
            prior.session_id == live.session_id
                && prior.id == live.id
                && prior.peer.as_ref().map(|peer| &peer.id)
                    == live.peer.as_ref().map(|peer| &peer.id)
                && prior.stats.peer == live.stats.peer
        });
        match previous {
            Some(prior) if prior.media == live.media => return,
            None => clocks.clear(),
            Some(_) => (),
        }
        clocks.retain(|id, _| {
            live.media
                .players
                .iter()
                .any(|player| player.id == *id && player.position_ms.is_some())
        });
        for player in &live.media.players {
            let Some(reported) = player.position_ms else {
                continue;
            };
            let prior = previous.and_then(|prior| {
                prior.media.players.iter().find(|prior| {
                    prior.id == player.id
                        && prior.title == player.title
                        && prior.duration_ms == player.duration_ms
                        && prior.seek_token == player.seek_token
                })
            });
            let matching =
                prior.and_then(|prior| clocks.get(&player.id).map(|clock| (prior, *clock)));
            let Some((prior, clock)) = matching else {
                clocks.insert(
                    player.id,
                    PlaybackClock::from_sample(player, reported, now, NORMAL_PLAYBACK_RATE),
                );
                continue;
            };
            let playing = player.playback == MediaPlayback::Playing;
            let was_playing = prior.playback == MediaPlayback::Playing;
            let mut next = PlaybackClock::from_sample(player, reported, now, clock.rate);
            if prior.position_ms == Some(reported) {
                if was_playing == playing {
                    continue;
                }
                // A pause or resume can arrive before the provider's next position observation.
                next.position_ms = clock.at(now);
                next.displayed_floor_ms = next.position_ms;
                next.limit_ms = clock.limit_ms;
            } else if was_playing && playing && !self.pending_seeks.contains_key(&player.id) {
                if let Some(previous) = prior.position_ms.filter(|&previous| previous < reported) {
                    let measured = clock.observe_rate(previous, reported, now);
                    if let Some((rate, sample)) = measured {
                        next = PlaybackClock::from_sample(player, reported, now, rate);
                        next.rate_sample = Some(sample);
                    }
                    let projected = clock.at(now);
                    let tolerance = if measured.is_some() {
                        MAX_PROGRESS_HOLD_MS
                    } else {
                        150
                    };
                    if projected.saturating_sub(reported) <= tolerance {
                        next.displayed_floor_ms =
                            projected.max(next.position_ms).min(next.limit_ms);
                    }
                }
            }
            clocks.insert(player.id, next);
        }
    }

    fn refresh_pending_seeks(&mut self, now: Instant) {
        let live = self.state.active_live();
        self.pending_seeks.retain(|&id, pending| {
            let Some(live) = live.filter(|live| live.session_id == pending.session_id) else {
                return false;
            };
            let Some(player) = live.media.players.iter().find(|player| player.id == id) else {
                return false;
            };
            let Some((token, reported, _)) = seek_window(player) else {
                return false;
            };
            if token != pending.track_token || now >= pending.until {
                return false;
            }
            let rate = self
                .playback_clocks
                .get(&id)
                .map_or(NORMAL_PLAYBACK_RATE, |clock| clock.rate);
            let played = if player.playback == MediaPlayback::Playing {
                now.saturating_duration_since(pending.submitted_at)
                    .as_millis() as u64
                    * rate
                    / NORMAL_PLAYBACK_RATE
            } else {
                0
            };
            let confirms_position = reported != pending.reported_ms
                && (pending
                    .position_ms
                    .saturating_sub(SEEK_CONFIRMATION_TOLERANCE_MS)
                    ..=pending
                        .position_ms
                        .saturating_add(played + SEEK_CONFIRMATION_TOLERANCE_MS))
                    .contains(&reported);
            if !confirms_position {
                return true;
            }
            self.playback_clocks
                .insert(id, PlaybackClock::from_sample(player, reported, now, rate));
            false
        });
    }

    // Keep the latest unsent slider value until the daemon is ready. Media and
    // navigation actions continue to dispatch normally.
    pub fn take_ready_actions(&mut self, busy: bool) -> Vec<QueuedAction> {
        if busy
            && !self.quit
            && self
                .actions
                .iter()
                .all(|action| action.preference_attempt.is_some())
        {
            return Vec::new();
        }
        self.take_actions()
    }

    pub fn take_actions(&mut self) -> Vec<QueuedAction> {
        std::mem::take(&mut self.actions)
    }

    #[cfg(test)]
    fn take_commands(&mut self) -> Vec<DaemonCommand> {
        self.take_actions()
            .into_iter()
            .map(|action| action.command)
            .collect()
    }
    pub fn take_service_actions(&mut self) -> Vec<ServiceAction> {
        std::mem::take(&mut self.service_actions)
    }

    pub fn sync_service_controls(&mut self, status: &ServiceStatus) {
        let controls = (
            status.controls_available(),
            status.enable_control_available(),
        );
        if self.service_controls != controls {
            self.service_controls = controls;
            if self.page == Page::Settings {
                self.keep_focus_valid();
            }
        }
    }

    pub fn show_error(&mut self, error: impl ToString) {
        self.notice = Some(Notice::Error(error.to_string()));
    }

    pub fn finish_direction_edit(&mut self, action: &QueuedAction) -> bool {
        let Some(attempt) = action.direction_attempt else {
            return false;
        };
        let before = self.direction_edits.len();
        self.direction_edits.retain(|edit| edit.attempt != attempt);
        self.direction_edits.len() != before
    }

    pub fn finish_codec_edit(&mut self, action: &QueuedAction) -> bool {
        let (
            Some(attempt),
            DaemonCommand::SetPeerCodecProfile {
                peer_id, incoming, ..
            },
        ) = (action.codec_attempt, &action.command)
        else {
            return false;
        };
        if self
            .codec_edits
            .get(&(peer_id.clone(), *incoming))
            .is_some_and(|(latest, _, _)| *latest == attempt)
        {
            self.codec_edits.remove(&(peer_id.clone(), *incoming));
            true
        } else {
            false
        }
    }

    fn refresh_codec_picker(&mut self) -> bool {
        let Some(Overlay::Picker(old)) = &self.overlay else {
            return false;
        };
        let field = match old.title {
            "Incoming codec" => Field::PeerReceiveCodec,
            "Incoming quality" => Field::PeerReceiveBitrate,
            "Incoming channels" => Field::PeerReceiveChannels,
            "Incoming Opus signal" => Field::PeerReceiveOpusSignal,
            "Outgoing codec" => Field::PeerSendCodec,
            "Outgoing quality" => Field::PeerSendBitrate,
            "Outgoing channels" => Field::PeerSendChannels,
            "Opus signal" => Field::PeerOpusSignal,
            _ => return false,
        };
        let Some(mut next) = self.picker(field) else {
            self.overlay = None;
            self.keep_focus_valid();
            return true;
        };
        let same_target = match (old.choices.first(), next.choices.first()) {
            (
                Some(Choice {
                    value:
                        Value::SendCodecPreference {
                            peer_id: old_peer,
                            owner: old_owner,
                            incoming: old_incoming,
                            preference: old_preference,
                        },
                    ..
                }),
                Some(Choice {
                    value:
                        Value::SendCodecPreference {
                            peer_id: new_peer,
                            owner: new_owner,
                            incoming: new_incoming,
                            preference: new_preference,
                        },
                    ..
                }),
            ) => {
                old_peer == new_peer
                    && old_owner == new_owner
                    && old_incoming == new_incoming
                    && (matches!(field, Field::PeerSendCodec | Field::PeerReceiveCodec)
                        || old_preference.codec == new_preference.codec)
            }
            _ => false,
        };
        if !same_target {
            self.overlay = None;
            self.keep_focus_valid();
            return true;
        }
        // Update authoritative choices without moving the user's keyboard cursor.
        next.index = old.index.min(next.choices.len().saturating_sub(1));
        let changed = old.original != next.original
            || old.choices.len() != next.choices.len()
            || old
                .choices
                .iter()
                .zip(&next.choices)
                .any(|(a, b)| a.value != b.value);
        self.overlay = Some(Overlay::Picker(next));
        changed
    }

    fn refresh_source_picker(&mut self) -> bool {
        let hidden = matches!(self.overlay, Some(Overlay::Help));
        let overlay = if hidden {
            &self.help_return
        } else {
            &self.overlay
        };
        let Some(Overlay::Picker(old)) = overlay else {
            return false;
        };
        if old.title != "Source" {
            return false;
        }
        let next = self.picker(Field::Capture).filter(|next| {
            // Pointer hits carry row indices. Keep the picker only while every
            // row still refers to the same source on the same target.
            old.choices.len() == next.choices.len()
                && old.choices.iter().zip(&next.choices).all(|(a, b)| {
                    match (&a.value, &b.value) {
                        (
                            Value::Capture {
                                peer_id,
                                link_id,
                                name,
                                ..
                            },
                            Value::Capture {
                                peer_id: new_peer,
                                link_id: new_link,
                                name: new_name,
                                ..
                            },
                        ) => peer_id == new_peer && link_id == new_link && name == new_name,
                        _ => false,
                    }
                })
        });
        let (overlay, changed) = match next {
            Some(mut next) => {
                next.index = old.index;
                let changed = old.original != next.original
                    || old.choices.iter().zip(&next.choices).any(|(a, b)| {
                        a.value != b.value || a.label != b.label || a.detail != b.detail
                    });
                (Some(Overlay::Picker(next)), changed)
            }
            None => (None, true),
        };
        if hidden {
            self.help_return = overlay;
        } else {
            self.overlay = overlay;
        }
        changed
    }

    pub fn finish_preference_edit(&mut self, action: &QueuedAction) -> bool {
        let Some(attempt) = action.preference_attempt else {
            return false;
        };
        let count = self.preference_edits.len();
        self.preference_edits.retain(|edit| edit.attempt != attempt);
        count != self.preference_edits.len()
    }

    pub fn wait_for_direction_confirmation(&mut self, action: &QueuedAction, now: Instant) -> bool {
        let Some(attempt) = action.direction_attempt else {
            return false;
        };
        let Some(edit) = self
            .direction_edits
            .iter_mut()
            .find(|edit| edit.attempt == attempt)
        else {
            return false;
        };
        edit.confirm_until = Some(now + DIRECTION_CONFIRMATION_WINDOW);
        true
    }

    pub fn expire_direction_confirmations(&mut self, now: Instant) -> bool {
        let before = self.direction_edits.len();
        self.direction_edits
            .retain(|edit| edit.confirm_until.is_none_or(|until| now < until));
        self.direction_edits.len() != before
    }

    pub(crate) fn finish_media_admission(&mut self, action: &QueuedAction) -> bool {
        action
            .media_attempt
            .is_some_and(|attempt| self.pending_media_admissions.remove(&attempt).is_some())
    }

    pub fn show_action_error(&mut self, action: QueuedAction, message: String) {
        if action.media_attempt.is_some() && !self.finish_media_admission(&action) {
            return;
        }
        if action.codec_attempt.is_some() {
            if !self.finish_codec_edit(&action) {
                return;
            }
            self.refresh_codec_picker();
        }
        if let Some(attempt) = action.preference_attempt {
            let count = self.preference_edits.len();
            self.preference_edits.retain(|edit| edit.attempt != attempt);
            if count == self.preference_edits.len() {
                return;
            }
        }
        if action.direction_attempt.is_some() && !self.finish_direction_edit(&action) {
            return;
        }
        if let (DaemonCommand::SeekMedia { player_id, .. }, Some(attempt)) =
            (&action.command, action.seek_attempt)
        {
            if self
                .pending_seeks
                .get(player_id)
                .is_some_and(|pending| pending.attempt == attempt)
            {
                self.pending_seeks.remove(player_id);
            }
        }
        match action.target {
            ActionTarget::Global => self.show_error(message),
            ActionTarget::Peer(Some(peer)) => {
                let connect_rejection = matches!(action.command, DaemonCommand::Connect { .. });
                if connect_rejection
                    && self
                        .state
                        .active_peer()
                        .is_some_and(|active| active.id == peer.id)
                {
                    return;
                }
                self.action_peer_notices.insert(
                    peer.id.clone(),
                    ActionPeerNotice {
                        notice: PeerNotice {
                            peer,
                            message: Notice::Error(message),
                        },
                        until: Instant::now() + PEER_NOTICE_WINDOW,
                        connect_rejection,
                    },
                );
            }
            ActionTarget::Peer(None) => {}
        }
    }

    pub fn peer_notices(&self) -> impl Iterator<Item = &PeerNotice> {
        let now = Instant::now();
        let daemon = self.state.peer_notice.as_ref().filter(move |notice| {
            self.action_peer_notices
                .get(&notice.peer.id)
                .is_none_or(|action| now >= action.until)
        });
        self.action_peer_notices
            .values()
            .filter(move |action| now < action.until)
            .map(|action| &action.notice)
            .chain(daemon)
    }

    pub fn capture_action(&self, command: DaemonCommand) -> QueuedAction {
        use DaemonCommand::*;
        let seek_attempt = match &command {
            SeekMedia {
                session_id,
                player_id,
                track_token,
                position_ms,
            } => self
                .pending_seeks
                .get(player_id)
                .filter(|pending| {
                    pending.session_id == *session_id
                        && pending.track_token == *track_token
                        && pending.position_ms == *position_ms
                })
                .map(|pending| pending.attempt),
            _ => None,
        };
        let peer = match &command {
            Connect { peer_id }
            | Forget { peer_id }
            | SetPeerSend { peer_id, .. }
            | SetPeerReceive { peer_id, .. }
            | SetPeerPlaybackGain { peer_id, .. }
            | SetPeerSendCodecPreference { peer_id, .. }
            | SetPeerCodecProfile { peer_id, .. }
            | SetPeerAudioPreference { peer_id, .. }
            | RetryPeerAudioPreferences { peer_id, .. }
            | SetSavedPeerAudio { peer_id, .. }
            | SetPeerInput { peer_id, .. } => self
                .selected_device()
                .into_iter()
                .chain(&self.peers)
                .chain(&self.known_peers)
                .find(|peer| peer.id == *peer_id),
            Respond { offer_id, .. } => self
                .pending
                .as_ref()
                .filter(|pending| pending.id == *offer_id)
                .map(|pending| &pending.device),
            Disconnect { link_id } => self
                .selected_link()
                .filter(|link| link.id == *link_id)
                .map(|link| &link.peer)
                .or_else(|| {
                    self.live
                        .as_ref()
                        .filter(|live| live.id == *link_id)
                        .and_then(|live| live.peer.as_ref())
                }),
            MediaAction { session_id, .. }
            | SeekMedia { session_id, .. }
            | RespondCapture { session_id, .. } => self
                .live
                .as_ref()
                .filter(|live| live.session_id == *session_id)
                .and_then(|live| live.peer.as_ref()),
            SetHeadphones(_) => self.selected_device(),
            RefreshPeers | SetOutput(_) | RefreshAudio => {
                return QueuedAction {
                    command,
                    target: ActionTarget::Global,
                    media_attempt: None,
                    seek_attempt,
                    direction_attempt: None,
                    preference_attempt: None,
                    codec_attempt: None,
                }
            }
        };
        QueuedAction {
            command,
            target: ActionTarget::Peer(peer.cloned()),
            media_attempt: None,
            seek_attempt,
            direction_attempt: None,
            preference_attempt: None,
            codec_attempt: None,
        }
    }

    pub fn nearby_refreshing(&self) -> bool {
        self.state.nearby_refreshing
            || self
                .manual_refresh_until
                .is_some_and(|end| end > Instant::now())
    }

    fn send(&mut self, command: DaemonCommand) {
        if let DaemonCommand::SetPeerCodecProfile {
            peer_id,
            incoming,
            owner,
            preference,
        } = &command
        {
            let peer_id = peer_id.clone();
            let preference = *preference;
            let incoming = *incoming;
            let owner = *owner;
            self.next_codec_attempt = self.next_codec_attempt.wrapping_add(1);
            let attempt = self.next_codec_attempt;
            let mut action = self.capture_action(command);
            action.codec_attempt = Some(attempt);
            if self.queue_action(action) {
                self.codec_edits
                    .insert((peer_id, incoming), (attempt, owner, preference));
            }
        } else {
            self.queue_action(self.capture_action(command));
        }
    }

    fn queue_action(&mut self, mut action: QueuedAction) -> bool {
        if !self.attached {
            self.show_error("Start the VOW daemon to use this control.");
            return false;
        }
        if self.status_stale && matches!(action.command, DaemonCommand::SeekMedia { .. }) {
            self.show_action_error(
                action,
                "VOW status is unavailable. Try this control again when it returns.".into(),
            );
            return false;
        }
        if let Some(selection) = RecoveryMediaSelection::current(&self.state)
            .filter(|selection| selection.invalidated_by(&action.command))
        {
            let session_id = self.state.live.as_ref().map(|live| live.session_id.clone())
                .filter(|id| !id.is_empty())
                .or_else(|| self.recovery_media.as_ref()
                    .map(|display| display.source_session_id.clone()).filter(|id| !id.is_empty()))
                .or_else(|| self.recovery_media_retired.as_ref()
                    .filter(|retired| retired.selection.matches(&self.state))
                    .and_then(|retired| retired.session_id.clone()));
            self.recovery_media = None;
            // Fence future seeding too, including after take_actions has drained
            // this request but its source/selection acknowledgement has not arrived.
            self.recovery_media_retired = Some(RecoveryMediaRetirement { selection, session_id });
        }
        if action.command == DaemonCommand::RefreshPeers && self.listening() {
            self.manual_refresh_until = Some(Instant::now() + NEARBY_SCAN_WINDOW);
        }
        if let ActionTarget::Peer(Some(peer)) = &action.target {
            self.action_peer_notices.remove(&peer.id);
        }
        if let Some((session_id, player_id)) = action.media_target() {
            self.next_media_attempt = self.next_media_attempt.wrapping_add(1);
            self.pending_media_admissions
                .insert(self.next_media_attempt, (session_id.to_owned(), player_id));
            action.media_attempt = Some(self.next_media_attempt);
        }
        self.notice = None;
        self.actions.push(action);
        true
    }

    pub fn hover_field(&mut self, field: Field) -> bool {
        if field == self.focus || !self.fields().contains(&field) {
            return false;
        }
        self.focus = field;
        self.body_scroll.follow = false;
        true
    }

    pub fn hover_choice(&mut self, index: usize) -> bool {
        if let Some(Overlay::Picker(picker)) = &mut self.overlay {
            if index < picker.choices.len() && index != picker.index {
                picker.index = index;
                self.overlay_scroll.follow = false;
                return true;
            }
        }
        false
    }

    pub fn tick(&mut self) -> bool {
        let now = Instant::now();
        let notices = self.action_peer_notices.len();
        self.action_peer_notices
            .retain(|_, action| now < action.until);
        let count = self.pending_seeks.len();
        self.pending_seeks.retain(|_, pending| now < pending.until);
        let refresh_ended = self.manual_refresh_until.is_some_and(|end| end <= now);
        if refresh_ended {
            self.manual_refresh_until = None;
        }
        if let Some(result) = self
            .github_opener
            .as_mut()
            .and_then(|child| child.try_wait().transpose())
        {
            self.github_opener = None;
            if !result.is_ok_and(|status| status.success()) {
                self.show_error(REPOSITORY_OPEN_ERROR);
                return true;
            }
        }
        refresh_ended
            || self.action_peer_notices.len() != notices
            || self.pending_seeks.len() != count
    }

    fn append_request_fields(&self, fields: &mut Vec<Field>) {
        if self.recovering.is_some() {
            return;
        }
        if let Some(pending) = &self.pending {
            if !self.approved && pending.direction == OfferDirection::Incoming {
                fields.extend([Field::Decline, Field::Accept]);
            } else if self.selected.is_none()
                || (self.page == Page::Settings && pending.direction == OfferDirection::Incoming)
            {
                fields.push(Field::Cancel);
            }
        }
    }

    pub fn fields(&self) -> Vec<Field> {
        match self.page {
            Page::Home => {
                let mut fields = vec![Field::Settings, Field::Connections];
                self.append_request_fields(&mut fields);
                fields.push(Field::Refresh);
                if self.selected_device().is_some() {
                    fields.push(Field::PeerAudio);
                }
                if self.live.is_some() || self.selected_link().is_some() {
                    fields.push(Field::Disconnect);
                }
                if self.capture_request.is_some() {
                    fields.extend([Field::DeclineCapture, Field::AgreeCapture]);
                }
                if let Some(live) = self
                    .live
                    .as_ref()
                    .filter(|live| self.recovering().is_none() && live.stats.peer.is_some()
                        && live.media.supported && self.recovery_media_rows().is_none())
                {
                    for player in &live.media.players {
                        if seek_window(player).is_some() {
                            fields.push(Field::Seek(player.id));
                        }
                        fields.extend(
                            media_actions(player)
                                .map(|(_, action)| Field::Media(player.id, action)),
                        );
                    }
                }
                if self.can_select_device() {
                    for (index, peer) in self.peers.iter().enumerate() {
                        if self.saved_device(&peer.id).is_some() {
                            fields.push(Field::SavedPeerAudio(index));
                        }
                        fields.push(Field::Peer(index));
                    }
                }
                fields
            }
            Page::Connections => {
                let mut fields = vec![Field::Home, Field::Settings];
                fields.extend((0..self.known_peers.len()).map(Field::Forget));
                fields
            }
            Page::PeerAudio => {
                let mut fields = vec![Field::Home, Field::PeerSend];
                if self.peer_audio_source_visible() {
                    fields.push(Field::Capture);
                }
                if self.peer_send_codec_preference().is_some() {
                    fields.extend([
                        Field::PeerSendCodec,
                        Field::PeerSendBitrate,
                        Field::PeerSendChannels,
                    ]);
                    if self
                        .peer_send_codec_preference()
                        .is_some_and(|p| p.codec == SendCodec::Opus)
                    {
                        fields.push(Field::PeerOpusSignal);
                    }
                }
                fields.push(Field::PeerReceive);
                if self.peer_incoming_codec_editable() {
                    fields.push(Field::PeerReceiveCodec);
                    if let Some(preference) = self.peer_codec_preference(true) {
                        fields.extend([Field::PeerReceiveBitrate, Field::PeerReceiveChannels]);
                        if preference.codec == SendCodec::Opus {
                            fields.push(Field::PeerReceiveOpusSignal);
                        }
                    }
                }
                if self.peer_playback_gain_percent().is_some() {
                    fields.push(Field::PeerPlaybackGain);
                }
                if self.peer_preference_owner().is_some() {
                    fields.push(Field::PlaybackPriority);
                    if self.peer_audio_preferences_failed() {
                        fields.push(Field::RetryAudioPreferences);
                    }
                }
                if self.peer_audio_headphones() {
                    fields.push(Field::Headphones);
                }
                if self.saved_audio_peer.is_none() && self.capture_request.is_some() {
                    fields.extend([Field::DeclineCapture, Field::AgreeCapture]);
                }
                fields
            }
            Page::Settings => {
                let mut fields = vec![Field::Home];
                let (can_run, can_enable) = self.service_controls;
                if can_run {
                    fields.push(Field::RunService);
                }
                if can_enable {
                    fields.push(Field::EnableService);
                }
                self.append_request_fields(&mut fields);
                fields.push(Field::Output);
                fields.push(Field::RefreshAudio);
                fields
            }
            Page::About => vec![Field::Home, Field::OpenGitHub],
        }
    }

    fn focus_after_request(&mut self, peer_id: &str) {
        if self.page == Page::Home {
            let focus = self
                .peers
                .iter()
                .position(|peer| peer.id == peer_id)
                .map_or(Field::Connections, Field::Peer);
            self.focus(focus);
        } else {
            self.keep_focus_valid();
        }
    }

    pub fn focus(&mut self, field: Field) {
        if field != Field::PlaybackPriority {
            self.cancel_preference();
        }
        self.focus = field;
        self.body_scroll.follow = true;
    }

    pub fn peer_audio_device(&self) -> Option<&Peer> {
        if let Some(peer_id) = self.saved_audio_peer.as_deref() {
            self.peers
                .iter()
                .find(|peer| peer.id == peer_id)
                .or_else(|| self.saved_device(peer_id))
        } else {
            self.selected_device()
        }
    }

    pub fn peer_audio_direction(&self) -> Direction {
        match self.saved_audio_peer.as_ref() {
            Some(peer_id) => self
                .saved_audio
                .get(peer_id)
                .map_or(Direction::Send, |audio| audio.direction),
            None => self.direction,
        }
    }

    fn peer_audio_target(&self) -> Option<(&str, Option<&str>)> {
        let peer_id = self.peer_audio_device()?.id.as_str();
        let link_id = if self.saved_audio_peer.is_some() {
            None
        } else {
            Some(self.state.audio_link_id()?)
        };
        Some((peer_id, link_id))
    }

    pub fn peer_audio_toggle_direction(&self) -> Direction {
        let direction = self.peer_audio_direction();
        let Some((peer_id, link_id)) = self.peer_audio_target() else {
            return direction;
        };
        self.direction_edits
            .iter()
            .filter(|edit| edit.matches(peer_id, link_id))
            .fold(direction, |direction, edit| {
                direction.with_route(edit.route, edit.enabled)
            })
    }

    pub fn peer_audio_source_visible(&self) -> bool {
        self.peer_audio_direction().capture() && self.peer_audio_toggle_direction().capture()
    }

    fn toggle_peer_audio_route(&mut self, route: AudioRoute) {
        let Some((peer_id, link_id)) = self.peer_audio_target() else {
            return;
        };
        let direction = self.peer_audio_toggle_direction();
        let enabled = match route {
            AudioRoute::Send => !direction.capture(),
            AudioRoute::Receive => !direction.playback(),
        };
        let peer_id = peer_id.to_owned();
        let link_id = link_id.map(str::to_owned);
        let command = if link_id.is_none() {
            DaemonCommand::SetSavedPeerAudio {
                peer_id: peer_id.clone(),
                edit: match route {
                    AudioRoute::Send => SavedAudioEdit::Send(enabled),
                    AudioRoute::Receive => SavedAudioEdit::Receive(enabled),
                },
            }
        } else {
            match route {
                AudioRoute::Send => DaemonCommand::SetPeerSend {
                    peer_id: peer_id.clone(),
                    enabled,
                },
                AudioRoute::Receive => DaemonCommand::SetPeerReceive {
                    peer_id: peer_id.clone(),
                    enabled,
                },
            }
        };
        self.next_direction_attempt = self.next_direction_attempt.wrapping_add(1);
        let attempt = self.next_direction_attempt;
        let mut action = self.capture_action(command);
        action.direction_attempt = Some(attempt);
        if self.queue_action(action) {
            self.direction_edits
                .retain(|edit| edit.route != route || !edit.matches(&peer_id, link_id.as_deref()));
            self.direction_edits.push(PendingDirectionEdit {
                peer_id,
                link_id,
                route,
                enabled,
                attempt,
                confirm_until: None,
            });
            self.refresh_source_picker();
        }
    }

    pub fn peer_send_codec_preference(&self) -> Option<SendCodecPreference> {
        self.peer_codec_preference(false)
    }

    pub fn peer_codec_preference(&self, incoming: bool) -> Option<SendCodecPreference> {
        self.codec_selection(incoming).flatten()
    }

    pub fn peer_incoming_codec_unset(&self) -> bool {
        matches!(self.codec_selection(true), Some(None))
    }

    // An available incoming field can have neither a saved choice nor a current observation.
    fn codec_selection(&self, incoming: bool) -> Option<Option<SendCodecPreference>> {
        let peer = self.peer_audio_device()?;
        self.saved_device(&peer.id)?;
        let direction = self.peer_audio_toggle_direction();
        if !(if incoming {
            direction.playback()
        } else {
            direction.capture()
        }) {
            return None;
        }
        self.peer_preference_owner()?;
        let view = self.state.saved_preferences.get(&peer.id)?;
        let local_sender = view.local_sender?;
        if local_sender > 1 {
            return None;
        }
        let sender = if incoming {
            1 - local_sender
        } else {
            local_sender
        };
        Some(
            self.codec_edits
                .get(&(peer.id.clone(), incoming))
                .map_or_else(
                    || {
                        let profile = view.desired.codec_profiles[usize::from(sender)];
                        if profile.revision == 0 && !incoming {
                            Some(self.state.send_codec_preference(&peer.id))
                        } else if profile.revision == 0 {
                            // An unset remote register is not a saved LC3 choice.
                            // Observe only the currently bound matching stream.
                            self.observed_receive_encoding()
                                .map(|encoding| SendCodecPreference { codec: encoding.codec, ..profile.preference })
                        } else {
                            Some(profile.preference)
                        }
                    },
                    |(_, _, preference)| Some(*preference),
                ),
        )
    }

    fn observed_receive_encoding(&self) -> Option<airbridge_core::ReceivedAudioEncoding> {
        let peer = self.peer_audio_device()?;
        let live = self.live.as_ref()?;
        if !self.direction.playback() || live.peer.as_ref()?.id != peer.id
            || live.stats.peer.is_none() || live.stats.remote_disconnected {
            return None;
        }
        live.stats.rx_audio_encoding
    }

    pub fn peer_receive_codec_status(&self) -> Option<String> {
        let encoding = self.observed_receive_encoding()?;
        let codec = match encoding.codec {
            SendCodec::Lc3 => "LC3",
            SendCodec::Opus => "Opus",
        };
        let channels = if encoding.channels == 1 {
            "mono"
        } else {
            "stereo"
        };
        Some(match encoding.bitrate_bps {
            Some(bitrate) => format!("Receiving {codec}, {channels}, {} kb/s", bitrate / 1000),
            None => format!("Receiving {codec}, {channels}"),
        })
    }

    pub fn peer_incoming_codec_editable(&self) -> bool {
        self.peer_receive_codec_note().is_none() && self.codec_selection(true).is_some()
    }

    pub fn peer_receive_codec_note(&self) -> Option<&'static str> {
        let peer = self.peer_audio_device()?;
        let _ = self.codec_selection(true)?;
        match self
            .live
            .as_ref()
            .filter(|live| live.peer.as_ref().is_some_and(|p| p.id == peer.id))
        {
            Some(live) if live.stats.peer.is_some() && live.codec_profiles_supported => None,
            Some(live) if live.stats.peer.is_some() => {
                Some("Incoming settings unavailable for this connection")
            }
            _ => Some("Connect to change incoming audio settings"),
        }
    }

    pub fn peer_send_codec_status(&self) -> Option<String> {
        let peer = self.peer_audio_device()?;
        self.peer_send_codec_preference()?;
        let live = self.live.as_ref()?;
        if !self.direction.capture() || live.peer.as_ref()?.id != peer.id {
            return None;
        }
        let (codec, bitrate) = live.stats.tx_audio_encoding?;
        Some(format!(
            "Sending {} · {} kb/s encoder target",
            match codec {
                SendCodec::Lc3 => "LC3",
                SendCodec::Opus => "Opus",
            },
            bitrate / 1000
        ))
    }

    pub fn peer_opus_signal_label(&self) -> Option<&'static str> {
        self.peer_codec_signal_label(false)
    }

    pub fn peer_codec_signal_label(&self, incoming: bool) -> Option<&'static str> {
        let preference = self.peer_codec_preference(incoming)?;
        (preference.codec == SendCodec::Opus).then_some(match preference.opus_signal {
            OpusSignal::Music => "Music",
            OpusSignal::Voice => "Voice",
            OpusSignal::Auto => "Auto",
        })
    }

    pub fn peer_send_codec_labels(&self) -> Option<(&'static str, String, &'static str)> {
        self.peer_codec_labels(false)
    }

    pub fn peer_codec_labels(
        &self,
        incoming: bool,
    ) -> Option<(&'static str, String, &'static str)> {
        let preference = self.peer_codec_preference(incoming)?;
        let (codec, bitrate, channels) = match preference.codec {
            SendCodec::Lc3 => ("LC3", preference.lc3_bitrate_kbps, preference.lc3_channels),
            SendCodec::Opus => (
                "Opus",
                preference.opus_bitrate_kbps,
                preference.opus_channels,
            ),
        };
        Some((
            codec,
            if bitrate == 0 {
                "Auto (adaptive)".into()
            } else {
                send_quality_label(bitrate)
            },
            match channels {
                SendChannels::Auto => "Auto",
                SendChannels::Mono => "Mono",
                SendChannels::Stereo => "Prefer stereo",
            },
        ))
    }

    pub fn peer_playback_gain_percent(&self) -> Option<u16> {
        let peer = self.peer_audio_device()?;
        self.saved_device(&peer.id)?;
        Some(self.saved_audio.get(&peer.id).map_or_else(
            normal_playback_gain_percent,
            PeerAudio::playback_gain_percent,
        ))
    }

    fn peer_audio_capture(&self, direction: Direction) -> &Option<String> {
        match self.saved_audio_peer.as_ref() {
            Some(peer_id) => self
                .saved_audio
                .get(peer_id)
                .map_or(&None, |audio| audio.source(direction)),
            None => self.selected_capture(direction),
        }
    }

    fn peer_priority_register(&self) -> Option<AudioPreferenceRegister> {
        let peer = self.peer_audio_device()?;
        self.saved_device(&peer.id)?;
        let view = self.saved_preferences.get(&peer.id).filter(|view| {
            view.owner != 0 && view.save_state != PeerPreferenceSaveState::Unavailable
        })?;
        Some(view.desired.protection)
    }

    fn peer_preference_owner(&self) -> Option<u64> {
        let peer = self.peer_audio_device()?;
        self.saved_device(&peer.id)?;
        self.saved_preferences
            .get(&peer.id)
            .filter(|view| view.save_state != PeerPreferenceSaveState::Unavailable)
            .map(|view| view.owner)
            .filter(|&owner| owner != 0)
    }

    pub fn peer_playback_priority(&self) -> Option<u8> {
        self.preference_draft
            .as_ref()
            .filter(|draft| self.preference_draft_current(draft))
            .map(|draft| draft.value)
            .or_else(|| {
                let peer = self.peer_audio_device()?;
                self.preference_edits
                    .iter()
                    .rev()
                    .find(|edit| edit.peer_id == peer.id)
                    .map(|edit| edit.value)
            })
            .or_else(|| self.peer_priority_register().map(|value| value.value))
    }

    pub fn peer_audio_preferences_pending(&self) -> bool {
        self.peer_audio_device()
            .and_then(|peer| self.saved_preferences.get(&peer.id))
            .is_some_and(|view| view.save_state == PeerPreferenceSaveState::Saving)
    }

    pub fn peer_audio_preferences_failed(&self) -> bool {
        self.peer_audio_device()
            .and_then(|peer| self.saved_preferences.get(&peer.id))
            .is_some_and(|view| view.save_state == PeerPreferenceSaveState::Failed)
    }

    pub fn peer_audio_preferences_unavailable(&self) -> bool {
        self.peer_audio_device()
            .and_then(|peer| self.saved_preferences.get(&peer.id))
            .is_some_and(|view| view.save_state == PeerPreferenceSaveState::Unavailable)
    }

    fn preference_draft_current(&self, draft: &PreferenceDraft) -> bool {
        self.page == Page::PeerAudio
            && self.overlay.is_none()
            && self
                .peer_audio_device()
                .is_some_and(|peer| peer.id == draft.peer_id)
            && self.peer_preference_owner() == Some(draft.owner)
    }

    fn current_priority_edit(&self) -> Option<PreferenceDraft> {
        if self.page != Page::PeerAudio || self.overlay.is_some() {
            return None;
        }
        Some(PreferenceDraft {
            peer_id: self.peer_audio_device()?.id.clone(),
            owner: self.peer_preference_owner()?,
            value: self.peer_playback_priority()?,
        })
    }

    pub fn begin_pointer_preference(&mut self, offset: u16, extent: u16) {
        if extent == 0 {
            return;
        }
        self.focus(Field::PlaybackPriority);
        self.cancel_seek();
        self.preference_draft = self.current_priority_edit();
        self.move_pointer_preference(offset, extent);
    }

    pub fn pointer_preference(&self) -> bool {
        self.preference_draft.is_some()
    }

    pub fn editing_control(&self) -> bool {
        self.seek.is_some() || self.preference_draft.is_some()
    }

    pub fn move_pointer_preference(&mut self, offset: u16, extent: u16) {
        if let Some(draft) = self.preference_draft.as_mut().filter(|_| extent > 0) {
            draft.value = ((u32::from(offset.min(extent)) * 100 + u32::from(extent) / 2)
                / u32::from(extent)) as u8;
        }
    }

    pub fn finish_pointer_preference(&mut self) {
        if let Some(draft) = self.preference_draft.take() {
            self.commit_preference(draft);
        }
    }

    pub fn cancel_preference(&mut self) {
        self.preference_draft = None;
    }

    pub fn cancel_control_edit(&mut self) {
        self.cancel_seek();
        self.cancel_preference();
    }

    fn commit_preference(&mut self, draft: PreferenceDraft) {
        if !self.preference_draft_current(&draft)
            || self.peer_playback_priority() == Some(draft.value)
        {
            return;
        }
        if let Some(previous) = self
            .preference_edits
            .iter()
            .find(|edit| edit.peer_id == draft.peer_id)
        {
            self.actions
                .retain(|action| action.preference_attempt != Some(previous.attempt));
        }
        self.next_preference_attempt = self.next_preference_attempt.wrapping_add(1);
        let attempt = self.next_preference_attempt;
        let mut action = self.capture_action(DaemonCommand::SetPeerAudioPreference {
            peer_id: draft.peer_id.clone(),
            field: AudioPreferenceField::Protection,
            value: draft.value,
            owner: draft.owner,
        });
        action.preference_attempt = Some(attempt);
        if self.queue_action(action) {
            self.preference_edits
                .retain(|edit| edit.peer_id != draft.peer_id);
            self.preference_edits.push(PendingPreferenceEdit {
                peer_id: draft.peer_id,
                owner: draft.owner,
                value: draft.value,
                attempt,
            });
        }
    }

    pub fn peer_audio_capture_label(&self) -> String {
        if self.saved_audio_peer.is_none() {
            return self.state.capture_selection_label();
        }
        let direction = self.peer_audio_direction();
        let selection = self.peer_audio_capture(direction);
        selection_label(
            selection.is_some(),
            self.resolve_capture(
                direction,
                selection,
                self.peer_audio_capture(Direction::Send).as_deref(),
            ),
        )
    }

    pub fn peer_audio_headphones(&self) -> bool {
        self.saved_audio_peer.is_none()
            && self.direction == Direction::Duplex
            && self.duplex_uses_microphone()
    }

    fn open_page(&mut self, page: Page) {
        self.cancel_control_edit();
        let previous = self.page;
        let saved_focus = if page != Page::PeerAudio {
            self.saved_audio_peer.take().and_then(|peer_id| {
                let index = self.peers.iter().position(|peer| peer.id == peer_id)?;
                (self.can_select_device() && self.saved_device(&peer_id).is_some())
                    .then_some(Field::SavedPeerAudio(index))
            })
        } else {
            None
        };
        if matches!(page, Page::Settings | Page::About) {
            self.dialog_parent = previous;
        }
        self.page = page;
        self.body_scroll.reset();
        self.focus(match (page, previous) {
            (Page::Home, Page::Connections) => Field::Connections,
            (Page::Home, Page::Settings) => Field::Settings,
            (Page::Home, Page::PeerAudio) if self.selected_device().is_some() => Field::PeerAudio,
            (Page::Home, Page::PeerAudio) => saved_focus.unwrap_or(Field::Refresh),
            (Page::Home, Page::About | Page::Home) => Field::Refresh,
            (Page::Settings, _) if self.pending.is_some() => {
                let fields = self.fields();
                [Field::Decline, Field::Cancel, Field::Disconnect]
                    .into_iter()
                    .find(|field| fields.contains(field))
                    .unwrap_or(Field::Output)
            }
            (Page::Connections, Page::Settings) => Field::Settings,
            (Page::Connections | Page::About, _) => Field::Home,
            (Page::Settings, _) => Field::Output,
            (Page::PeerAudio, _) => Field::PeerSend,
        });
    }

    fn go_back(&mut self) {
        let destination = match self.page {
            Page::Settings | Page::About => self.dialog_parent,
            _ => Page::Home,
        };
        self.open_page(destination);
    }

    fn keep_focus_valid(&mut self) {
        let fields = self.fields();
        if !fields.contains(&self.focus) {
            let fallback = match self.focus {
                Field::Media(player, MediaAction::Play) => Field::Media(player, MediaAction::Pause),
                Field::Media(player, MediaAction::Pause) => Field::Media(player, MediaAction::Play),
                _ => fields[0],
            };
            self.focus(if fields.contains(&fallback) {
                fallback
            } else {
                fields[0]
            });
        }
    }

    fn move_focus(&mut self, amount: isize) {
        let fields = self.fields();
        let index = fields
            .iter()
            .position(|field| *field == self.focus)
            .unwrap_or(0);
        let next = (index as isize + amount).rem_euclid(fields.len() as isize) as usize;
        self.focus(fields[next]);
    }

    fn move_header_focus(&mut self, key: KeyCode) {
        let (left, right) = match self.page {
            Page::Home => (Field::Settings, Field::Connections),
            Page::Connections => (Field::Home, Field::Settings),
            Page::PeerAudio | Page::Settings | Page::About => return,
        };
        match key {
            KeyCode::Left if self.focus == right => self.focus(left),
            KeyCode::Right if self.focus == left => self.focus(right),
            _ => {}
        }
    }

    fn open(&mut self, overlay: Overlay) {
        self.cancel_control_edit();
        self.overlay = Some(overlay);
        self.overlay_scroll.reset();
    }

    pub fn close_overlay(&mut self) {
        self.overlay = if matches!(self.overlay, Some(Overlay::Help)) {
            self.help_return.take()
        } else {
            None
        };
        self.overlay_scroll.reset();
        self.refresh_codec_picker();
        self.refresh_source_picker();
    }

    pub fn help(&mut self) {
        self.cancel_control_edit();
        if matches!(self.overlay, Some(Overlay::Help)) {
            self.close_overlay();
        } else {
            self.help_return = self.overlay.take();
            self.open(Overlay::Help);
        }
    }

    pub fn activate(&mut self, field: Field) {
        if field != Field::About {
            if !self.fields().contains(&field) {
                return;
            }
            self.focus(field);
        }
        self.cancel_control_edit();
        match field {
            Field::Home => self.go_back(),
            Field::Connections => self.open_page(Page::Connections),
            Field::Settings => self.open_page(Page::Settings),
            Field::PeerAudio => self.open_page(Page::PeerAudio),
            Field::SavedPeerAudio(index) => {
                self.saved_audio_peer = Some(self.peers[index].id.clone());
                self.open_page(Page::PeerAudio);
            }
            Field::About => {
                if matches!(self.page, Page::Home | Page::Connections) && self.overlay.is_none() {
                    self.open_page(Page::About);
                }
            }
            Field::OpenGitHub => self.open_repository(),
            Field::Refresh => self.send(DaemonCommand::RefreshPeers),
            Field::Capture
            | Field::Output
            | Field::PeerPlaybackGain
            | Field::PeerSendCodec
            | Field::PeerSendBitrate
            | Field::PeerSendChannels
            | Field::PeerOpusSignal
            | Field::PeerReceiveCodec
            | Field::PeerReceiveBitrate
            | Field::PeerReceiveChannels
            | Field::PeerReceiveOpusSignal => {
                if let Some(picker) = self.picker(field) {
                    self.open(Overlay::Picker(picker));
                }
            }

            Field::Headphones => self.send(DaemonCommand::SetHeadphones(!self.headphones)),
            Field::RefreshAudio => self.send(DaemonCommand::RefreshAudio),
            Field::Peer(index) => self.send(DaemonCommand::Connect {
                peer_id: self.peers[index].id.clone(),
            }),
            Field::Forget(index) => self.send(DaemonCommand::Forget {
                peer_id: self.known_peers[index].id.clone(),
            }),
            Field::PeerSend => self.toggle_peer_audio_route(AudioRoute::Send),
            Field::PeerReceive => self.toggle_peer_audio_route(AudioRoute::Receive),
            Field::Accept | Field::Decline | Field::Cancel => self.respond(field),
            Field::AgreeCapture | Field::DeclineCapture => {
                if let Some(request) = self.capture_request.as_ref() {
                    self.send(DaemonCommand::RespondCapture {
                        session_id: request.session_id.clone(),
                        request_id: request.request_id,
                        allow: field == Field::AgreeCapture,
                        with_headphones: self.direction.playback() && self.duplex_uses_microphone(),
                    });
                }
            }
            Field::Disconnect => self.disconnect(),
            Field::Media(player_id, action) => {
                if let Some(live) = &self.live {
                    let action = match action {
                        MediaAction::Play | MediaAction::Pause if !self.status_stale => {
                            MediaAction::PlayPause
                        }
                        action => action,
                    };
                    self.send(DaemonCommand::MediaAction {
                        session_id: live.session_id.clone(),
                        player_id,
                        action,
                    });
                }
            }
            Field::Seek(player_id) => self.begin_seek(player_id, false),
            Field::PlaybackPriority => {}
            Field::RetryAudioPreferences => {
                if let (Some(peer), Some(owner)) =
                    (self.peer_audio_device(), self.peer_preference_owner())
                {
                    self.send(DaemonCommand::RetryPeerAudioPreferences {
                        peer_id: peer.id.clone(),
                        owner,
                    });
                }
            }
            Field::RunService => self.service_actions.push(ServiceAction::ToggleRunning),
            Field::EnableService => self.service_actions.push(ServiceAction::ToggleEnabled),
        }
    }

    fn live_for_seek(&self) -> Option<&Live> {
        if self.status_stale || self.page != Page::Home || self.overlay.is_some() {
            return None;
        }
        self.active_live().filter(|live| live.media.supported && self.recovery_media_rows().is_none())
    }

    fn begin_seek(&mut self, player_id: u32, pointer: bool) {
        let now = Instant::now();
        self.seek = self.live_for_seek().and_then(|live| {
            let player = live
                .media
                .players
                .iter()
                .find(|player| player.id == player_id)?;
            let (track_token, position_ms, duration_ms) = seek_window(player)?;
            let position_ms = self
                .playback_clocks
                .get(&player_id)
                .map_or(position_ms, |clock| clock.at(now).min(duration_ms));
            let position_ms = self
                .pending_seeks
                .get(&player_id)
                .filter(|pending| {
                    pending.session_id == live.session_id
                        && pending.track_token == track_token
                        && now < pending.until
                })
                .map_or(position_ms, |pending| pending.position_ms.min(duration_ms));
            Some(SeekDraft {
                session_id: live.session_id.clone(),
                player_id,
                track_token,
                initial_ms: position_ms,
                position_ms,
                duration_ms,
                pointer,
            })
        });
    }

    pub fn begin_pointer_seek(&mut self, player_id: u32, offset: u16, extent: u16) {
        self.focus(Field::Seek(player_id));
        self.begin_seek(player_id, true);
        self.move_pointer_seek(offset, extent);
    }

    pub fn pointer_seek_player(&self) -> Option<u32> {
        self.seek
            .as_ref()
            .filter(|draft| draft.pointer)
            .map(|draft| draft.player_id)
    }

    pub fn move_pointer_seek(&mut self, offset: u16, extent: u16) {
        if let Some(draft) = self
            .seek
            .as_mut()
            .filter(|draft| draft.pointer && extent > 0)
        {
            draft.position_ms = ((u128::from(draft.duration_ms) * u128::from(offset.min(extent)))
                / u128::from(extent)) as u64;
        }
    }

    pub fn finish_pointer_seek(&mut self) {
        if self.pointer_seek_player().is_some() {
            self.commit_seek();
        }
    }

    pub fn cancel_seek(&mut self) {
        self.seek = None;
    }

    #[cfg(test)]
    fn seek_preview(&self, player_id: u32) -> Option<u64> {
        self.seek_preview_at(player_id, Instant::now())
    }

    fn seek_preview_at(&self, player_id: u32, now: Instant) -> Option<u64> {
        self.seek
            .as_ref()
            .filter(|draft| draft.player_id == player_id)
            .map(|draft| draft.position_ms)
            .or_else(|| {
                self.pending_seeks
                    .get(&player_id)
                    .filter(|pending| now < pending.until)
                    .map(|pending| pending.position_ms)
            })
    }

    pub fn media_position_at(
        &self,
        player: &MediaPlayer,
        now: Instant,
    ) -> (Option<u64>, Option<MediaAdvance>) {
        if player.playback == MediaPlayback::Unknown {
            return (self.unavailable_media_layout(player)
                .map_or(player.position_ms, |layout| layout.position_ms), None);
        }
        if let Some(position) = self.seek_preview_at(player.id, now) {
            return (Some(position), None);
        }
        let Some(clock) = self.playback_clocks.get(&player.id) else {
            return (player.position_ms, None);
        };
        let position = clock.at(now);
        (Some(position), clock.advance(now, position))
    }

    pub fn keyboard_seeking(&self) -> bool {
        self.seek.as_ref().is_some_and(|draft| !draft.pointer)
    }

    fn current_seek_window(&self, draft: &SeekDraft) -> Option<(u64, u64)> {
        let live = self
            .live_for_seek()
            .filter(|live| live.session_id == draft.session_id)?;
        let player = live
            .media
            .players
            .iter()
            .find(|player| player.id == draft.player_id)?;
        let (token, position, duration) = seek_window(player)?;
        (token == draft.track_token).then_some((position, duration))
    }

    fn commit_seek(&mut self) {
        let Some(draft) = self.seek.take() else {
            return;
        };
        let Some((reported_ms, duration)) = self.current_seek_window(&draft) else {
            return;
        };
        if draft.pointer || draft.position_ms != draft.initial_ms {
            let position_ms = draft.position_ms.min(duration);
            // Hold the submitted position through a delayed metadata snapshot.
            // Audio players report confirmation against their own clock, not a command ID.
            self.next_seek_attempt = self.next_seek_attempt.wrapping_add(1);
            let submitted_at = Instant::now();
            self.pending_seeks.insert(
                draft.player_id,
                PendingSeek {
                    attempt: self.next_seek_attempt,
                    session_id: draft.session_id.clone(),
                    track_token: draft.track_token,
                    position_ms,
                    reported_ms,
                    submitted_at,
                    until: submitted_at + SEEK_PREVIEW_WINDOW,
                },
            );
            self.send(DaemonCommand::SeekMedia {
                session_id: draft.session_id,
                player_id: draft.player_id,
                track_token: draft.track_token,
                position_ms,
            });
        }
    }

    fn respond(&mut self, field: Field) {
        let Some(pending) = &self.pending else {
            return;
        };
        let decision = match field {
            Field::Accept => Decision::Accept,
            Field::Decline => Decision::Decline,
            Field::Cancel => Decision::Cancel,
            _ => unreachable!(),
        };
        self.send(DaemonCommand::Respond {
            offer_id: pending.id.clone(),
            decision,
        });
    }

    fn disconnect(&mut self) {
        if let Some(link_id) = self
            .selected_link()
            .map(|link| &link.id)
            .or_else(|| self.live.as_ref().map(|live| &live.id))
        {
            self.send(DaemonCommand::Disconnect {
                link_id: link_id.clone(),
            });
        }
    }

    fn open_repository(&mut self) {
        if self.github_opener.is_some() {
            return;
        }
        match Command::new("xdg-open")
            .arg(REPOSITORY_URL)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(child) => self.github_opener = Some(child),
            Err(_) => self.notice = Some(Notice::Error(REPOSITORY_OPEN_ERROR.into())),
        }
    }

    fn picker(&self, field: Field) -> Option<Picker> {
        let (title, choices, current): (_, Vec<_>, _) = match field {
            Field::Capture => {
                if self.page != Page::PeerAudio || !self.peer_audio_source_visible() {
                    return None;
                }
                let (peer_id, link_id) = self.peer_audio_target()?;
                if link_id.is_none()
                    && (!self.can_select_device() || self.saved_device(peer_id).is_none())
                {
                    return None;
                }
                let direction = self.peer_audio_direction();
                let capture_value = |name| Value::Capture {
                    peer_id: peer_id.to_owned(),
                    link_id: link_id.map(str::to_owned),
                    name,
                    duplex: direction == Direction::Duplex,
                };
                (
                    "Source",
                    device_choices(
                        self.available_captures(direction),
                        self.auto_capture(
                            direction,
                            self.peer_audio_capture(Direction::Send).as_deref(),
                        ),
                        capture_value,
                    ),
                    capture_value(self.peer_audio_capture(direction).clone()),
                )
            }
            Field::Output => (
                "Output device",
                device_choices(
                    self.devices.outputs.iter(),
                    self.auto_output(),
                    Value::Output,
                ),
                Value::Output(self.output.clone()),
            ),
            Field::PeerSendCodec
            | Field::PeerSendBitrate
            | Field::PeerSendChannels
            | Field::PeerOpusSignal
            | Field::PeerReceiveCodec
            | Field::PeerReceiveBitrate
            | Field::PeerReceiveChannels
            | Field::PeerReceiveOpusSignal => {
                let incoming = matches!(
                    field,
                    Field::PeerReceiveCodec
                        | Field::PeerReceiveBitrate
                        | Field::PeerReceiveChannels
                        | Field::PeerReceiveOpusSignal
                );
                if incoming && !self.peer_incoming_codec_editable() {
                    return None;
                }
                let field = match field {
                    Field::PeerReceiveCodec => Field::PeerSendCodec,
                    Field::PeerReceiveBitrate => Field::PeerSendBitrate,
                    Field::PeerReceiveChannels => Field::PeerSendChannels,
                    Field::PeerReceiveOpusSignal => Field::PeerOpusSignal,
                    field => field,
                };
                let preference = match self.peer_codec_preference(incoming) {
                    Some(current) => current,
                    None if incoming && field == Field::PeerSendCodec => SendCodecPreference::default(),
                    None => return None,
                };
                let peer_id = self.peer_audio_device()?.id.clone();
                let owner = self.state.saved_preferences.get(&peer_id)?.owner;
                let value = |preference| Value::SendCodecPreference {
                    peer_id: peer_id.clone(),
                    incoming,
                    owner,
                    preference,
                };
                let mut choices = Vec::new();
                let title = match field {
                    Field::PeerSendCodec => {
                        for (codec, label) in [(SendCodec::Lc3, "LC3"), (SendCodec::Opus, "Opus")] {
                            let mut next = preference;
                            next.codec = codec;
                            choices.push(Choice {
                                value: value(next),
                                label: label.into(),
                                detail: String::new(),
                            });
                        }
                        "Outgoing codec"
                    }
                    Field::PeerSendBitrate => {
                        for bitrate in SEND_CODEC_BITRATES_KBPS {
                            let mut next = preference;
                            match next.codec {
                                SendCodec::Lc3 => next.lc3_bitrate_kbps = bitrate,
                                SendCodec::Opus => next.opus_bitrate_kbps = bitrate,
                            }
                            choices.push(Choice {
                                value: value(next),
                                label: if bitrate == 0 {
                                    "Auto (adaptive)".into()
                                } else {
                                    send_quality_label(bitrate)
                                },
                                detail: if bitrate == 0 {
                                    "Adjust to the connection".into()
                                } else {
                                    "Target; congestion may lower it".into()
                                },
                            });
                        }
                        "Outgoing quality"
                    }
                    Field::PeerOpusSignal => {
                        if preference.codec != SendCodec::Opus {
                            return None;
                        }
                        for (signal, label) in [
                            (OpusSignal::Music, "Music"),
                            (OpusSignal::Voice, "Voice"),
                            (OpusSignal::Auto, "Auto"),
                        ] {
                            let mut next = preference;
                            next.opus_signal = signal;
                            choices.push(Choice {
                                value: value(next),
                                label: label.into(),
                                detail: String::new(),
                            });
                        }
                        "Opus signal"
                    }
                    _ => {
                        for (channels, label) in [
                            (SendChannels::Auto, "Auto"),
                            (SendChannels::Mono, "Mono"),
                            (SendChannels::Stereo, "Prefer stereo"),
                        ] {
                            let mut next = preference;
                            match next.codec {
                                SendCodec::Lc3 => next.lc3_channels = channels,
                                SendCodec::Opus => next.opus_channels = channels,
                            }
                            choices.push(Choice {
                                value: value(next),
                                label: label.into(),
                                detail: String::new(),
                            });
                        }
                        "Outgoing channels"
                    }
                };
                let title = if incoming {
                    match title {
                        "Outgoing codec" => "Incoming codec",
                        "Outgoing quality" => "Incoming quality",
                        "Outgoing channels" => "Incoming channels",
                        _ => "Incoming Opus signal",
                    }
                } else {
                    title
                };
                (title, choices, value(preference))
            }
            Field::PeerPlaybackGain => {
                let percent = self.peer_playback_gain_percent()?;
                let peer_id = &self.peer_audio_device()?.id;
                let value = |percent| Value::PlaybackGain {
                    peer_id: peer_id.clone(),
                    percent,
                };
                let choices = (normal_playback_gain_percent()..=PLAYBACK_GAIN_MAX_PERCENT as u16)
                    .filter(|step| *step == percent || step % 10 == 0)
                    .map(|percent| Choice {
                        value: value(percent),
                        label: format!("{percent}%"),
                        detail: if percent == normal_playback_gain_percent() {
                            "Original level".into()
                        } else {
                            String::new()
                        },
                    })
                    .collect();
                ("Playback boost", choices, value(percent))
            }
            _ => return None,
        };
        let original = if field == Field::PeerReceiveCodec && self.peer_incoming_codec_unset() {
            None
        } else {
            choices.iter().position(|choice| choice.value == current)
        };
        Some(Picker {
            title,
            index: original.unwrap_or(0),
            original,
            choices,
        })
    }

    pub fn choose(&mut self, index: usize) {
        self.refresh_source_picker();
        let Some(Overlay::Picker(picker)) = &self.overlay else {
            return;
        };
        if index >= picker.choices.len() {
            return;
        }
        let Some(Overlay::Picker(mut picker)) = self.overlay.take() else {
            unreachable!();
        };
        let command = match picker.choices.swap_remove(index).value {
            Value::Capture {
                peer_id,
                name,
                duplex,
                link_id: None,
            } => DaemonCommand::SetSavedPeerAudio {
                peer_id,
                edit: SavedAudioEdit::Source { name, duplex },
            },
            Value::Capture {
                peer_id,
                name,
                duplex,
                link_id: Some(_),
            } => DaemonCommand::SetPeerInput {
                peer_id,
                name,
                duplex,
            },
            Value::PlaybackGain { peer_id, percent } => {
                DaemonCommand::SetPeerPlaybackGain { peer_id, percent }
            }
            Value::SendCodecPreference {
                peer_id,
                incoming,
                owner,
                preference,
            } => {
                // Help and delayed daemon replies may outlive the original picker.
                // Validate the target now and edit only the option the user selected.
                if self
                    .peer_audio_device()
                    .is_none_or(|peer| peer.id != peer_id)
                {
                    return;
                }
                if incoming && !self.peer_incoming_codec_editable() {
                    return;
                }
                if self
                    .state
                    .saved_preferences
                    .get(&peer_id)
                    .is_none_or(|view| view.owner != owner)
                {
                    return;
                }
                let mut current = match self.peer_codec_preference(incoming) {
                    Some(current) => current,
                    None if incoming && picker.title == "Incoming codec" => SendCodecPreference::default(),
                    None => return,
                };
                match picker.title {
                    "Outgoing codec" | "Incoming codec" => current.codec = preference.codec,
                    "Outgoing quality" | "Incoming quality"
                        if current.codec == preference.codec =>
                    {
                        match current.codec {
                            SendCodec::Lc3 => {
                                current.lc3_bitrate_kbps = preference.lc3_bitrate_kbps
                            }
                            SendCodec::Opus => {
                                current.opus_bitrate_kbps = preference.opus_bitrate_kbps
                            }
                        }
                    }
                    "Outgoing channels" | "Incoming channels"
                        if current.codec == preference.codec =>
                    {
                        match current.codec {
                            SendCodec::Lc3 => current.lc3_channels = preference.lc3_channels,
                            SendCodec::Opus => current.opus_channels = preference.opus_channels,
                        }
                    }
                    "Opus signal" | "Incoming Opus signal" if current.codec == SendCodec::Opus => {
                        current.opus_signal = preference.opus_signal
                    }
                    _ => return,
                }
                DaemonCommand::SetPeerCodecProfile {
                    peer_id,
                    incoming,
                    owner,
                    preference: current,
                }
            }
            Value::Output(name) => DaemonCommand::SetOutput(name),
        };
        self.send(command);
    }

    fn adjust_playback_priority(&mut self, key: KeyCode) -> bool {
        let Some(mut draft) = self.current_priority_edit() else {
            return false;
        };
        draft.value = match key {
            KeyCode::Left => draft.value.saturating_sub(1),
            KeyCode::Right => draft.value.saturating_add(1).min(100),
            KeyCode::PageDown => draft.value.saturating_sub(10),
            KeyCode::PageUp => draft.value.saturating_add(10).min(100),
            KeyCode::Home => 0,
            KeyCode::End => 100,
            _ => return false,
        };
        self.commit_preference(draft);
        true
    }

    pub fn key(&mut self, key: KeyEvent) {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            self.quit = true;
            return;
        }
        if matches!(key.code, KeyCode::F(1) | KeyCode::Char('?')) {
            self.help();
            return;
        }
        if self.pointer_preference() {
            self.cancel_preference();
            if key.code == KeyCode::Esc {
                return;
            }
        }
        if self.focus == Field::PlaybackPriority && self.adjust_playback_priority(key.code) {
            return;
        }
        if self.keyboard_seeking() {
            let draft = self.seek.as_mut().unwrap();
            let step = (draft.duration_ms / 20).clamp(1_000, 10_000);
            match key.code {
                KeyCode::Left => draft.position_ms = draft.position_ms.saturating_sub(step),
                KeyCode::Right => {
                    draft.position_ms = draft
                        .position_ms
                        .saturating_add(step)
                        .min(draft.duration_ms)
                }
                KeyCode::Home => draft.position_ms = 0,
                KeyCode::End => draft.position_ms = draft.duration_ms,
                KeyCode::Enter | KeyCode::Char(' ') => self.commit_seek(),
                KeyCode::Esc => self.cancel_seek(),
                KeyCode::Tab | KeyCode::BackTab => {
                    self.cancel_seek();
                    self.move_focus(if key.code == KeyCode::Tab { 1 } else { -1 });
                }
                KeyCode::Char('q') => self.quit = true,
                _ => {}
            }
            return;
        }
        if self.pointer_seek_player().is_some() {
            self.cancel_seek();
            if key.code == KeyCode::Esc {
                return;
            }
        }
        if let Some(overlay) = &mut self.overlay {
            if key.code == KeyCode::Esc {
                self.close_overlay();
                return;
            }
            match overlay {
                Overlay::Help => match key.code {
                    KeyCode::Up => self.overlay_scroll.shift(-1),
                    KeyCode::Down => self.overlay_scroll.shift(1),
                    KeyCode::PageUp => self.overlay_scroll.shift(-8),
                    KeyCode::PageDown => self.overlay_scroll.shift(8),
                    KeyCode::Enter | KeyCode::Char('q') => self.close_overlay(),
                    _ => {}
                },
                Overlay::Picker(picker) => {
                    if matches!(key.code, KeyCode::Enter | KeyCode::Char(' ')) {
                        let index = picker.index;
                        self.choose(index);
                    } else {
                        let horizontal_navigation = self.page == Page::Settings
                            || matches!(
                                picker.title,
                                "Outgoing codec"
                                    | "Outgoing quality"
                                    | "Outgoing channels"
                                    | "Opus signal"
                                    | "Incoming codec"
                                    | "Incoming quality"
                                    | "Incoming channels"
                                    | "Incoming Opus signal"
                            );
                        let direction = match key.code {
                            KeyCode::Left if horizontal_navigation => KeyCode::Up,
                            KeyCode::Right if horizontal_navigation => KeyCode::Down,
                            code => code,
                        };
                        picker.index = match direction {
                            KeyCode::Up | KeyCode::BackTab => picker.index.saturating_sub(1),
                            KeyCode::Down | KeyCode::Tab => {
                                (picker.index + 1).min(picker.choices.len() - 1)
                            }
                            KeyCode::PageUp => picker.index.saturating_sub(5),
                            KeyCode::PageDown => (picker.index + 5).min(picker.choices.len() - 1),
                            KeyCode::Home => 0,
                            KeyCode::End => picker.choices.len() - 1,
                            _ => return,
                        };
                        self.overlay_scroll.follow = true;
                    }
                }
            }
            return;
        }
        match key.code {
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Char('d')
                if self.page == Page::Home
                    && (self.live.is_some() || self.selected_link().is_some()) =>
            {
                self.disconnect()
            }
            KeyCode::Char('a' | 'A') => self.activate(Field::About),
            KeyCode::Esc if self.page != Page::Home => self.go_back(),
            KeyCode::Esc if self.fields().contains(&Field::Cancel) => self.activate(Field::Cancel),
            KeyCode::Left if self.page == Page::Settings => self.move_focus(-1),
            KeyCode::Right if self.page == Page::Settings => self.move_focus(1),
            KeyCode::Left | KeyCode::Right => self.move_header_focus(key.code),
            KeyCode::Tab | KeyCode::Down => self.move_focus(1),
            KeyCode::BackTab | KeyCode::Up => self.move_focus(-1),
            KeyCode::PageUp => self.body_scroll.shift(-8),
            KeyCode::PageDown => self.body_scroll.shift(8),
            KeyCode::Enter | KeyCode::Char(' ') => self.activate(self.focus),
            _ => {}
        }
    }
}

#[derive(Clone, Copy)]
struct PendingRouteAck {
    request_id: u64,
    // An enabled endpoint reports its native outcome when it settles. A
    // disable or consent decision already has a final result to deliver.
    result: Option<AudioRouteResult>,
}

struct AudioLink {
    view: Live,
    diagnostics: AudioDiagnostics,
    worker: Option<Worker>,
    route_problem: Option<&'static str>,
    route: Route,
    _media: Option<crate::media::LocalMedia>,
    remote_players: crate::media::remote::RemotePlayers,
    media_presentation: crate::media::remote::Presentation,
    media_peer_revision: Option<u64>,
    session: Arc<Session>,
    connection_deadline: Instant,
    has_connected: bool,
    audio_route_synced: bool,
    deferred_routes: [Option<AudioRouteRequest>; 2],
    route_acks: [Option<PendingRouteAck>; 2],
    soft_recovery_deadline: Option<Instant>,
}

impl AudioLink {
    fn set_media_peer_revision(&mut self, revision: Option<u64>) {
        if self.media_peer_revision != revision {
            self.remote_players = Default::default();
            self.media_presentation = Default::default();
            self.media_peer_revision = revision;
        }
    }

    fn audio_warning(&self) -> Option<&str> {
        self.view.audio_error.as_deref().or(self.route_problem)
    }

    fn has_audio_route(&self, route: AudioRoute) -> bool {
        self.worker.is_some()
            && match route {
                AudioRoute::Send => self.route.capture.is_some(),
                AudioRoute::Receive => self.route.playback.is_some(),
            }
    }

    fn audio_route_running(&self, route: AudioRoute) -> bool {
        self.worker
            .as_ref()
            .is_some_and(|worker| worker.route_running(route))
    }

    fn complete_route_acks(&mut self) {
        for route in [AudioRoute::Send, AudioRoute::Receive] {
            let index = route_index(route);
            let Some(ack) = self.route_acks[index] else {
                continue;
            };
            if self.session.is_audio_route_request_current(ack.request_id) {
                let result = if let Some(result) = ack.result {
                    result
                } else if !self.has_audio_route(route)
                    || self
                        .worker
                        .as_ref()
                        .is_some_and(|worker| worker.route_failed(route))
                {
                    AudioRouteResult::Rejected
                } else if self.audio_route_running(route) {
                    AudioRouteResult::Applied
                } else {
                    continue;
                };
                self.route_acks[index] = Some(PendingRouteAck {
                    result: Some(result),
                    ..ack
                });
                self.session
                    .complete_audio_route_request(ack.request_id, result);
            }
            // A disconnect can occur between the current check and completion.
            // Keep the delivered ID until its result is recorded, expires, or
            // is replaced. It will not be redelivered on a same-epoch retry.
            if !self.session.is_audio_route_request_pending(ack.request_id) {
                self.route_acks[index] = None;
            }
        }
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct PeerAudio {
    direction: Direction,
    #[serde(default)]
    send_explicitly_off: bool,
    #[serde(default)]
    receive_explicitly_off: bool,
    capture: Option<String>,
    duplex_capture: Option<String>,
    #[serde(default = "normal_playback_gain_percent")]
    playback_gain_percent: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    send_codec_preference: Option<SendCodecPreference>,
}

fn normal_playback_gain_percent() -> u16 {
    PLAYBACK_GAIN_MIN_PERCENT as u16
}

fn supported_playback_gain_percent(percent: u16) -> bool {
    (PLAYBACK_GAIN_MIN_PERCENT..=PLAYBACK_GAIN_MAX_PERCENT).contains(&u32::from(percent))
}

impl Default for PeerAudio {
    fn default() -> Self {
        Self {
            direction: Direction::Send,
            send_explicitly_off: false,
            receive_explicitly_off: false,
            capture: None,
            duplex_capture: None,
            playback_gain_percent: normal_playback_gain_percent(),
            send_codec_preference: None,
        }
    }
}

impl PeerAudio {
    fn explicitly_off(&self, route: AudioRoute) -> bool {
        match route {
            AudioRoute::Send => self.send_explicitly_off,
            AudioRoute::Receive => self.receive_explicitly_off,
        }
    }

    fn remember_route(&mut self, route: AudioRoute, enabled: bool) {
        self.direction = self.direction.with_route(route, enabled);
        match route {
            AudioRoute::Send => self.send_explicitly_off = !enabled,
            AudioRoute::Receive => self.receive_explicitly_off = !enabled,
        }
    }

    fn playback_gain_percent(&self) -> u16 {
        if supported_playback_gain_percent(self.playback_gain_percent) {
            self.playback_gain_percent
        } else {
            normal_playback_gain_percent()
        }
    }

    fn source(&self, direction: Direction) -> &Option<String> {
        if direction == Direction::Duplex {
            &self.duplex_capture
        } else {
            &self.capture
        }
    }

    fn set_source(&mut self, duplex: bool, name: Option<String>) {
        if duplex {
            self.duplex_capture = name;
        } else {
            self.capture = name;
        }
    }
}

fn read_audio_setting<T: serde::de::DeserializeOwned + Default>(path: &Path) -> io::Result<T> {
    match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) if file.metadata()?.is_file() => {
            let mut data = Vec::new();
            file.take(MAX_AUDIO_PREFERENCES_BYTES + 1)
                .read_to_end(&mut data)?;
            if data.len() as u64 > MAX_AUDIO_PREFERENCES_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Saved audio settings are too large.",
                ));
            }
            Ok(serde_json::from_slice(&data)?)
        }
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Saved audio settings are not a regular file.",
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(T::default()),
        Err(error) => Err(error),
    }
}

fn write_audio_setting(path: &Path, value: &impl Serialize) -> io::Result<()> {
    static NEXT_FILE: AtomicU64 = AtomicU64::new(0);
    let serial = NEXT_FILE.fetch_add(1, Ordering::Relaxed);
    let temporary = path.with_extension(format!("{}.{}.tmp", std::process::id(), serial));
    let data = serde_json::to_vec(value)?;
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)?;
    let result = (|| {
        output.write_all(&data)?;
        output.sync_all()?;
        fs::rename(&temporary, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result?;
    if let Some(directory) = path.parent() {
        let _ = File::open(directory).and_then(|file| file.sync_all());
    }
    Ok(())
}

#[derive(Default)]
struct PeerDirections {
    path: Option<PathBuf>,
    values: BTreeMap<String, PeerAudio>,
    unreadable: bool,
}

impl PeerDirections {
    fn read(path: PathBuf) -> io::Result<Self> {
        let mut values: BTreeMap<String, PeerAudio> = read_audio_setting(&path)?;
        for audio in values.values_mut() {
            if audio.send_codec_preference.is_some_and(|preference| preference.validate().is_err()) {
                // An invalid record is not a saved codec choice. Leave it unset
                // so the preferred default applies without migrating an invented choice.
                audio.send_codec_preference = None;
            }
        }
        Ok(Self {
            path: Some(path),
            values,
            unreadable: false,
        })
    }

    fn load(path: PathBuf) -> (Self, Option<io::Error>) {
        match Self::read(path) {
            Ok(preferences) => (preferences, None),
            Err(error) => (
                Self {
                    unreadable: true,
                    ..Self::default()
                },
                Some(error),
            ),
        }
    }

    fn get(&self, peer_id: &str) -> PeerAudio {
        self.values
            .get(peer_id)
            .cloned()
            .unwrap_or_else(|| self.default_audio())
    }

    fn default_audio(&self) -> PeerAudio {
        let mut audio = PeerAudio::default();
        if self.unreadable {
            audio.direction = Direction::Paused;
        }
        audio
    }

    fn save(&mut self, values: BTreeMap<String, PeerAudio>) -> io::Result<()> {
        if values == self.values {
            return Ok(());
        }
        if let Some(path) = &self.path {
            write_audio_setting(path, &values)?;
        }
        self.values = values;
        Ok(())
    }

    fn update(
        &mut self,
        peer_id: &str,
        known: &[Peer],
        update: impl FnOnce(&mut PeerAudio),
    ) -> io::Result<()> {
        let mut values = self.values.clone();
        values.retain(|id, _| id == peer_id || known.iter().any(|peer| &peer.id == id));
        let default_audio = self.default_audio();
        let audio = values
            .entry(peer_id.to_owned())
            .or_insert_with(|| default_audio.clone());
        update(audio);
        if *audio == default_audio {
            values.remove(peer_id);
        }
        self.save(values)
    }
}

struct PendingActivePeerWrite {
    peer: Option<String>,
    retry_at: Instant,
}

struct ConnectionIntent {
    view: SelectedLink,
    initiator: bool,
    remembered: bool,
    accepted_by_both: bool,
    retry_at: Option<Instant>,
    retry_delay: Duration,
    last_nearby_retry: Option<Instant>,
    connected_since: Option<Instant>,
    route_requests: [Option<PeerRouteRequest>; 2],
}

#[derive(Clone, Copy)]
struct PeerRouteRequest {
    enabled: bool,
    deadline: Instant,
    progress: PeerRouteProgress,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PeerRouteProgress {
    Queued,
    Submitted,
    Finished(AudioRouteStatus),
}

impl PeerRouteRequest {
    fn observe(&mut self, status: AudioRouteStatus, replacing_socket: bool) {
        if self.progress != PeerRouteProgress::Submitted {
            return;
        }
        self.progress = match status {
            AudioRouteStatus::Pending if !replacing_socket => return,
            AudioRouteStatus::Pending | AudioRouteStatus::Disconnected => PeerRouteProgress::Queued,
            // An idle native slot can mean its epoch changed after a terminal result.
            // Only an explicitly interrupted request can be retried.
            status => PeerRouteProgress::Finished(status),
        };
    }

    fn status(self) -> AudioRouteStatus {
        match self.progress {
            PeerRouteProgress::Queued | PeerRouteProgress::Submitted => AudioRouteStatus::Pending,
            PeerRouteProgress::Finished(status) => status,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum IncomingOfferAction {
    Ignore,
    Receive,
    Busy,
    RecoveryUnavailable,
}

impl ConnectionIntent {
    fn new(id: String, peer: Peer, initiator: bool, remembered: bool) -> Self {
        Self {
            view: SelectedLink {
                id,
                peer,
                audio_warning: None,
            },
            initiator,
            remembered,
            accepted_by_both: false,
            retry_at: None,
            retry_delay: FIRST_RECOVERY_RETRY,
            last_nearby_retry: None,
            connected_since: None,
            route_requests: [None; 2],
        }
    }

    fn schedule(&mut self, now: Instant, grace: Duration) {
        self.connected_since = None;
        let stagger = if self.initiator {
            Duration::ZERO
        } else {
            FIRST_RECOVERY_RETRY
        };
        self.retry_at = Some(now + grace + self.retry_delay + stagger);
        self.retry_delay = (self.retry_delay * 2).min(MAX_RECOVERY_RETRY);
    }

    fn connected(&mut self, now: Instant) {
        self.retry_at = None;
        let since = *self.connected_since.get_or_insert(now);
        if now.saturating_duration_since(since) >= STABLE_LINK_WINDOW {
            self.retry_delay = FIRST_RECOVERY_RETRY;
        }
    }

    fn peer_available_at(&mut self, ready: Instant) {
        if let Some(deadline) = &mut self.retry_at {
            let allowed = self
                .last_nearby_retry
                .map_or(ready, |last| ready.max(last + FIRST_RECOVERY_RETRY));
            *deadline = (*deadline).min(allowed);
        }
    }
}

/// Owns discovery, the audio link and route selection for the daemon's lifetime.
#[derive(Default)]
pub struct Engine {
    discovery_changed: Arc<AtomicBool>,
    control_wake: Option<crate::wake::Wake>,
    state: DaemonSnapshot,
    discovery: Option<Discovery>,
    next_discovery_refresh: Option<Instant>,
    nearby_refresh_until: Option<Instant>,
    live: Option<AudioLink>,
    desired: Option<ConnectionIntent>,
    scan: Option<JoinHandle<io::Result<Devices>>>,
    scan_again: bool,
    scan_manual: bool,
    last_audio_scan: Option<Instant>,
    peer_notice_until: Option<Instant>,
    peer_directions: PeerDirections,
    preferences: preference_engine::PeerPreferences,
    pairing_directory: Option<PathBuf>,
    persisted_active_peer: Option<String>,
    pending_active_peer_write: Option<PendingActivePeerWrite>,
    active_peer_restore_retry: Option<Instant>,
    #[cfg(test)]
    terminal_link_diagnostics: Vec<String>,
    // One worker survives live-link replacements; a blocked filesystem cannot
    // accumulate detached workers across reconnects.
    pub(crate) remote_artwork: crate::media::remote_artwork::ArtworkCache,
    pub(crate) remote_helper: crate::media::remote_helper::HelperLifecycle,
}

impl Engine {
    pub fn new(control_wake: crate::wake::Wake) -> Self {
        let mut engine = pairing_directory()
            .map(Self::with_audio_preferences)
            .unwrap_or_default();
        engine.control_wake = Some(control_wake);
        engine.refresh_discovery(Instant::now());
        engine.refresh_audio(false);
        engine
    }

    fn with_audio_preferences(directory: PathBuf) -> Self {
        let mut engine = Self::default();
        let (preferences, error) = PeerDirections::load(directory.join("peer-audio.json"));
        engine.peer_directions = preferences;
        engine.preferences =
            preference_engine::PeerPreferences::load(directory.join("peer-preferences.json"));
        match read_audio_setting(&directory.join("output-device.json")) {
            Ok(name) => engine.state.output = name,
            Err(error) => {
                engine.state.output_unreadable = true;
                engine.state.notice = Some(Notice::Error(format!(
                    "Could not read the saved output device. {error}"
                )));
            }
        }
        engine.pairing_directory = Some(directory);
        if let Some(error) = error {
            engine.state.notice = Some(Notice::Error(format!(
                "Could not read saved audio directions. {error}"
            )));
        }
        engine
    }

    fn remember_established_peer(&mut self, peer_id: &str) -> io::Result<()> {
        if self.desired.as_ref().is_some_and(|desired| {
            desired.accepted_by_both && desired.remembered && desired.view.peer.id == peer_id
        }) && self.state.known_peers.iter().any(|peer| peer.id == peer_id)
        {
            self.update_active_peer(Some(peer_id), Instant::now())?;
        }
        Ok(())
    }

    fn restore_active_peer(&mut self, now: Instant) -> io::Result<()> {
        let Some(directory) = &self.pairing_directory else {
            return Ok(());
        };
        let selection = crate::connection_intent_store::load(directory).and_then(|selection| {
            if selection.is_none() {
                // Discovery opened this pairing directory. Its disappearance is not a cancellation.
                fs::metadata(directory)?;
            }
            Ok(selection)
        });
        self.active_peer_restore_retry = None;
        let selection = selection.inspect_err(|error| {
            if error.kind() != io::ErrorKind::InvalidData
                && error.raw_os_error() != Some(libc::ELOOP)
            {
                self.active_peer_restore_retry = Some(now + ACTIVE_PEER_STORAGE_RETRY);
            }
        })?;
        let Some(peer_id) = selection else {
            return Ok(());
        };
        self.persisted_active_peer = Some(peer_id.clone());
        // Trust the saved pairing identity, never a name or nearby advertisement.
        let Some(peer) = self
            .state
            .known_peers
            .iter()
            .find(|peer| peer.id == peer_id)
            .cloned()
        else {
            return self.update_active_peer(None, now);
        };
        if self.desired.is_some() || self.live.is_some() || self.state.pending.is_some() {
            return Ok(());
        }
        let started = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let link_id = format!("resume-{}-{started}", std::process::id());
        self.select_peer_audio(&peer_id);
        let mut desired = ConnectionIntent::new(link_id, peer, false, true);
        // A restart may resume the peer’s existing intent, never submit a new manual offer.
        desired.accepted_by_both = true;
        desired.schedule(now, Duration::ZERO);
        if self.state.peers.iter().any(|nearby| nearby.id == peer_id) {
            desired.peer_available_at(now);
        }
        self.desired = Some(desired);
        Ok(())
    }

    fn retry_active_peer_restore(&mut self, now: Instant) -> bool {
        if self.state.pending.is_some()
            || !self.active_peer_restore_retry.is_some_and(|due| now >= due)
        {
            return false;
        }
        if self.restore_active_peer(now).is_ok()
            && matches!(&self.state.notice, Some(Notice::Error(message)) if message.starts_with(ACTIVE_PEER_RESTORE_ERROR))
        {
            self.state.notice = None;
        }
        true
    }

    fn update_active_peer(&mut self, peer: Option<&str>, now: Instant) -> io::Result<()> {
        let unresolved = self.active_peer_restore_retry.take().is_some();
        let Some(directory) = &self.pairing_directory else {
            return Ok(());
        };
        if peer.is_some()
            && self.pending_active_peer_write.is_none()
            && self.persisted_active_peer.as_deref() == peer
        {
            return Ok(());
        }
        let result = if unresolved && peer.is_none() {
            // A missing pairing directory cannot confirm deletion of its unread marker.
            crate::connection_intent_store::save_in_existing_directory(directory, peer)
        } else {
            crate::connection_intent_store::save(directory, peer)
        };
        if result.is_ok() {
            self.persisted_active_peer = peer.map(str::to_owned);
            self.pending_active_peer_write = None;
        } else {
            // Keep only the latest requested value. A late write for a failed link
            // can never supersede a subsequent cancellation or successful link.
            self.pending_active_peer_write = Some(PendingActivePeerWrite {
                peer: peer.map(str::to_owned),
                retry_at: now + ACTIVE_PEER_STORAGE_RETRY,
            });
        }
        result
    }

    fn retry_active_peer_write(&mut self, now: Instant) {
        if self
            .pending_active_peer_write
            .as_ref()
            .is_some_and(|write| now >= write.retry_at)
        {
            let _ = self.flush_active_peer_write(now);
        }
    }

    pub(crate) fn flush_active_peer_write(&mut self, now: Instant) -> io::Result<()> {
        if let Some(write) = self.pending_active_peer_write.take() {
            // An earlier failure may have happened after rename. Force another sync.
            self.persisted_active_peer = None;
            self.update_active_peer(write.peer.as_deref(), now)?;
        }
        Ok(())
    }

    fn commit_local_cancellation(&mut self) -> io::Result<()> {
        let previous = self.pending_active_peer_write.take();
        let prior_restore = self.active_peer_restore_retry;
        if let Err(error) = self.update_active_peer(None, Instant::now()) {
            // The command failed and the live selection remains actionable.
            self.pending_active_peer_write = previous;
            self.active_peer_restore_retry = prior_restore;
            return Err(error);
        }
        Ok(())
    }

    fn finish_prior_selection(&mut self) -> io::Result<()> {
        if self.active_peer_restore_retry.is_some() {
            return self.commit_local_cancellation();
        }
        if self.desired.is_none() && self.pending_active_peer_write.is_some() {
            self.update_active_peer(None, Instant::now())?;
        }
        Ok(())
    }

    pub fn snapshot(&self) -> DaemonSnapshot {
        let mut snapshot = self.state.clone();
        snapshot.saved_audio = snapshot
            .known_peers
            .iter()
            .map(|peer| (peer.id.clone(), self.peer_directions.get(&peer.id)))
            .collect();
        snapshot.saved_preferences = self.preference_views();
        snapshot.listening = self.discovery.is_some();
        snapshot.nearby_refreshing = self
            .nearby_refresh_until
            .is_some_and(|end| end > Instant::now());
        snapshot.scanning = self.scan_manual && self.scan.is_some();
        snapshot.live = self.live.as_ref().map(|live| {
            let mut view = live.view.clone();
            if view.media_action_status == MediaActionStatus::Pending {
                // A player can confirm or reject the command between daemon ticks.
                view.refresh_media(&live.session);
            }
            view.audio_error = live.audio_warning().map(str::to_owned);
            if view.stats.peer.is_some() {
                if live.audio_route_running(AudioRoute::Receive) {
                    view.receive_latency = Some(live.session.latest_presentation_snapshot());
                }
                if live.audio_route_running(AudioRoute::Send) {
                    view.send_latency = Some(live.session.latest_peer_presentation_snapshot());
                }
            }
            view
        });
        snapshot.capture_request = snapshot.capture_request.filter(|request| {
            self.live.as_ref().is_some_and(|live| {
                live.view.stats.peer.is_some()
                    && live.view.session_id == request.session_id
                    && live
                        .session
                        .is_audio_route_request_current(request.request_id)
            })
        });
        snapshot.recovering = self
            .desired
            .as_ref()
            .filter(|desired| desired.retry_at.is_some())
            .map(|desired| desired.view.clone());
        snapshot.selected = self
            .desired
            .as_ref()
            .filter(|desired| desired.retry_at.is_none())
            .map(|desired| desired.view.clone());
        snapshot
    }

    pub fn set_virtual_output(&mut self, status: VirtualOutputStatus) {
        if self.state.virtual_output != status {
            let ready = status == VirtualOutputStatus::Ready;
            self.state.virtual_output = status;
            if ready {
                self.refresh_audio(false);
            }
        }
    }

    pub fn apply(&mut self, command: DaemonCommand) -> io::Result<()> {
        let confirmed = self.confirmed_duplex_endpoints();
        match command {
            DaemonCommand::RefreshPeers => {
                self.refresh_discovery(Instant::now());
                return Ok(());
            }
            DaemonCommand::Connect { peer_id } => return self.offer(&peer_id),
            DaemonCommand::Forget { peer_id } => return self.forget(&peer_id),
            DaemonCommand::Respond { offer_id, decision } => {
                return self.respond(&offer_id, decision)
            }
            DaemonCommand::Disconnect { link_id } => {
                let current = self
                    .desired
                    .as_ref()
                    .map(|desired| &desired.view.id)
                    .or_else(|| self.live.as_ref().map(|link| &link.view.id));
                if current != Some(&link_id) {
                    return Err(stale_action("That connection has already ended."));
                }
                return self.disconnect();
            }
            DaemonCommand::MediaAction {
                session_id,
                player_id,
                action,
            } => {
                let Some(live) = self
                    .live
                    .as_mut()
                    .filter(|live| live.view.session_id == session_id)
                else {
                    return Err(stale_action("That media session has already ended."));
                };
                self.state.notice = None;
                live.session.request_media_action(player_id, action)?;
                live.view.refresh_media(&live.session);
                return Ok(());
            }
            DaemonCommand::SeekMedia {
                session_id,
                player_id,
                track_token,
                position_ms,
            } => {
                let Some(live) = self
                    .live
                    .as_mut()
                    .filter(|live| live.view.session_id == session_id)
                else {
                    return Err(stale_action("That media session has already ended."));
                };
                self.state.notice = None;
                live.session.request_media_seek(
                    player_id,
                    MediaSeek {
                        track_token,
                        position_ms,
                    },
                )?;
                live.view.refresh_media(&live.session);
                return Ok(());
            }
            DaemonCommand::RefreshAudio => {
                self.state.notice = None;
                self.refresh_audio(true);
                return Ok(());
            }
            DaemonCommand::SetPeerSend { peer_id, enabled } => {
                return self.set_local_route(&peer_id, AudioRoute::Send, enabled);
            }
            DaemonCommand::SetPeerReceive { peer_id, enabled } => {
                return self.set_local_route(&peer_id, AudioRoute::Receive, enabled);
            }
            DaemonCommand::SetPeerPlaybackGain { peer_id, percent } => {
                return self.set_peer_playback_gain(&peer_id, percent);
            }
            DaemonCommand::SetPeerCodecProfile {
                peer_id,
                incoming,
                owner,
                preference,
            } => {
                return self.set_peer_codec_profile(&peer_id, owner, incoming, preference);
            }
            DaemonCommand::SetPeerSendCodecPreference {
                peer_id,
                preference,
            } => {
                return self.set_peer_send_codec_preference(&peer_id, preference);
            }
            DaemonCommand::SetPeerAudioPreference {
                peer_id,
                field,
                value,
                owner,
            } => {
                return self.set_peer_audio_preference(&peer_id, owner, field, value);
            }
            DaemonCommand::RetryPeerAudioPreferences { peer_id, owner } => {
                return self.retry_peer_audio_preferences(&peer_id, owner);
            }
            DaemonCommand::SetSavedPeerAudio { peer_id, edit } => {
                return self.set_saved_peer_audio(&peer_id, edit);
            }
            DaemonCommand::SetPeerInput {
                peer_id,
                name,
                duplex,
            } => {
                self.set_input(&peer_id, name, duplex)?;
            }
            DaemonCommand::RespondCapture {
                session_id,
                request_id,
                allow,
                with_headphones,
            } => {
                return self.respond_capture(&session_id, request_id, allow, with_headphones);
            }
            DaemonCommand::SetOutput(name) => {
                if name.as_ref().is_some_and(|name| {
                    !self
                        .state
                        .devices
                        .outputs
                        .iter()
                        .any(|device| &device.name == name)
                }) {
                    return Err(stale_action("That output device is no longer available."));
                }
                if let Some(directory) = &self.pairing_directory {
                    write_audio_setting(&directory.join("output-device.json"), &name)?;
                }
                self.state.output = name;
                self.state.output_unreadable = false;
            }
            DaemonCommand::SetHeadphones(confirmed) => {
                if self.state.direction != Direction::Duplex || !self.state.duplex_uses_microphone()
                {
                    return Err(stale_action(
                        "Headphone confirmation is only needed when sending microphone audio while receiving.",
                    ));
                }
                self.state.headphones = confirmed;
                self.apply_audio_route();
                return Ok(());
            }
        }
        self.state.notice = None;
        self.apply_audio_change(confirmed);
        Ok(())
    }

    fn remember_peer_route(
        &mut self,
        peer_id: &str,
        route: AudioRoute,
        enabled: bool,
    ) -> io::Result<()> {
        if !self.desired_peer(peer_id) {
            return Err(stale_action("That device is no longer selected."));
        }
        if self.peer_directions.unreadable {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Could not read the saved audio settings.",
            ));
        }
        self.peer_directions
            .update(peer_id, &self.state.known_peers, |audio| {
                audio.remember_route(route, enabled);
            })
    }

    fn apply_live_peer_route(&mut self, route: AudioRoute, enabled: bool, with_headphones: bool) {
        let direction = self.direction_with(route, enabled);
        self.select_direction(direction);
        if with_headphones && direction == Direction::Duplex {
            self.state.headphones = true;
        }
        self.state.notice = None;
        self.apply_audio_route();
    }

    fn peer_route_start_is_allowed(
        &self,
        peer_id: &str,
        route: AudioRoute,
        intent: AudioRouteIntent,
    ) -> bool {
        intent != AudioRouteIntent::StartLive
            || (!self.peer_directions.unreadable
                && !self.peer_directions.get(peer_id).explicitly_off(route))
    }

    fn apply_peer_route_intent(
        &mut self,
        peer_id: &str,
        route: AudioRoute,
        intent: AudioRouteIntent,
        with_headphones: bool,
    ) -> io::Result<()> {
        if !self.desired_peer(peer_id) || !self.peer_route_start_is_allowed(peer_id, route, intent)
        {
            return Err(stale_action("That audio route is no longer available."));
        }
        let enabled = intent.enabled();
        let saved = if intent.is_remembered() {
            self.remember_peer_route(peer_id, route, enabled)
        } else {
            Ok(())
        };
        if saved.is_ok() || !enabled {
            self.apply_live_peer_route(route, enabled, with_headphones);
        }
        saved
    }

    fn set_local_route(
        &mut self,
        peer_id: &str,
        route: AudioRoute,
        enabled: bool,
    ) -> io::Result<()> {
        self.remember_peer_route(peer_id, route, enabled)?;
        self.apply_live_peer_route(route, enabled, false);
        // A local edit supersedes a peer change we received but haven't applied.
        if let Some(request) = self
            .live
            .as_mut()
            .filter(|live| {
                live.view
                    .peer
                    .as_ref()
                    .is_some_and(|peer| peer.id == peer_id)
            })
            .and_then(|live| live.deferred_routes[route_index(route)].take())
        {
            self.finish_peer_route(
                request.request_id,
                route,
                request.intent.enabled(),
                enabled == request.intent.enabled(),
            );
        }
        if let Some(request) = self.state.capture_request.as_ref().filter(|request| {
            route == AudioRoute::Send
                && self.live.as_ref().is_some_and(|live| {
                    live.view.session_id == request.session_id
                        && live
                            .view
                            .peer
                            .as_ref()
                            .is_some_and(|peer| peer.id == peer_id)
                        && live
                            .session
                            .is_audio_route_request_pending(request.request_id)
                })
        }) {
            // The edit above is the user's own Send choice. Retire the earlier
            // prompt even offline; its result can only reach the original epoch.
            self.finish_peer_route(request.request_id, AudioRoute::Send, true, enabled);
            self.state.capture_request = None;
        }
        let remote_route = opposite_route(route);
        if let Some(desired) = &mut self.desired {
            desired.route_requests[route_index(remote_route)] = Some(PeerRouteRequest {
                enabled,
                deadline: Instant::now() + PEER_ROUTE_REQUEST_WINDOW,
                progress: PeerRouteProgress::Queued,
            });
            if let Some(wake) = &self.control_wake {
                // Disabling an endpoint, or selecting an already settled one,
                // need not produce a native worker event.
                wake.notify();
            }
        }
        Ok(())
    }

    fn set_peer_send_codec_preference(
        &mut self,
        peer_id: &str,
        preference: SendCodecPreference,
    ) -> io::Result<()> {
        if let Some(owner) = self
            .preference_views()
            .get(peer_id)
            .map(|view| view.owner)
            .filter(|owner| *owner != 0)
        {
            return self.set_peer_codec_profile(peer_id, owner, false, preference);
        }
        if self.state.saved_device(peer_id).is_none() {
            return Err(stale_action("That saved device is no longer available."));
        }
        if self.peer_directions.unreadable {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Could not read the saved audio settings.",
            ));
        }
        preference.validate()?;
        self.peer_directions
            .update(peer_id, &self.state.known_peers, |audio| {
                audio.send_codec_preference = Some(preference);
            })?;
        if let Some(live) = self.live.as_ref().filter(|live| {
            live.view
                .peer
                .as_ref()
                .is_some_and(|peer| peer.id == peer_id)
        }) {
            live.session.set_send_codec_preference(preference)?;
        }
        Ok(())
    }

    fn set_peer_playback_gain(&mut self, peer_id: &str, percent: u16) -> io::Result<()> {
        if self.state.saved_device(peer_id).is_none() {
            return Err(stale_action("That saved device is no longer available."));
        }
        if !supported_playback_gain_percent(percent) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "Playback boost must be between {PLAYBACK_GAIN_MIN_PERCENT}% and {PLAYBACK_GAIN_MAX_PERCENT}%."
                ),
            ));
        }
        if self.peer_directions.unreadable {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Could not read the saved audio settings.",
            ));
        }
        self.peer_directions
            .update(peer_id, &self.state.known_peers, |audio| {
                audio.playback_gain_percent = percent;
            })?;
        if let Some(live) = self.live.as_ref().filter(|live| {
            self.desired_peer(peer_id)
                && live
                    .view
                    .peer
                    .as_ref()
                    .is_some_and(|peer| peer.id == peer_id)
        }) {
            live.session.set_playback_gain_percent(u32::from(percent));
        }
        Ok(())
    }

    fn direction_with(&self, route: AudioRoute, enabled: bool) -> Direction {
        self.state.direction.with_route(route, enabled)
    }

    fn set_saved_peer_audio(&mut self, peer_id: &str, edit: SavedAudioEdit) -> io::Result<()> {
        if self.state.saved_device(peer_id).is_none() {
            return Err(stale_action("That saved device is no longer available."));
        }
        if self.desired_peer(peer_id)
            || self
                .state
                .pending
                .as_ref()
                .is_some_and(|pending| pending.device.id == peer_id)
            || self
                .live
                .as_ref()
                .and_then(|live| live.view.peer.as_ref())
                .is_some_and(|peer| peer.id == peer_id)
        {
            return Err(stale_action(
                "That device is connecting. Reopen Audio controls.",
            ));
        }
        let direction = self.peer_directions.get(peer_id).direction;
        if let SavedAudioEdit::Source { name, duplex } = &edit {
            self.validate_input(direction, name.as_deref(), *duplex)?;
        }
        self.peer_directions
            .update(peer_id, &self.state.known_peers, |audio| match edit {
                SavedAudioEdit::Send(enabled) => {
                    audio.remember_route(AudioRoute::Send, enabled);
                }
                SavedAudioEdit::Receive(enabled) => {
                    audio.remember_route(AudioRoute::Receive, enabled);
                }
                SavedAudioEdit::Source { name, duplex } => audio.set_source(duplex, name),
            })
    }

    fn select_peer_audio(&mut self, peer_id: &str) {
        let audio = self.peer_directions.get(peer_id);
        self.state.capture = audio.capture;
        self.state.duplex_capture = audio.duplex_capture;
        self.select_direction(audio.direction);
    }

    fn respond_capture(
        &mut self,
        session_id: &str,
        request_id: u64,
        allow: bool,
        with_headphones: bool,
    ) -> io::Result<()> {
        let Some(intent) = self
            .state
            .capture_request
            .as_ref()
            .filter(|request| request.session_id == session_id && request.request_id == request_id)
            .and_then(|request| request.intent)
        else {
            return Err(stale_action("That audio request has already ended."));
        };
        let Some(live) = self.live.as_ref().filter(|live| {
            live.view.session_id == session_id
                && live.session.is_audio_route_request_current(request_id)
        }) else {
            return Err(stale_action("That audio request has already ended."));
        };
        let peer_id = live
            .view
            .peer
            .as_ref()
            .ok_or_else(|| stale_action("That device is no longer selected."))?
            .id
            .clone();
        if allow
            && self.state.direction.playback()
            && self.state.duplex_uses_microphone()
            && !with_headphones
        {
            return Err(stale_action(
                "Audio direction changed. Confirm headphones to allow sending.",
            ));
        }
        self.state.capture_request = None;
        let applied = if allow {
            self.apply_peer_route_intent(&peer_id, AudioRoute::Send, intent, with_headphones)
        } else {
            Ok(())
        };
        self.finish_peer_route(request_id, AudioRoute::Send, true, allow && applied.is_ok());
        applied
    }

    fn finish_peer_route(
        &mut self,
        request: u64,
        route: AudioRoute,
        enabled: bool,
        accepted: bool,
    ) {
        let Some(live) = self.live.as_mut() else {
            return;
        };
        let result = match (accepted, enabled) {
            (true, true) if live.has_audio_route(route) => None,
            (true, false) => Some(AudioRouteResult::Applied),
            _ => Some(AudioRouteResult::Rejected),
        };
        live.route_acks[route_index(route)] = Some(PendingRouteAck {
            request_id: request,
            result,
        });
        live.complete_route_acks();
    }

    fn select_direction(&mut self, direction: Direction) {
        if self.state.direction != direction {
            self.state.headphones = false;
            self.state.direction = direction;
        }
    }

    fn forget(&mut self, peer_id: &str) -> io::Result<()> {
        let forgotten_peer = self
            .state
            .known_peers
            .iter()
            .find(|peer| peer.id == peer_id)
            .cloned()
            .ok_or_else(|| stale_action("That saved device is no longer available."))?;
        let discovery = self
            .discovery
            .as_ref()
            .ok_or_else(|| stale_action("VOW discovery is unavailable."))?;
        discovery.forget(peer_id)?;
        self.state.known_peers = discovery.known_devices();
        let mut cleared = Ok(());
        if self.desired_peer(peer_id) {
            // The pairing is already gone; its live transport must always end.
            cleared = self.update_active_peer(None, Instant::now());
            self.finish_local_disconnect();
        } else if let Some(pending) = &self.state.pending {
            if pending.device.id == peer_id {
                self.clear_connection();
            }
        }
        let mut values = self.peer_directions.values.clone();
        values.remove(peer_id);
        let saved = self.peer_directions.save(values);
        self.peer_directions.values.remove(peer_id);
        let preferences_saved = self.forget_peer_preferences(&forgotten_peer);
        self.clear_peer_notice(peer_id);
        cleared.and(saved).and(preferences_saved)
    }

    fn set_input(&mut self, peer_id: &str, name: Option<String>, duplex: bool) -> io::Result<()> {
        if !self.desired_peer(peer_id) {
            return Err(stale_action(
                "Audio direction changed. Reopen the input selector.",
            ));
        }
        self.validate_input(self.state.direction, name.as_deref(), duplex)?;
        self.peer_directions
            .update(peer_id, &self.state.known_peers, |audio| {
                audio.set_source(duplex, name.clone());
            })?;
        if duplex {
            self.state.duplex_capture = name;
        } else {
            self.state.capture = name;
        }
        Ok(())
    }

    fn validate_input(
        &self,
        direction: Direction,
        name: Option<&str>,
        duplex: bool,
    ) -> io::Result<()> {
        if !direction.capture() || duplex != (direction == Direction::Duplex) {
            return Err(stale_action(
                "Audio direction changed. Reopen the input selector.",
            ));
        }
        if name.is_some_and(|name| {
            !self
                .state
                .available_captures(direction)
                .any(|device| device.name == name)
        }) {
            return Err(stale_action("That input source is no longer available."));
        }
        Ok(())
    }

    pub fn tick(&mut self) -> bool {
        let now = Instant::now();
        self.retry_active_peer_write(now);
        let retried_restore = self.retry_active_peer_restore(now);
        let notice_expired = self.peer_notice_until.is_some_and(|until| now >= until);
        if notice_expired {
            self.state.peer_notice = None;
            self.peer_notice_until = None;
        }
        let mut changed = self
            .next_discovery_refresh
            .is_some_and(|deadline| now >= deadline)
            && self.refresh_discovery(now);
        changed |= notice_expired || retried_restore;
        let audio_refresh_interval = if self.live.is_some()
            && self.state.direction.capture()
            && self.state.selected_capture(self.state.direction).is_none()
            && self.state.virtual_output == VirtualOutputStatus::Ready
        {
            VOW_STREAM_REFRESH_INTERVAL
        } else {
            AUDIO_REFRESH_INTERVAL
        };
        if self.scan.is_none()
            && self
                .last_audio_scan
                .is_some_and(|last| now.saturating_duration_since(last) >= audio_refresh_interval)
        {
            self.refresh_audio(false);
            changed = true;
        }
        if self.scan.as_ref().is_some_and(JoinHandle::is_finished) {
            changed = true;
            let result = self.scan.take().unwrap().join();
            self.finish_audio_scan(result);
        }
        changed |= self.poll_link(now)
            | self.poll_peer_audio(now)
            | self.poll_discovery(now)
            | self.try_recovery(now);
        if self.live.is_none() {
            self.remote_helper.request(None);
            self.remote_artwork.update(Vec::new(), Vec::new());
        }
        changed | self.poll_audio_preferences()
    }

    pub(crate) fn shutdown_remote_presentation(&mut self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        if let Some(live) = &mut self.live {
            // Withdraw media presentation before releasing its file leases.
            live.remote_players = Default::default();
        }
        let helper_stopped = self.remote_helper.shutdown(timeout);
        let artwork_cleaned = self.remote_artwork.shutdown(deadline.saturating_duration_since(Instant::now()));
        helper_stopped && artwork_cleaned
    }

    pub(crate) fn media_command_socket(&self) -> Option<std::os::fd::BorrowedFd<'_>> {
        self.live.as_ref()?.remote_players.command_socket()
    }

    pub(crate) fn handle_media_commands(&mut self) {
        let Some(live) = &mut self.live else { return };
        let (revision, media) = live.session.remote_media_with_peer_revision();
        if live.route.playback.is_none() || revision.is_none()
            || revision != live.media_peer_revision
        {
            self.remote_helper.request(None);
            // Leave the observed revision for the next poll to reconcile its
            // presentation counters; only withdraw this obsolete helper here.
            live.remote_players = Default::default();
            return;
        }
        live.remote_players.dispatch(
            &live.session, &mut self.remote_helper, revision.unwrap(), &media.players,
        );
    }

    pub(crate) fn handle_control_wake(&mut self) {
        let now = Instant::now();
        if self
            .live
            .as_ref()
            .is_some_and(|live| live.view.stats.peer.is_none())
        {
            // A request can arrive with the first authenticated traffic, before
            // the periodic snapshot knows the connection is ready.
            self.poll_link(now);
        }
        self.poll_peer_audio(now);
        // Active links handle any disconnect before dispatching queued offers at the
        // regular tick. An idle or opening discovery request need not wait that long.
        if self.live.is_none() && self.discovery_changed.load(Ordering::Acquire) {
            self.poll_discovery(now);
            self.try_recovery(now);
        }
    }

    fn poll_peer_audio(&mut self, now: Instant) -> bool {
        let Some(live) = self.live.as_mut() else {
            return self.state.capture_request.take().is_some();
        };
        if live.view.stats.peer.is_none() {
            // The native session keeps the delivered request on a transient outage.
            // Hide consent until it authenticates again and can revalidate the ID.
            return false;
        }
        let Some(peer) = live.view.peer.as_ref() else {
            return false;
        };
        let peer_id = peer.id.clone();
        let session_id = live.view.session_id.clone();
        let session = Arc::clone(&live.session);
        if !self.desired.as_ref().is_some_and(|desired| {
            desired.view.id == live.view.id && desired.view.peer.id == peer_id
        }) {
            return false;
        }
        let deferred = std::mem::take(&mut live.deferred_routes);
        let prior_capture = self.state.capture_request.clone();
        let mut direction_changed = false;
        for request in deferred
            .into_iter()
            .flatten()
            .chain(session.take_audio_route_requests())
        {
            if !session.is_audio_route_request_current(request.request_id) {
                // Taking a request marks it delivered in the session. If the link
                // went offline before we acted, resume it only for the same peer epoch.
                if session.is_audio_route_request_pending(request.request_id) {
                    self.live.as_mut().unwrap().deferred_routes[route_index(request.route)] =
                        Some(request);
                }
                continue;
            }
            let enabled = request.intent.enabled();
            if !self.peer_route_start_is_allowed(&peer_id, request.route, request.intent) {
                self.finish_peer_route(request.request_id, request.route, enabled, false);
                continue;
            }
            if request.route == AudioRoute::Send
                && enabled
                && !self
                    .live
                    .as_ref()
                    .is_some_and(|live| live.has_audio_route(AudioRoute::Send))
            {
                self.state.capture_request = Some(CaptureRequest {
                    session_id: session_id.clone(),
                    request_id: request.request_id,
                    intent: Some(request.intent),
                });
                continue;
            }
            let before = self.state.direction;
            let applied = self
                .apply_peer_route_intent(&peer_id, request.route, request.intent, false)
                .is_ok();
            direction_changed |= applied || before != self.state.direction;
            self.finish_peer_route(request.request_id, request.route, enabled, applied);
        }
        if self.state.capture_request.as_ref().is_some_and(|request| {
            request.session_id != session_id
                || !session.is_audio_route_request_pending(request.request_id)
        }) {
            self.state.capture_request = None;
        }
        let remembered_direction = self.peer_directions.get(&peer_id).direction;
        let live = self.live.as_mut().unwrap();
        let desired = self.desired.as_mut().unwrap();
        let statuses = [AudioRoute::Send, AudioRoute::Receive].map(|route| {
            let slot = &mut desired.route_requests[route_index(route)];
            let Some(request) = slot.as_mut() else {
                return AudioRouteStatus::Idle;
            };
            let local_route = opposite_route(route);
            if remembered_direction.with_route(local_route, request.enabled) != remembered_direction
            {
                *slot = None;
                return AudioRouteStatus::Idle;
            }
            request.observe(session.audio_route_status(route), false);
            if request.progress == PeerRouteProgress::Queued {
                if now >= request.deadline {
                    request.progress = PeerRouteProgress::Finished(AudioRouteStatus::TimedOut);
                } else if (!request.enabled || live.audio_route_running(local_route))
                    && session
                        .request_audio_route(
                            route,
                            if request.enabled {
                                AudioRouteIntent::RememberOn
                            } else {
                                AudioRouteIntent::RememberOff
                            },
                        )
                        .is_ok()
                {
                    request.progress = PeerRouteProgress::Submitted;
                }
            }
            request.status()
        });

        // An active local Send can enable peer playback. Saved Receive alone never
        // asks a peer to start capture. Explicit user updates take precedence.
        if !live.audio_route_synced {
            let explicit_receive =
                desired.route_requests[route_index(AudioRoute::Receive)].is_some();
            if explicit_receive || !self.state.direction.capture() {
                live.audio_route_synced = true;
            } else if live.audio_route_running(AudioRoute::Send) {
                live.audio_route_synced = session
                    .request_audio_route(AudioRoute::Receive, AudioRouteIntent::StartLive)
                    .is_ok();
            }
        }

        let notice = user_route_notice(statuses).map(str::to_owned);
        live.complete_route_acks();
        let notice_changed = live.view.route_notice != notice;
        live.view.route_notice = notice;
        direction_changed || prior_capture != self.state.capture_request || notice_changed
    }

    fn poll_link(&mut self, now: Instant) -> bool {
        let Some(live) = &self.live else {
            return false;
        };
        let stats = live.session.stats();
        self.poll_sampled_link(now, stats, Session::try_retire_if_unbound, Session::remote_media_with_peer_revision)
    }

    fn poll_sampled_link(
        &mut self,
        now: Instant,
        stats: Stats,
        retire_if_unbound: impl FnOnce(&Session) -> Option<UnboundRetirement>,
        read_media: impl FnOnce(&Session) -> (Option<u64>, MediaSnapshot),
    ) -> bool {
        if let Some(changed) = self.resolve_established_sample(stats, retire_if_unbound) {
            return changed;
        }
        let Some(live) = &mut self.live else {
            return false;
        };
        let audio_error = live.worker.as_mut().and_then(Worker::finished_error);
        if audio_error.is_some() {
            live.worker = None;
        }
        let audio_error =
            audio_error.or_else(|| live.worker.as_ref().and_then(Worker::route_error));
        let worker_phase = live.worker.as_ref().map(Worker::phase);
        let changed = live
            .view
            .update_audio_failure(audio_error, worker_phase.filter(|_| stats.peer.is_some()));
        let phase = worker_phase.unwrap_or(Phase::Paused);
        let dropped_frames = live.worker.as_ref().map_or(0, Worker::dropped_frames);
        let route_failed = live.view.audio_error.is_some();
        let evidence = live.session.audio_evidence();
        // Goodbye has its own row at the committed retirement below.
        let diagnostic = if stats.remote_disconnected {
            None
        } else {
            live.diagnostics.observe(now, &stats, evidence, route_failed)
        };
        if let Some(event) = diagnostic {
            let playback_open = live
                .worker
                .as_ref()
                .is_some_and(|worker| worker.route_running(AudioRoute::Receive));
            let pulse = live
                .worker
                .as_ref()
                .map(Worker::stage_diagnostics)
                .unwrap_or_default();
            let capture_holes = live.worker.as_ref().map_or(0, Worker::capture_hole_frames);
            let _ = writeln!(io::stderr().lock(), "VOWAudio {event} pulse_capture_drop_frames_total={dropped_frames} pulse_capture_hole_frames_total={capture_holes} route_failed={route_failed} playback_open={playback_open} {pulse}");
            #[cfg(all(feature = "sender-stage-diagnostics", not(target_os = "android")))]
            if let Some(stage)=live.session.sender_stage_snapshot() {
                let _=writeln!(io::stderr().lock(),"VOWSenderStage {stage}");
            }
        }
        let media_action_status = live.session.media_action_status();
        let (revision, media) = read_media(&live.session);
        if live.media_peer_revision != revision {
            self.remote_helper.request(None);
            live.set_media_peer_revision(revision);
            // Session counters are cumulative. Past activity cannot establish
            // recent PCM for a newly observed media owner.
            live.media_presentation.select(
                now, false, stats.received_signal_packets, evidence.render_pcm_frames, &[],
            );
        }
        let receiving = stats.peer.is_some() && revision.is_some() && live.route.playback.is_some();
        let (players, generic_pcm, recent_pcm) = live.media_presentation.select(
            now,
            receiving,
            stats.received_signal_packets,
            evidence.render_pcm_frames,
            &media.players,
        );
        live.remote_players.update(
            &live.session,
            &mut self.remote_artwork,
            &mut self.remote_helper,
            &players,
            generic_pcm.then_some(live.view.peer_name.as_str()),
            recent_pcm.then_some(live.view.peer_name.as_str()),
        );
        let codec_profiles_supported = live.session.peer_supports_codec_profiles();
        let changed = changed
            || live.view.codec_profiles_supported != codec_profiles_supported
            || live.view.stats != stats
            || live.view.phase != phase
            || live.view.dropped_frames != dropped_frames
            || live.view.media != media
            || live.view.media_action_status != media_action_status;
        live.view.codec_profiles_supported = codec_profiles_supported;
        live.view.stats = stats;
        live.view.phase = phase;
        live.view.dropped_frames = dropped_frames;
        live.view.media = media;
        live.view.media_action_status = media_action_status;
        self.apply_link_transport(now) || changed
    }

    // An absent stats sample can race a new binding. Resolve ownership before
    // publishing that sample or letting it tear down the paused player/helper.
    fn resolve_established_sample(
        &mut self,
        sampled: Stats,
        retire_if_unbound: impl FnOnce(&Session) -> Option<UnboundRetirement>,
    ) -> Option<bool> {
        let live = self.live.as_mut()?;
        if !live.has_connected {
            return None;
        }
        let selected_elsewhere = self.desired.as_ref().is_some_and(|desired| {
            desired.view.id != live.view.id
                || !live.view.peer.as_ref().is_some_and(|peer| peer.id == desired.view.peer.id)
        });
        let pending_elsewhere = self.state.pending.as_ref().is_some_and(|pending| {
            pending.id != live.view.session_id
                || !live.view.peer.as_ref().is_some_and(|peer| peer.id == pending.device.id)
        });
        let superseded = selected_elsewhere || pending_elsewhere;
        let remembered = self.desired.as_ref().is_some_and(|desired| desired.remembered);
        if sampled.peer.is_none() && (!remembered || superseded) {
            match retire_if_unbound(&live.session) {
                None | Some(UnboundRetirement::Bound(_)) => {
                    // Neither result validates the absent sample's media or counters.
                    if !superseded && live.route.playback.is_some() {
                        return Some(false);
                    }
                }
                Some(retired) => {
                    let remote_disconnected = retired == UnboundRetirement::RemoteDisconnected;
                    if superseded {
                        self.record_terminal_link(sampled, remote_disconnected);
                        self.remote_helper.request(None);
                        self.live = None;
                    } else if remote_disconnected {
                        return Some(self.finish_remote_disconnect(sampled));
                    } else {
                        let peer = live.view.peer.clone();
                        self.record_terminal_link(sampled, false);
                        self.clear_connection();
                        self.set_peer_notice(peer, Notice::Error("Peer disconnected.".into()));
                    }
                    return Some(true);
                }
            }
        } else if !superseded {
            return sampled
                .remote_disconnected
                .then(|| self.finish_remote_disconnect(sampled));
        }
        // A withdrawn receive route or replacement selection revokes the stale view.
        let changed = live.view.media != MediaSnapshot::default()
            || live.view.media_action_status != MediaActionStatus::default();
        self.remote_helper.request(None);
        live.set_media_peer_revision(None);
        live.view.media = MediaSnapshot::default();
        live.view.media_action_status = MediaActionStatus::default();
        self.remote_artwork.update(Vec::new(), Vec::new());
        Some(changed)
    }

    #[cfg(test)]
    fn poll_link_transport(&mut self, now: Instant) -> bool {
        self.poll_link_transport_with(now, Session::try_retire_if_unbound)
    }

    #[cfg(test)]
    fn poll_link_transport_with(
        &mut self,
        now: Instant,
        retire_if_unbound: impl FnOnce(&Session) -> Option<UnboundRetirement>,
    ) -> bool {
        let Some(sampled) = self.live.as_ref().map(|live| live.view.stats) else {
            return false;
        };
        self.resolve_established_sample(sampled, retire_if_unbound)
            .unwrap_or_else(|| self.apply_link_transport(now))
    }

    fn apply_link_transport(&mut self, now: Instant) -> bool {
        let Some(live) = &mut self.live else {
            return false;
        };
        let opening_timed_out = !live.has_connected && now >= live.connection_deadline;
        let sampled = live.view.stats;
        if opening_timed_out && sampled.peer.is_none() && !sampled.remote_disconnected {
            // Authentication can finish while diagnostics and audio state are read.
            live.view.stats = live.session.stats();
        }
        let stats = live.view.stats;
        let changed = stats != sampled;
        if stats.remote_disconnected {
            return self.finish_remote_disconnect(stats);
        }
        if stats.receive_only {
            // Keep the selected live view and output worker without crediting
            // a newly confirmed send path.
            return changed;
        }
        if stats.peer.is_some() {
            let first = !live.has_connected;
            live.has_connected = true;
            live.soft_recovery_deadline = None;
            if let Some(desired) = &mut self.desired {
                desired.connected(now);
                if first && live.view.id == desired.view.id {
                    if let Some(peer) = live.view.peer.clone() {
                        if let Err(error) = self.remember_established_peer(&peer.id) {
                            self.set_peer_notice(
                                Some(peer),
                                Notice::Error(format!(
                                    "Could not save the active connection. {error}"
                                )),
                            );
                        }
                    }
                }
            }
            return changed;
        }
        if !live.has_connected {
            if opening_timed_out {
                let peer = live.view.peer.clone();
                self.release_audio_link_for_retry();
                self.attempt_failed_for(peer, now, "Connection timed out.".into());
                return true;
            }
            return changed;
        }

        match live.soft_recovery_deadline {
            None => {
                // The authenticated session can resume on the same route without a new offer.
                live.soft_recovery_deadline = Some(now + SOFT_RECOVERY_WINDOW);
                self.schedule_recovery(now, SOFT_RECOVERY_WINDOW);
                true
            }
            Some(deadline) if now >= deadline => self.recheck_soft_timeout() || changed,
            Some(_) => changed,
        }
    }

    fn recheck_soft_timeout(&mut self) -> bool {
        let Some(live) = &self.live else {
            return false;
        };
        match live.session.try_retire_expired_transport() {
            Some(SoftTimeoutState::RemoteDisconnected) => {
                let stats = live.session.stats();
                self.finish_remote_disconnect(stats)
            }
            Some(SoftTimeoutState::Expired) => {
                self.release_audio_link_for_retry();
                true
            }
            Some(SoftTimeoutState::Keep) | None => false,
        }
    }

    fn record_terminal_link(&mut self, stats: Stats, remote_disconnected: bool) {
        let reason = if remote_disconnected {
            "remote_disconnect"
        } else {
            "transport_interrupted"
        };
        let row = format!(
            concat!(
                "VOWAudio event=link_lost reason={} terminal=true",
                " rtt_ms={:.1}",
                " tx_signal_packets_total={} rx_signal_packets_total={}",
                " capture_drop_frames_total={} playback_underruns_total={}",
                " rx_late_packets_total={} rx_finalized_missing_packets_total={}",
            ),
            reason,
            stats.rtt_ms.unwrap_or(-1.0),
            stats.sent_signal_packets,
            stats.received_signal_packets,
            stats.dropped_capture_frames,
            stats.playback_underruns,
            stats.late_packets,
            stats.lost_packets,
        );
        #[cfg(test)]
        self.terminal_link_diagnostics.push(row);
        #[cfg(not(test))]
        let _ = writeln!(io::stderr().lock(), "{row}");
    }

    fn finish_remote_disconnect(&mut self, stats: Stats) -> bool {
        self.record_terminal_link(stats, true);
        let peer = self.live.as_ref().and_then(|live| live.view.peer.clone());
        self.clear_connection();
        self.set_peer_notice(peer, Notice::Info("Peer disconnected.".into()));
        true
    }

    fn release_audio_link_for_retry(&mut self) {
        self.remote_helper.request(None);
        let Some(live) = self.live.take() else {
            return;
        };
        self.state.capture_request = None;
        if let Some(desired) = self.desired.as_mut().filter(|desired| {
            desired.view.id == live.view.id
                && live
                    .view
                    .peer
                    .as_ref()
                    .is_some_and(|peer| peer.id == desired.view.peer.id)
        }) {
            desired.view.audio_warning = live.audio_warning().map(str::to_owned);
            for route in [AudioRoute::Send, AudioRoute::Receive] {
                if let Some(request) = &mut desired.route_requests[route_index(route)] {
                    request.observe(live.session.audio_route_status(route), true);
                }
            }
        }
    }

    fn watch_discovery(&self, discovery: &Discovery) {
        let Some(wake) = self.control_wake.clone() else {
            return;
        };
        let changed = Arc::clone(&self.discovery_changed);
        // Registered once per instance. The periodic tick also drains discovery.
        let _ = discovery.set_change_listener(move || {
            if !changed.swap(true, Ordering::AcqRel) {
                wake.notify();
            }
        });
    }

    fn start_discovery(&mut self) {
        let name = std::fs::read_to_string("/etc/hostname")
            .ok()
            .or_else(|| std::env::var("HOSTNAME").ok())
            .map(|name| name.trim().to_owned())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| "Desktop".into());
        match pairing_directory().and_then(|path| {
            Discovery::start_remembering(
                DiscoveryConfig {
                    name,
                    audio_port: DEFAULT_AUDIO_PORT,
                    prefer_host: false,
                },
                machine_kind(),
                DEFAULT_CONTROL_PORT,
                &path,
            )
        }) {
            Ok(discovery) => {
                self.watch_discovery(&discovery);
                self.state.known_peers = discovery.known_devices();
                let local_id = discovery.local_id().to_owned();
                self.discovery = Some(discovery);
                self.reconcile_preference_peers(Some(&local_id));
                if let Err(error) = self.restore_active_peer(Instant::now()) {
                    self.state.notice = Some(Notice::Error(format!(
                        "{ACTIVE_PEER_RESTORE_ERROR} {error}"
                    )));
                }
                self.nearby_refresh_until = Some(Instant::now() + NEARBY_SCAN_WINDOW);
                self.state.discovery_error = None;
            }
            Err(error) => {
                self.state.discovery_error =
                    Some(format!("Could not start LAN discovery. {error}"));
            }
        }
    }

    fn refresh_discovery(&mut self, now: Instant) -> bool {
        self.next_discovery_refresh = Some(now + DISCOVERY_REFRESH_INTERVAL);
        let Some(discovery) = &self.discovery else {
            self.start_discovery();
            return true;
        };
        let error = discovery
            .refresh()
            .err()
            .map(|error| format!("Could not refresh LAN discovery. {error}"));
        let changed = self.state.discovery_error != error;
        if error.is_none() {
            self.nearby_refresh_until = Some(now + NEARBY_SCAN_WINDOW);
        }
        self.state.discovery_error = error;
        changed
    }

    fn update_nearby_peers(&mut self, peers: Vec<Peer>, now: Instant) -> bool {
        if self.state.peers == peers {
            return false;
        }
        if let Some(desired) = &mut self.desired {
            let selected = |peer: &Peer| peer.id == desired.view.peer.id;
            if self.state.pending.is_none()
                && !self.state.peers.iter().any(selected)
                && peers.iter().any(selected)
            {
                // The existing link keeps its full grace period. Remember the
                // nearby transition even when it precedes release of that link.
                let ready = match &self.live {
                    Some(live) => live.soft_recovery_deadline.map(|end| now.max(end)),
                    None => Some(now),
                };
                if let Some(ready) = ready {
                    desired.peer_available_at(ready);
                }
            }
        }
        self.state.peers = peers;
        true
    }

    fn poll_discovery(&mut self, now: Instant) -> bool {
        // Clear before reading: a later event must be able to post its own wake.
        self.discovery_changed.store(false, Ordering::Release);
        let Some(discovery) = &self.discovery else {
            return false;
        };
        let peers = discovery.devices();
        let events = discovery.poll();
        let mut changed = self.update_nearby_peers(peers, now);
        for event in events {
            match event {
                Event::Incoming(offer) => {
                    changed |= self.incoming_offer(offer, now);
                    continue;
                }
                Event::Connected {
                    id,
                    device,
                    config,
                    socket,
                } if self.awaiting(&id) && self.state.approved && self.desired_peer(&device.id) => {
                    self.state.pending = None;
                    self.state.approved = false;
                    if let (Some(desired), Some(discovery)) = (&mut self.desired, &self.discovery) {
                        desired.remembered = discovery.is_remembered(&device.id);
                        desired.accepted_by_both = true;
                        desired.view.peer = device.clone();
                        self.state.known_peers = discovery.known_devices();
                    }
                    self.reconcile_preference_peers(None);
                    if let Err(error) = self.start(id, config, socket, &device) {
                        self.attempt_failed(now, format!("Could not start UDP session: {error}"));
                    }
                }
                Event::Declined { id, device } if self.awaiting(&id) => {
                    self.finish_declined_offer(device);
                }
                Event::Expired { id, .. } if self.awaiting(&id) => {
                    self.attempt_failed(now, "Connection request expired.".into());
                }
                Event::Failed { id, message, .. } if self.awaiting(&id) => {
                    self.attempt_failed(now, message);
                }
                _ => continue,
            }
            changed = true;
        }
        changed
    }

    fn desired_peer(&self, peer_id: &str) -> bool {
        self.desired
            .as_ref()
            .is_some_and(|desired| desired.view.peer.id == peer_id)
    }

    fn incoming_offer_action(&self, offer: &Offer) -> IncomingOfferAction {
        if self
            .state
            .pending
            .as_ref()
            .is_some_and(|pending| pending.id == offer.id)
        {
            return IncomingOfferAction::Ignore;
        }
        let same_peer = self.desired_peer(&offer.device.id);
        if self.active_peer_restore_retry.is_some()
            && (!offer.recovering
                || (offer.remembered
                    && self
                        .state
                        .known_peers
                        .iter()
                        .any(|peer| peer.id == offer.device.id)))
        {
            // Wait for the selected identity before taking an incoming request or rejecting recovery.
            return IncomingOfferAction::Busy;
        }
        if offer.recovering && !(offer.remembered && same_peer) {
            return IncomingOfferAction::RecoveryUnavailable;
        }
        if self.live.is_some()
            || (!offer.recovering
                && (self.state.pending.is_some() || (self.desired.is_some() && !same_peer)))
        {
            return IncomingOfferAction::Busy;
        }
        IncomingOfferAction::Receive
    }

    fn incoming_offer(&mut self, offer: Offer, now: Instant) -> bool {
        let Some(discovery) = &self.discovery else {
            return false;
        };
        match self.incoming_offer_action(&offer) {
            IncomingOfferAction::Ignore => return false,
            IncomingOfferAction::Busy => {
                let _ = discovery.busy(&offer.id);
                return false;
            }
            IncomingOfferAction::RecoveryUnavailable => {
                // A recovery request has no consent prompt. The existing wire reply
                // means there is no matching intent to restore on this side.
                let _ = discovery.decline(&offer.id);
                return false;
            }
            IncomingOfferAction::Receive => (),
        }
        // Discovery arbitrates reciprocal recovery for this identity. Its incoming offer
        // supersedes any canceled outgoing request, while the user's connection intent stays.
        self.clear_peer_notice(&offer.device.id);
        self.state.pending = Some(Pending {
            id: offer.id.clone(),
            device: offer.device,
            direction: OfferDirection::Incoming,
        });
        self.state.approved = false;
        self.state.notice = None;
        if offer.remembered {
            if let Err(error) = self.respond(&offer.id, Decision::Accept) {
                self.attempt_failed(now, format!("Could not accept remembered device. {error}"));
            }
        }
        true
    }

    fn awaiting(&self, id: &str) -> bool {
        self.state
            .pending
            .as_ref()
            .is_some_and(|pending| pending.id == id)
    }

    fn connection_peer(&self) -> Option<&Peer> {
        self.desired
            .as_ref()
            .map(|desired| &desired.view.peer)
            .or_else(|| self.state.pending.as_ref().map(|pending| &pending.device))
            .or_else(|| self.live.as_ref().and_then(|live| live.view.peer.as_ref()))
    }

    fn set_peer_notice(&mut self, peer: Option<Peer>, message: Notice) {
        if let Some(peer) = peer {
            self.state.peer_notice = Some(PeerNotice { peer, message });
            self.peer_notice_until = Some(Instant::now() + PEER_NOTICE_WINDOW);
        }
    }

    fn clear_peer_notice(&mut self, peer_id: &str) {
        if self
            .state
            .peer_notice
            .as_ref()
            .is_some_and(|notice| notice.peer.id == peer_id)
        {
            self.state.peer_notice = None;
            self.peer_notice_until = None;
        }
    }

    fn finish_declined_offer(&mut self, device: Peer) {
        let recovering = self
            .state
            .pending
            .as_ref()
            .is_some_and(|pending| pending.direction == OfferDirection::Outgoing)
            && self.desired.as_ref().is_some_and(|desired| {
                desired.accepted_by_both && desired.view.peer.id == device.id
            });
        self.clear_connection();
        if recovering {
            self.set_peer_notice(
                Some(device),
                Notice::Info("Connect again to resume.".into()),
            );
        } else {
            self.connection_failed(Some(device), "Connection request declined.".into());
        }
    }

    fn connection_failed(&mut self, peer: Option<Peer>, message: String) {
        self.state.pending = None;
        self.state.approved = false;
        if self.desired.is_none() {
            self.select_direction(Direction::Send);
            self.state.capture = None;
            self.state.duplex_capture = None;
        }
        self.set_peer_notice(peer, Notice::Error(message));
    }

    fn attempt_failed(&mut self, now: Instant, message: String) {
        let peer = self.connection_peer().cloned();
        self.attempt_failed_for(peer, now, message);
    }

    fn attempt_failed_for(&mut self, peer: Option<Peer>, now: Instant, message: String) {
        self.state.pending = None;
        self.state.approved = false;
        if !self.schedule_recovery(now, Duration::ZERO) {
            self.desired = None;
            self.connection_failed(peer, message);
        }
    }

    fn schedule_recovery(&mut self, now: Instant, grace: Duration) -> bool {
        let Some(desired) = self.desired.as_mut().filter(|desired| {
            desired.remembered && (desired.accepted_by_both || desired.initiator)
        }) else {
            return false;
        };
        desired.schedule(now, grace);
        self.state.notice = None;
        self.refresh_discovery(now);
        true
    }

    fn try_recovery(&mut self, now: Instant) -> bool {
        let Some(desired) = &mut self.desired else {
            return false;
        };
        if self.live.is_some()
            || self.state.pending.is_some()
            || !desired.retry_at.is_some_and(|deadline| now >= deadline)
        {
            return false;
        }
        let peer = desired.view.peer.clone();
        if self.state.peers.iter().any(|nearby| nearby.id == peer.id) {
            desired.last_nearby_retry = Some(now);
        }
        let next = self.discovery.as_ref().map(|discovery| {
            if desired.accepted_by_both {
                discovery.reconnect(&peer.id)
            } else {
                // The previous explicit Connect did not yet reach mutual acceptance.
                // Complete that request before asking the remote side to recover it.
                discovery.offer(&peer.id)
            }
        });
        match next {
            Some(Ok(id)) => {
                self.state.pending = Some(Pending {
                    id,
                    device: peer,
                    direction: OfferDirection::Outgoing,
                });
                self.state.approved = true;
            }
            Some(Err(error)) if error.kind() == io::ErrorKind::PermissionDenied => {
                self.clear_connection();
                self.connection_failed(Some(peer), format!("Could not reconnect. {error}"));
            }
            _ => {
                self.schedule_recovery(now, Duration::ZERO);
            }
        }
        true
    }

    fn offer(&mut self, peer_id: &str) -> io::Result<()> {
        // The frontend may still show Connect while this peer's link or request
        // is being published. An outstanding incoming consent prompt still
        // requires its own Respond command.
        let already_selected = match &self.state.pending {
            Some(pending) => self.state.approved && pending.device.id == peer_id,
            None => self.connection_peer().is_some_and(|peer| peer.id == peer_id),
        };
        if already_selected {
            return Ok(());
        }
        if self.live.is_some() || self.state.pending.is_some() || self.desired.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::ResourceBusy,
                "A connection or request is already active.",
            ));
        }
        let Some(discovery) = &self.discovery else {
            return Err(stale_action("VOW discovery is unavailable."));
        };
        let peer = self
            .state
            .peers
            .iter()
            .find(|peer| peer.id == peer_id)
            .cloned()
            .ok_or_else(|| stale_action("That device is no longer nearby."))?;
        if self.active_peer_restore_retry.is_some()
            && !discovery
                .devices()
                .iter()
                .any(|nearby| nearby.id == peer_id)
        {
            return Err(stale_action("That device is no longer nearby."));
        }
        self.finish_prior_selection()?;
        let discovery = self.discovery.as_ref().unwrap();
        let id = discovery.offer(peer_id)?;
        let remembered = discovery.is_remembered(peer_id);
        self.clear_peer_notice(peer_id);
        self.select_peer_audio(peer_id);
        self.desired = Some(ConnectionIntent::new(
            id.clone(),
            peer.clone(),
            true,
            remembered,
        ));
        self.state.pending = Some(Pending {
            id,
            device: peer,
            direction: OfferDirection::Outgoing,
        });
        self.state.approved = true;
        self.state.notice = None;
        Ok(())
    }

    fn respond(&mut self, offer_id: &str, decision: Decision) -> io::Result<()> {
        let Some(pending) = &self.state.pending else {
            return Err(stale_action("That request is no longer pending."));
        };
        if pending.id != offer_id {
            return Err(stale_action("That request is no longer pending."));
        }
        if decision != Decision::Cancel
            && (self.state.approved || pending.direction != OfferDirection::Incoming)
        {
            return Err(stale_action("That request has already been answered."));
        }
        let peer = pending.device.clone();
        if decision == Decision::Accept {
            self.finish_prior_selection()?;
        }
        let discovery = self
            .discovery
            .as_ref()
            .ok_or_else(|| stale_action("VOW discovery is unavailable."))?;
        match decision {
            Decision::Accept => {
                discovery.accept(offer_id)?;
                if self.desired.is_none() {
                    let remembered = discovery.is_remembered(&peer.id);
                    self.select_peer_audio(&peer.id);
                    self.desired = Some(ConnectionIntent::new(
                        offer_id.to_owned(),
                        peer,
                        false,
                        remembered,
                    ));
                }
                self.state.approved = true;
                self.state.notice = None;
                return Ok(());
            }
            Decision::Decline => discovery.decline(offer_id)?,
            // The handshake can commit just before Cancel arrives. Clearing the intent
            // still prevents a queued Connected event from reopening it locally.
            Decision::Cancel => {
                self.commit_local_cancellation()?;
                self.reset_connection();
            }
        }
        self.state.pending = None;
        self.state.approved = false;
        let message = if decision == Decision::Cancel {
            "Connection request canceled."
        } else {
            "Connection request declined."
        };
        self.set_peer_notice(Some(peer), Notice::Info(message.into()));
        Ok(())
    }

    fn refresh_audio(&mut self, manual: bool) {
        self.spawn_audio_scan(manual, audio::discover);
    }

    fn spawn_audio_scan(
        &mut self,
        manual: bool,
        discover: impl FnOnce() -> io::Result<Devices> + Send + 'static,
    ) {
        self.scan_manual |= manual;
        if self.scan.is_some() {
            self.scan_again = true;
            return;
        }
        self.last_audio_scan = Some(Instant::now());
        match thread::Builder::new()
            .name("vow-devices".into())
            .spawn(discover)
        {
            Ok(thread) => self.scan = Some(thread),
            Err(error) => {
                self.scan_manual = false;
                self.state.scan_error =
                    Some(format!("Could not start sound device discovery ({error})"))
            }
        }
    }

    fn finish_audio_scan(&mut self, result: thread::Result<io::Result<Devices>>) {
        match result {
            Ok(Ok(devices)) => self.update_audio_devices(devices),
            Ok(Err(error)) => self.state.scan_error = Some(error.to_string()),
            Err(_) => self.state.scan_error = Some("Sound device discovery failed.".into()),
        }
        if std::mem::take(&mut self.scan_again) {
            self.refresh_audio(false);
        } else {
            self.scan_manual = false;
        }
    }

    fn update_audio_devices(&mut self, devices: Devices) {
        let confirmed = self.confirmed_duplex_endpoints();
        self.state.devices = devices;
        self.state.scan_error = None;
        self.apply_audio_change(confirmed);
    }

    fn confirmed_duplex_endpoints(&self) -> Option<[Option<String>; 2]> {
        (self.state.direction == Direction::Duplex && self.state.headphones).then(|| {
            [
                self.state.capture().map(|device| device.name.clone()),
                self.state.output().map(|device| device.name.clone()),
            ]
        })
    }

    fn apply_audio_change(&mut self, confirmed: Option<[Option<String>; 2]>) {
        if confirmed.is_some() && confirmed != self.confirmed_duplex_endpoints() {
            self.state.headphones = false;
        }
        self.apply_audio_route();
    }

    fn route(&self) -> (Route, Option<&'static str>) {
        let direction = self.state.direction;
        let headphone_gate = direction == Direction::Duplex
            && self.state.duplex_uses_microphone()
            && !self.state.headphones;
        let capture = (direction.capture() && !headphone_gate)
            .then(|| self.state.capture().cloned())
            .flatten();
        let playback = direction
            .playback()
            .then(|| self.state.output().cloned())
            .flatten();
        let notice = if headphone_gate {
            Some(HEADPHONES_GUIDANCE)
        } else if direction.capture() && capture.is_none() {
            Some(INPUT_GUIDANCE)
        } else if direction.playback() && playback.is_none() {
            Some(OUTPUT_GUIDANCE)
        } else {
            None
        };
        (Route { capture, playback }, notice)
    }

    fn apply_audio_route(&mut self) {
        if self.state.direction == Direction::Paused {
            if let Some(desired) = &mut self.desired {
                desired.view.audio_warning = None;
            }
        }
        if self.live.is_none() {
            return;
        }
        let (route, problem) = self.route();
        let live = self.live.as_mut().unwrap();
        live.route_problem = problem;
        if problem.is_none() && route.capture.is_none() && route.playback.is_none() {
            live.view.audio_error = None;
        }
        if let Some(worker) = &live.worker {
            if audio_endpoint(live.route.capture.as_ref()) != audio_endpoint(route.capture.as_ref())
                || audio_endpoint(live.route.playback.as_ref())
                    != audio_endpoint(route.playback.as_ref())
            {
                worker.set_route(route.clone(), || live.session.revoke_capture_handoff());
            }
            live.route = route;
            return;
        }
        live.route = route;
        live.view.phase = Phase::Waiting;
        match Worker::start_with_wake(
            Arc::clone(&live.session),
            live.route.clone(),
            self.control_wake.clone(),
        ) {
            Ok(worker) => live.worker = Some(worker),
            Err(error) => {
                live.view.audio_error = Some(format!("Could not start audio: {error}"));
            }
        }
    }

    fn start(
        &mut self,
        id: String,
        config: Config,
        socket: UdpSocket,
        peer: &Peer,
    ) -> io::Result<()> {
        let session = Arc::new(Session::start_with_socket(config, socket)?);
        session.enable_same_socket_continuation();
        if let Some(wake) = self.control_wake.clone() {
            session.set_audio_route_wake(Arc::new(move || wake.notify()));
        }
        let audio = self.peer_directions.get(&peer.id);
        session.set_playback_gain_percent(u32::from(audio.playback_gain_percent()));
        if let Some(preference) = audio.send_codec_preference {
            session.set_send_codec_preference(preference)?;
        }
        self.configure_peer_preferences(&session, peer)?;
        let link_id = self
            .desired
            .as_ref()
            .map_or_else(|| id.clone(), |desired| desired.view.id.clone());
        let audio_error = self
            .desired
            .as_mut()
            .filter(|desired| desired.view.peer.id == peer.id)
            .and_then(|desired| desired.view.audio_warning.take());
        self.remote_helper.request(None);
        self.live = Some(AudioLink {
            view: Live {
                id: link_id,
                session_id: id,
                peer_name: peer.name.clone(),
                peer: Some(peer.clone()),
                stats: session.stats(),
                codec_profiles_supported: session.peer_supports_codec_profiles(),
                receive_latency: None,
                send_latency: None,
                media: MediaSnapshot::default(),
                media_action_status: MediaActionStatus::default(),
                route_notice: None,
                audio_error,
                phase: Phase::Waiting,
                dropped_frames: 0,
            },
            diagnostics: AudioDiagnostics::default(),
            worker: None,
            route_problem: None,
            route: Route::default(),
            _media: crate::media::LocalMedia::start(&session).ok(),
            remote_players: Default::default(),
            media_presentation: Default::default(),
            media_peer_revision: None,
            session,
            connection_deadline: Instant::now() + AUDIO_START_TIMEOUT,
            has_connected: false,
            audio_route_synced: false,
            deferred_routes: [None; 2],
            route_acks: [None; 2],
            soft_recovery_deadline: None,
        });
        self.apply_audio_route();
        Ok(())
    }

    fn disconnect(&mut self) -> io::Result<()> {
        // Commit cancellation before the blocking Goodbye and thread join. If the
        // filesystem failed, the same selection remains available for retry.
        self.commit_local_cancellation()?;
        self.finish_local_disconnect();
        Ok(())
    }

    fn finish_local_disconnect(&mut self) {
        self.remote_helper.request(None);
        let peer = self.connection_peer().cloned();
        if let Some(mut live) = self.live.take() {
            live.session.revoke_capture_handoff();
            live.worker = None;
            live._media = None;
            live.session.disconnect();
        }
        self.reset_connection();
        self.set_peer_notice(peer, Notice::Info("Disconnected.".into()));
    }

    fn clear_connection(&mut self) {
        // A genuine peer disconnect still ends the live session on a disk error.
        if let Err(error) = self.update_active_peer(None, Instant::now()) {
            eprintln!("Could not clear the saved VOW connection. {error}");
        }
        self.reset_connection();
    }

    fn reset_connection(&mut self) {
        self.remote_helper.request(None);
        self.live = None;
        self.remote_artwork.update(Vec::new(), Vec::new());
        self.desired = None;
        if let Some(pending) = self.state.pending.take() {
            if let Some(discovery) = &self.discovery {
                let _ = discovery.cancel(&pending.id);
            }
        }
        self.state.approved = false;
        self.state.capture_request = None;
        self.state.headphones = false;
        self.state.capture = None;
        self.state.duplex_capture = None;
        self.select_direction(Direction::Send);
    }
}

fn pairing_directory() -> io::Result<PathBuf> {
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|path| PathBuf::from(path).join(".config")))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "No user configuration directory is available.",
            )
        })?;
    Ok(config.join("vow").join("pairing"))
}

fn stale_action(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::NotFound, message)
}

fn route_index(route: AudioRoute) -> usize {
    match route {
        AudioRoute::Send => 0,
        AudioRoute::Receive => 1,
    }
}

fn opposite_route(route: AudioRoute) -> AudioRoute {
    match route {
        AudioRoute::Send => AudioRoute::Receive,
        AudioRoute::Receive => AudioRoute::Send,
    }
}

fn user_route_notice(statuses: [AudioRouteStatus; 2]) -> Option<&'static str> {
    if statuses.contains(&AudioRouteStatus::Rejected) {
        Some("The other device could not apply the audio change.")
    } else if statuses.contains(&AudioRouteStatus::TimedOut) {
        Some("Peer did not answer the audio request.")
    } else if statuses.contains(&AudioRouteStatus::Pending) {
        Some("Syncing audio settings…")
    } else {
        None
    }
}

fn default_device<'a>(mut devices: impl Iterator<Item = &'a Device>) -> Option<&'a Device> {
    let first = devices.next()?;
    if first.is_default {
        Some(first)
    } else {
        devices.find(|device| device.is_default).or(Some(first))
    }
}

fn selection_label(explicit: bool, device: Option<&Device>) -> String {
    if explicit {
        device.map_or_else(|| "Selected device unavailable".into(), Device::title)
    } else {
        "Auto".into()
    }
}

fn device_choices<'a>(
    devices: impl Iterator<Item = &'a Device>,
    default: Option<&Device>,
    make_value: impl Fn(Option<String>) -> Value,
) -> Vec<Choice> {
    let detail = default.map_or_else(|| "No default device available".into(), Device::title);
    std::iter::once(choice(make_value(None), "Auto", detail))
        .chain(
            devices.map(|device| choice(make_value(Some(device.name.clone())), device.title(), "")),
        )
        .collect()
}

fn machine_kind() -> PeerKind {
    let chassis = std::fs::read_to_string("/sys/class/dmi/id/chassis_type")
        .ok()
        .and_then(|value| value.trim().parse::<u8>().ok());
    match chassis {
        Some(8..=10 | 14 | 31 | 32) => PeerKind::Laptop,
        Some(3..=7 | 13 | 15 | 16 | 24 | 35 | 36) => PeerKind::Desktop,
        _ => PeerKind::Pc,
    }
}

fn choice(value: Value, label: impl Into<String>, detail: impl Into<String>) -> Choice {
    Choice {
        value,
        label: label.into(),
        detail: detail.into(),
    }
}

#[cfg(test)]
pub(crate) fn measured_snapshot(
    origin: LatencyOrigin,
    lower_ns: u64,
    upper_ns: u64,
    expires_at_ns: u64,
) -> LatencySnapshot {
    LatencySnapshot {
        scope: LatencyScope {
            session: 1,
            epoch: 1,
            route: 1,
        },
        observation: Some(LatencyObservation {
            event: airbridge_core::LatencyEvent {
                id: 11,
                source_time: 10,
                origin,
            },
            reading: airbridge_core::LatencyReading {
                bounds: airbridge_core::LatencyBounds { lower_ns, upper_ns },
                expires_at_ns,
            },
        }),
    }
}

#[cfg(test)]
#[path = "app_preference_ui_tests.rs"]
mod preference_ui_tests;

#[cfg(test)]
mod tests {
    use super::*;
    include!("app/local_route_wake_tests.rs");
    include!("app/route_ack_tests.rs");
    const TEST_PREFERENCE_LOCAL_ID: &str =
        "1111111111111111111111111111111111111111111111111111111111111111";
    const TEST_PREFERENCE_PEER_ID: &str =
        "2222222222222222222222222222222222222222222222222222222222222222";
    use airbridge_core::{Mode, PairingKey};
    use std::net::SocketAddr;

    const LOOPBACK: SocketAddr =
        SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 0);

    fn seek_snapshot(session_id: &str, token: Option<u32>) -> DaemonSnapshot {
        DaemonSnapshot {
            live: Some(Live {
                id: "seek-link".into(),
                session_id: session_id.into(),
                peer_name: "Fixture".into(),
                peer: None,
                codec_profiles_supported: false,
                stats: Stats {
                    peer: Some(LOOPBACK),
                    ..Stats::default()
                },
                receive_latency: None,
                send_latency: None,
                media: MediaSnapshot {
                    supported: true,
                    players: vec![MediaPlayer {
                        id: 17,
                        name: "Player".into(),
                        title: Some("Track".into()),
                        artist: None,
                        playback: MediaPlayback::Paused,
                        can_play: false,
                        can_pause: false,
                        can_next: false,
                        can_previous: false,
                        can_seek_backward: false,
                        can_seek_forward: false,
                        can_rewind: false,
                        can_fast_forward: false,
                        position_ms: Some(20_000),
                        duration_ms: Some(100_000),
                        seek_token: token,
                    }],
                },
                media_action_status: MediaActionStatus::default(),
                route_notice: None,
                audio_error: None,
                phase: Phase::Running,
                dropped_frames: 0,
            }),
            ..DaemonSnapshot::default()
        }
    }

    fn recovery_display_snapshot() -> DaemonSnapshot {
        let peer = Peer { id: "display-peer".into(), name: "Phone".into(), kind: PeerKind::Android };
        let mut state = seek_snapshot("display-session", Some(91));
        let live = state.live.as_mut().unwrap();
        live.peer = Some(peer.clone());
        live.media.players[0].playback = MediaPlayback::Playing;
        live.media.players[0].can_pause = true;
        state.selected = Some(SelectedLink { id: live.id.clone(), peer, audio_warning: None });
        state
    }

    fn recovery_display_loss(known: &DaemonSnapshot) -> DaemonSnapshot {
        let mut loss = known.clone();
        loss.live.as_mut().unwrap().stats.peer = None;
        loss.recovering = loss.selected.take();
        loss
    }

    #[test]
    fn persistent_recovery_media_survives_retry_loop_and_active_loading_without_inputs() {
        let now = Instant::now();
        let mut known = recovery_display_snapshot();
        known.capture_request = Some(CaptureRequest {
            session_id: "display-session".into(), request_id: 1, intent: None,
        });
        let mut app = App::new();
        app.apply_snapshot_at(known.clone(), now);
        app.activate(Field::Media(17, MediaAction::Pause));
        let loss_at = now + Duration::from_millis(500);
        let mut loss = recovery_display_loss(&known);
        loss.capture_request = None;
        app.apply_snapshot_at(loss.clone(), loss_at);
        assert_eq!(app.recovery_media_rows().unwrap()[0].position_ms, Some(20_500));
        assert!(app.take_actions().is_empty());
        loss.live = None;
        for (index, elapsed) in [1_000, 3_000, 7_000, 11_000, 15_000].into_iter().enumerate() {
            loss.pending = Some(Pending {
                id: format!("retry-{index}"), device: known.selected.as_ref().unwrap().peer.clone(),
                direction: if index % 2 == 0 { OfferDirection::Outgoing } else { OfferDirection::Incoming },
            });
            loss.approved = true;
            app.apply_snapshot_at(loss.clone(), loss_at + Duration::from_millis(elapsed));
            let rows = app.recovery_media_rows().unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].position_ms, Some(20_500));
            assert_eq!(rows[0].controls[1], ["Ⅱ"]);
        }
        let mut loading = known.clone();
        loading.capture_request = None;
        let live = loading.live.as_mut().unwrap();
        live.session_id = "new-active-loading".into();
        live.media = MediaSnapshot::default();
        app.apply_snapshot_at(loading.clone(), loss_at + Duration::from_secs(16));
        assert!(app.active_live().is_some());
        assert_eq!(app.recovery_media_rows().unwrap()[0].position_ms, Some(20_500));
        // Even contradictory stale capabilities in an unsupported/loading snapshot
        // cannot re-enable keyboard, pointer, seek, or an elapsed clock.
        loading.live.as_mut().unwrap().media.players = known.live.as_ref().unwrap().media.players.clone();
        app.apply_snapshot_at(loading.clone(), loss_at + Duration::from_secs(30));
        assert!(app.playback_clocks.is_empty());
        assert!(!app.fields().iter().any(|field| matches!(field, Field::Media(..) | Field::Seek(_))));
        app.activate(Field::Media(17, MediaAction::Pause));
        app.begin_pointer_seek(17, 1, 2);
        app.finish_pointer_seek();
        app.focus = Field::Media(17, MediaAction::Pause);
        app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        for _ in 0..app.fields().len() + 1 {
            app.key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
            assert!(!matches!(app.focus, Field::Media(..) | Field::Seek(_)));
        }
        assert!(app.take_actions().is_empty());
        assert_eq!(app.recovery_media_rows().unwrap()[0].position_ms, Some(20_500));
        // An identical inventory is still authoritative once supported/current.
        loading.live.as_mut().unwrap().media = known.live.as_ref().unwrap().media.clone();
        app.apply_snapshot_at(loading, loss_at + Duration::from_secs(31));
        assert!(app.recovery_media.is_none());
        app.activate(Field::Media(17, MediaAction::Pause));
        assert_eq!(app.take_actions().len(), 1);
    }

    #[test]
    fn recovery_media_does_not_reseed_after_pre_loss_local_intent_is_drained() {
        let now = Instant::now();
        for stop in [true, false] {
            let known = recovery_display_snapshot();
            let mut app = App::new();
            app.apply_snapshot_at(known.clone(), now);
            if stop {
                app.activate(Field::Disconnect);
            } else {
                app.send(DaemonCommand::SetPeerInput {
                    peer_id: "display-peer".into(), name: Some("New source".into()), duplex: false,
                });
            }
            assert_eq!(app.take_actions().len(), 1);
            // An unrelated same-owner status update is not source/stop acknowledgement.
            let mut intermediate = known.clone();
            intermediate.live.as_mut().unwrap().media.players[0].position_ms = Some(20_001);
            app.apply_snapshot_at(intermediate.clone(), now + Duration::from_millis(10));
            app.apply_snapshot_at(recovery_display_loss(&intermediate), now + Duration::from_millis(20));
            assert!(app.recovery_media.is_none());
            assert!(app.recovery_media_retired.is_some());
            let mut fresh = known;
            if stop {
                fresh.selected.as_mut().unwrap().id = "new-explicit-link".into();
                fresh.live.as_mut().unwrap().id = "new-explicit-link".into();
            } else {
                fresh.capture = Some("New source".into());
            }
            app.apply_snapshot_at(fresh.clone(), now + Duration::from_millis(30));
            assert!(app.recovery_media_retired.is_none());
            app.apply_snapshot_at(recovery_display_loss(&fresh), now + Duration::from_millis(40));
            assert!(app.recovery_media.is_some());
        }
    }

    #[test]
    fn recovery_media_failed_or_noop_intent_needs_a_different_active_session_to_release() {
        let now = Instant::now();
        for failed in [false, true] {
            for from_retained in [false, true] {
                let known = recovery_display_snapshot();
                let mut app = App::new();
                app.apply_snapshot_at(known.clone(), now);
                if from_retained {
                    let mut loss = recovery_display_loss(&known);
                    loss.live = None;
                    app.apply_snapshot_at(loss, now + Duration::from_millis(10));
                    assert!(app.recovery_media.is_some());
                }
                app.send(DaemonCommand::SetOutput(failed.then(|| "Unavailable device".into())));
                let action = app.take_actions().pop().unwrap();
                if failed {
                    app.show_action_error(action, "That output device is no longer available.".into());
                }
                assert_eq!(app.recovery_media_retired.as_ref().unwrap().session_id.as_deref(), Some("display-session"));
                if from_retained {
                    // A second request after teardown must preserve the known prior
                    // marker rather than replacing it with None and sticking forever.
                    app.send(DaemonCommand::SetOutput(None));
                    app.take_actions();
                    assert_eq!(app.recovery_media_retired.as_ref().unwrap().session_id.as_deref(), Some("display-session"));
                }
                // An old active snapshot, even after a failed or no-op request, is
                // deliberately insufficient to undo retirement in this Session.
                let mut same = known.clone();
                same.live.as_mut().unwrap().media.players[0].position_ms = Some(20_001);
                app.apply_snapshot_at(same.clone(), now + Duration::from_millis(20));
                app.apply_snapshot_at(recovery_display_loss(&same), now + Duration::from_millis(30));
                assert!(app.recovery_media.is_none());
                let mut waiting = recovery_display_loss(&same);
                waiting.live.as_mut().unwrap().session_id = "replacement-session".into();
                waiting.live.as_mut().unwrap().media = MediaSnapshot::default();
                app.apply_snapshot_at(waiting, now + Duration::from_millis(40));
                assert!(app.recovery_media_retired.is_some());
                let mut fresh = known;
                fresh.live.as_mut().unwrap().session_id = "replacement-session".into();
                app.apply_snapshot_at(fresh.clone(), now + Duration::from_millis(50));
                assert!(app.recovery_media_retired.is_none());
                app.apply_snapshot_at(recovery_display_loss(&fresh), now + Duration::from_millis(60));
                assert!(app.recovery_media.is_some());
            }
        }
        // View disposal and teardown can leave no prior Session marker at intent time.
        let known = recovery_display_snapshot();
        let mut app = App::new();
        app.apply_snapshot_at(known.clone(), now);
        let painter = Arc::new(());
        app.bind_media_control_view(&painter);
        let mut loss = recovery_display_loss(&known);
        loss.live = None;
        app.apply_snapshot_at(loss.clone(), now + Duration::from_millis(10));
        drop(painter);
        let disposed_at = now + Duration::from_millis(20);
        app.apply_snapshot_at(loss, disposed_at);
        app.send(DaemonCommand::SetOutput(None));
        app.take_actions();
        assert!(app.recovery_media_retired.as_ref().unwrap().session_id.is_none());
        app.apply_snapshot_at(known.clone(), disposed_at + Duration::from_millis(10));
        assert_eq!(app.recovery_media_retired.as_ref().unwrap().session_id.as_deref(), Some("display-session"));
        app.apply_snapshot_at(recovery_display_loss(&known), disposed_at + Duration::from_millis(20));
        assert!(app.recovery_media.is_none());
        let painter = Arc::new(());
        app.bind_media_control_view(&painter);
        let mut replacement = known;
        replacement.live.as_mut().unwrap().session_id = "subsequent-session".into();
        app.apply_snapshot_at(replacement.clone(), disposed_at + Duration::from_millis(30));
        assert!(app.recovery_media_retired.is_none());
        app.apply_snapshot_at(recovery_display_loss(&replacement), disposed_at + Duration::from_millis(40));
        assert!(app.recovery_media.is_some());
    }

    #[test]
    fn persistent_recovery_media_clears_on_selection_consent_and_inventory_boundaries() {
        let now = Instant::now();
        let known = recovery_display_snapshot();
        for boundary in 0..11 {
            let mut app = App::new();
            app.apply_snapshot_at(known.clone(), now);
            let mut loss = recovery_display_loss(&known);
            app.apply_snapshot_at(loss.clone(), now + Duration::from_millis(10));
            assert!(app.recovery_media.is_some());
            match boundary {
                0 => loss.recovering.as_mut().unwrap().id.push('!'),
                1 => loss.recovering.as_mut().unwrap().peer.id.push('!'),
                2 => loss.pending = Some(Pending {
                    id: "new-consent".into(), device: known.selected.as_ref().unwrap().peer.clone(),
                    direction: OfferDirection::Incoming,
                }),
                3 => loss.capture = Some("New source".into()),
                4 => loss.duplex_capture = Some("New duplex source".into()),
                5 => loss.output = Some("New output".into()),
                6 => loss.direction = Direction::Duplex,
                7 => loss.live.as_mut().unwrap().media.players.clear(), // supported=true: advertised absence
                8 => loss.live.as_mut().unwrap().media.players[0].title = Some("Replacement track".into()),
                9 => loss.capture_request = Some(CaptureRequest {
                    session_id: "display-session".into(), request_id: 2, intent: None,
                }),
                _ => loss.headphones = true,
            }
            app.apply_snapshot_at(loss, now + Duration::from_millis(20));
            assert!(app.recovery_media.is_none(), "boundary {boundary}");
        }
        for first_unknown in [false, true] {
            let mut known = known.clone();
            if first_unknown {
                let player = &mut known.live.as_mut().unwrap().media.players[0];
                player.playback = MediaPlayback::Unknown;
                player.title = Some("Metadata-only row".into());
            }
            let mut app = App::new();
            app.apply_snapshot_at(known.clone(), now);
            let mut consent = known.clone();
            consent.capture_request = Some(CaptureRequest {
                session_id: "display-session".into(), request_id: 42, intent: None,
            });
            app.apply_snapshot_at(consent.clone(), now + Duration::from_millis(10));
            assert!(app.recovery_media_retired.is_some());
            let mut loss = recovery_display_loss(&consent);
            app.apply_snapshot_at(loss.clone(), now + Duration::from_millis(20));
            assert!(app.recovery_media.is_none()); // unchanged pending consent is still retired
            loss.capture_request = None;
            app.apply_snapshot_at(loss, now + Duration::from_secs(15));
            assert!(app.recovery_media.is_none()); // teardown cleanup cannot clear the fence
            let mut loading = known.clone();
            loading.live.as_mut().unwrap().session_id = "post-consent-session".into();
            loading.live.as_mut().unwrap().media = MediaSnapshot::default();
            app.apply_snapshot_at(loading.clone(), now + Duration::from_secs(16));
            assert!(app.recovery_media.is_none()); // retirement release cannot copy its old source
            app.apply_snapshot_at(recovery_display_loss(&loading), now + Duration::from_secs(17));
            assert!(app.recovery_media.is_none());
        }
    }

    #[test]
    fn persistent_recovery_inventory_replaces_unknown_and_confirmed_empty_without_resurrection() {
        let now = Instant::now();
        let known = recovery_display_snapshot();
        let mut app = App::new();
        app.apply_snapshot_at(known.clone(), now);
        app.apply_snapshot_at(recovery_display_loss(&known), now + Duration::from_millis(10));
        let mut loading = known.clone();
        loading.live.as_mut().unwrap().session_id = "new-session".into();
        loading.live.as_mut().unwrap().media = MediaSnapshot::default();
        app.apply_snapshot_at(loading.clone(), now + Duration::from_secs(15));
        assert_eq!(app.recovery_media_rows().unwrap()[0].title, "Track");
        let mut foreign = loading.clone();
        foreign.live.as_mut().unwrap().id = "stale-unselected-link".into();
        foreign.live.as_mut().unwrap().media = known.live.as_ref().unwrap().media.clone();
        app.apply_snapshot_at(foreign, now + Duration::from_secs(16));
        assert!(app.recovery_media_rows().is_some());
        assert!(!app.fields().iter().any(|field| matches!(field, Field::Media(..) | Field::Seek(_))));
        let mut unknown = loading.clone();
        let mut row = known.live.as_ref().unwrap().media.players[0].clone();
        row.playback = MediaPlayback::Unknown;
        row.title = Some("Current unknown track".into());
        row.can_pause = false;
        row.position_ms = None;
        row.duration_ms = None;
        row.seek_token = None;
        unknown.live.as_mut().unwrap().media = MediaSnapshot { supported: true, players: vec![row] };
        app.apply_snapshot_at(unknown.clone(), now + Duration::from_secs(17));
        assert!(app.recovery_media.is_none());
        assert_eq!(app.live.as_ref().unwrap().media.players[0].title.as_deref(), Some("Current unknown track"));
        assert!(!app.fields().iter().any(|field| matches!(field, Field::Media(..) | Field::Seek(_))));
        app.apply_snapshot_at(recovery_display_loss(&unknown), now + Duration::from_secs(18));
        let current = &app.recovery_media_rows().unwrap()[0];
        assert_eq!(current.title, "Current unknown track");
        assert!(current.controls.iter().all(Vec::is_empty));
        assert!(!current.seek_shape && current.position_ms.is_none());
        unknown.live.as_mut().unwrap().media.players.clear();
        app.apply_snapshot_at(unknown, now + Duration::from_secs(19));
        app.apply_snapshot_at(loading.clone(), now + Duration::from_secs(20));
        assert!(app.recovery_media.is_none());
        let mut loss = recovery_display_loss(&loading);
        loss.live = None;
        app.apply_snapshot_at(loss, now + Duration::from_secs(30));
        assert!(app.recovery_media.is_none());
    }

    #[test]
    fn persistent_recovery_unknown_rows_keep_current_text_without_inventing_old_controls() {
        let now = Instant::now();
        for identity in 0..4 {
            let known = recovery_display_snapshot();
            let mut app = App::new();
            app.apply_snapshot_at(known.clone(), now);
            let mut unknown = known;
            let player = &mut unknown.live.as_mut().unwrap().media.players[0];
            player.playback = MediaPlayback::Unknown;
            player.can_pause = false;
            player.position_ms = None;
            player.duration_ms = None;
            player.seek_token = None;
            match identity {
                1 => player.title = Some("Replacement".into()),
                2 => player.title = None,
                3 => player.seek_token = Some(92),
                _ => (),
            }
            app.apply_snapshot_at(unknown.clone(), now + Duration::from_millis(100));
            app.apply_snapshot_at(recovery_display_loss(&unknown), now + Duration::from_millis(200));
            let rows = app.recovery_media_rows().unwrap();
            if identity == 0 {
                assert_eq!(rows[0].title, "Track");
                assert_eq!(rows[0].position_ms, Some(20_100));
                assert_eq!(rows[0].controls[1], ["Ⅱ"]);
            } else {
                assert!(rows[0].controls.iter().all(Vec::is_empty));
                assert!(!rows[0].seek_shape && rows[0].position_ms.is_none());
                assert_eq!(rows[0].title, match identity { 1 => "Replacement", 2 => "", _ => "Track" });
            }
        }
    }

    #[test]
    fn persistent_recovery_local_changes_disposal_and_first_unknown_never_invent_controls() {
        let now = Instant::now();
        let known = recovery_display_snapshot();
        for local_change in 0..3 {
            let mut app = App::new();
            app.apply_snapshot_at(known.clone(), now);
            let painter = Arc::new(());
            app.bind_media_control_view(&painter);
            let loss = recovery_display_loss(&known);
            app.apply_snapshot_at(loss.clone(), now + Duration::from_millis(10));
            match local_change {
                0 => app.activate(Field::Disconnect),
                1 => {
                    app.send(DaemonCommand::SetPeerInput {
                        peer_id: "other-peer".into(), name: Some("Elsewhere".into()), duplex: false,
                    });
                    assert!(app.recovery_media.is_some());
                    app.send(DaemonCommand::SetPeerInput {
                        peer_id: "display-peer".into(), name: Some("New source".into()), duplex: false,
                    });
                }
                _ => {
                    drop(painter);
                    assert!(app.recovery_media_rows().is_none());
                    app.apply_snapshot_at(loss, now + Duration::from_millis(12));
                }
            }
            assert!(app.recovery_media.is_none());
        }
        let mut unknown = known;
        unknown.live.as_mut().unwrap().media.players[0].playback = MediaPlayback::Unknown;
        let mut app = App::new();
        app.apply_snapshot_at(unknown.clone(), now);
        app.apply_snapshot_at(recovery_display_loss(&unknown), now + Duration::from_millis(10));
        let rows = app.recovery_media_rows().unwrap();
        assert_eq!(rows[0].title, "Track");
        assert!(rows[0].controls.iter().all(Vec::is_empty));
        assert!(!rows[0].seek_shape && rows[0].position_ms.is_none() && rows[0].duration_ms.is_none());
    }

    #[test]
    fn unavailable_media_layout_keeps_shapes_but_rejects_every_input_until_recovery() {
        let now = Instant::now();
        let mut known = seek_snapshot("layout-owner", Some(91));
        let player = &mut known.live.as_mut().unwrap().media.players[0];
        player.playback = MediaPlayback::Playing;
        player.can_pause = true;
        player.can_next = true;
        let mut app = App::new();
        app.apply_snapshot_at(known.clone(), now);
        app.activate(Field::Media(17, MediaAction::Pause));
        assert_eq!(app.actions.len(), 1);
        app.begin_pointer_seek(17, 1, 2);
        assert!(app.pointer_seek_player().is_some());

        let mut unavailable = known.clone();
        let player = &mut unavailable.live.as_mut().unwrap().media.players[0];
        player.playback = MediaPlayback::Unknown;
        player.can_pause = false;
        player.can_next = false;
        player.position_ms = None;
        player.duration_ms = None;
        player.seek_token = None;
        app.apply_snapshot_at(unavailable.clone(), now + Duration::from_millis(500));
        let player = &app.live.as_ref().unwrap().media.players[0];
        let layout = app.unavailable_media_layout(player).unwrap();
        assert!(layout.actions.iter().any(|(_, action)| *action == MediaAction::Pause));
        assert!(layout.actions.iter().any(|(_, action)| *action == MediaAction::Next));
        assert!(layout.seekable);
        assert_eq!(layout.position_ms, Some(20_500));
        assert_eq!(layout.duration_ms, Some(100_000));
        assert_eq!(app.media_position_at(player, now + Duration::from_secs(30)).0, Some(20_500));
        assert!(app.media_position_at(player, now + Duration::from_secs(30)).1.is_none());
        assert!(!player.can_pause && !player.can_next && player.seek_token.is_none());
        assert!(app.actions.is_empty());
        assert!(app.pointer_seek_player().is_none());
        assert!(!app.fields().iter().any(|field| matches!(field, Field::Media(..) | Field::Seek(_))));
        assert!(!matches!(app.focus, Field::Media(..) | Field::Seek(_)));
        app.activate(Field::Media(17, MediaAction::Pause));
        app.activate(Field::Media(17, MediaAction::Next));
        app.begin_pointer_seek(17, 1, 2);
        app.finish_pointer_seek();
        app.focus = Field::Media(17, MediaAction::Pause); // stale keyboard event
        app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        for _ in 0..app.fields().len() + 1 {
            app.key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
            assert!(!matches!(app.focus, Field::Media(..) | Field::Seek(_)));
        }
        assert!(app.take_actions().is_empty());
        unavailable.live.as_mut().unwrap().peer_name.push('!');
        app.apply_snapshot_at(unavailable, now + Duration::from_secs(40));
        assert_eq!(app.media_control_layouts[&17].position_ms, Some(20_500));
        app.apply_snapshot_at(known, now + Duration::from_secs(41));
        assert!(!app.media_control_layouts[&17].unavailable);
        app.activate(Field::Media(17, MediaAction::Pause));
        assert_eq!(app.take_actions().len(), 1);
        assert!(app.fields().contains(&Field::Seek(17)));
    }

    #[test]
    fn unavailable_media_freezes_only_the_replacement_owner_clock() {
        let now = Instant::now();
        for owner_change in 0..3 {
            let mut known = seek_snapshot("same-session", Some(91));
            known.live.as_mut().unwrap().media.players[0].playback = MediaPlayback::Playing;
            known.live.as_mut().unwrap().media.players[0].can_pause = true;
            let mut app = App::new();
            app.apply_snapshot_at(known.clone(), now);
            let mut replacement = known.clone();
            match owner_change {
                0 => replacement.live.as_mut().unwrap().id.push('!'),
                1 => replacement.live.as_mut().unwrap().peer = Some(Peer {
                    id: "replacement-peer".into(), name: "Replacement".into(), kind: PeerKind::Unknown,
                }),
                _ => replacement.live.as_mut().unwrap().stats.peer = Some("127.0.0.1:49761".parse().unwrap()),
            }
            // Same Session and identical media must still establish a new clock owner.
            app.apply_snapshot_at(replacement.clone(), now + Duration::from_secs(2));
            let player = &app.live.as_ref().unwrap().media.players[0];
            assert_eq!(app.media_position_at(player, now + Duration::from_secs(2)).0, Some(20_000));
            let player = &mut replacement.live.as_mut().unwrap().media.players[0];
            player.playback = MediaPlayback::Unknown;
            player.can_pause = false;
            player.position_ms = None;
            player.duration_ms = None;
            player.seek_token = None;
            app.apply_snapshot_at(replacement, now + Duration::from_millis(2_500));
            let player = &app.live.as_ref().unwrap().media.players[0];
            assert_eq!(app.unavailable_media_layout(player).unwrap().position_ms, Some(20_500));
            assert_eq!(app.media_position_at(player, now + Duration::from_secs(30)).0, Some(20_500));
            assert!(app.media_position_at(player, now + Duration::from_secs(30)).1.is_none());
        }
    }

    #[test]
    fn unavailable_media_layout_is_bounded_and_never_crosses_absence_or_owner_replacement() {
        let mut known = seek_snapshot("layout-owner", Some(91));
        known.live.as_mut().unwrap().media.players[0].can_play = true;
        let mut unknown = known.clone();
        unknown.live.as_mut().unwrap().media.players[0].playback = MediaPlayback::Unknown;
        // Even malformed Unknown input with old capabilities cannot become actionable.
        let player = &unknown.live.as_ref().unwrap().media.players[0];
        assert!(media_actions(player).next().is_none());
        assert!(seek_window(player).is_none());
        let mut first = App::new();
        first.apply_snapshot(unknown.clone());
        assert!(first.media_control_layouts.is_empty());
        for replacement in 0..6 {
            let mut app = App::new();
            app.apply_snapshot(known.clone());
            let mut next = unknown.clone();
            match replacement {
                0 => {
                    let mut removed = known.clone();
                    removed.live.as_mut().unwrap().media.players.clear();
                    app.apply_snapshot(removed);
                }
                1 => next.live.as_mut().unwrap().session_id.push('!'),
                2 => next.live.as_mut().unwrap().id.push('!'),
                3 => next.live.as_mut().unwrap().stats.peer = Some("127.0.0.1:49761".parse().unwrap()),
                4 => next.live.as_mut().unwrap().peer = Some(Peer {
                    id: "another-peer".into(), name: "Replacement".into(), kind: PeerKind::Unknown,
                }),
                _ => { app.apply_snapshot(DaemonSnapshot::default()); }
            }
            app.apply_snapshot(next);
            assert!(app.media_control_layouts.is_empty(), "replacement {replacement}");
        }
        let mut disposed = App::new();
        disposed.apply_snapshot(known.clone());
        let painter = Arc::new(());
        disposed.bind_media_control_view(&painter);
        disposed.apply_snapshot(unknown.clone());
        assert_eq!(disposed.media_control_layouts.len(), 1);
        drop(painter);
        // Even an otherwise identical snapshot must retire disposed view state.
        disposed.apply_snapshot(unknown);
        assert!(disposed.media_control_layouts.is_empty());
        let mut many = known;
        let sample = many.live.as_ref().unwrap().media.players[0].clone();
        many.live.as_mut().unwrap().media.players = (0..40).map(|id| {
            let mut player = sample.clone(); player.id = id; player
        }).collect();
        let mut app = App::new();
        app.apply_snapshot(many);
        assert_eq!(app.media_control_layouts.len(), MAX_MEDIA_CONTROL_LAYOUTS);
        drop(app);
        assert!(App::new().media_control_layouts.is_empty());
    }

    #[test]
    fn trackless_timeline_shape_clears_at_the_existing_layout_boundaries() {
        let known = seek_snapshot("layout-owner", Some(91));
        let mut trackless = known.clone();
        let player = &mut trackless.live.as_mut().unwrap().media.players[0];
        player.playback = MediaPlayback::Unknown;
        player.title = None;
        player.position_ms = None;
        player.duration_ms = None;
        player.seek_token = None;

        let shape = |app: &App| {
            let player = app.active_live()?.media.players.first()?;
            app.unavailable_media_layout(player)?.trackless_timeline
        };
        for reset in ["title", "token", "name", "removal", "session", "view", "no timeline"] {
            let mut app = App::new();
            let view = Arc::new(());
            app.bind_media_control_view(&view);
            app.apply_snapshot(known.clone());
            app.apply_snapshot(trackless.clone());
            assert_eq!(shape(&app), Some(MediaTimelineShape::Progress {
                elapsed_columns: 4,
                total_columns: 4,
            }));

            let mut boundary = trackless.clone();
            let live = boundary.live.as_mut().unwrap();
            let replacement_view = Arc::new(());
            match reset {
                "title" => live.media.players[0].title = Some("Track".into()),
                "token" => live.media.players[0].seek_token = Some(91),
                "name" => live.media.players[0].name.push('!'),
                "removal" => live.media.players.clear(),
                "session" => live.session_id.push('!'),
                "view" => app.bind_media_control_view(&replacement_view),
                "no timeline" => {
                    boundary = seek_snapshot("layout-owner", None);
                    let player = &mut boundary.live.as_mut().unwrap().media.players[0];
                    player.position_ms = None;
                    player.duration_ms = None;
                }
                _ => unreachable!(),
            }
            app.apply_snapshot(boundary);
            assert!(shape(&app).is_none(), "{reset} retained the timeline");
            app.apply_snapshot(trackless.clone());
            assert!(shape(&app).is_none(), "{reset} let the timeline return");
        }
    }

    #[test]
    fn passive_timeline_replaces_an_old_seekable_shape() {
        let known = seek_snapshot("layout-owner", Some(91));
        let mut trackless = known.clone();
        let player = &mut trackless.live.as_mut().unwrap().media.players[0];
        player.playback = MediaPlayback::Unknown;
        player.title = None;
        player.position_ms = None;
        player.duration_ms = None;
        player.seek_token = None;
        let mut app = App::new();
        app.apply_snapshot(known);
        app.apply_snapshot(trackless.clone());
        assert_eq!(app.media_control_layouts[&17].trackless_timeline, Some(
            MediaTimelineShape::Progress { elapsed_columns: 4, total_columns: 4 },
        ));

        let mut passive = seek_snapshot("layout-owner", None);
        let player = &mut passive.live.as_mut().unwrap().media.players[0];
        player.position_ms = Some(36_000_000);
        player.duration_ms = None;
        app.apply_snapshot(passive.clone());
        assert!(app.media_control_layouts[&17].trackless_timeline.is_none());
        assert!(!app.fields().contains(&Field::Seek(17)));

        let player = &mut passive.live.as_mut().unwrap().media.players[0];
        player.playback = MediaPlayback::Unknown;
        player.position_ms = None;
        app.apply_snapshot(passive);
        let still_titled = &app.media_control_layouts[&17];
        assert!(still_titled.unavailable && still_titled.trackless_timeline.is_none());
        assert_eq!(still_titled.position_ms, Some(36_000_000));

        app.apply_snapshot(trackless.clone());
        // Force another same-owner update after the cached times have been cleared.
        trackless.live.as_mut().unwrap().peer_name.push('!');
        app.apply_snapshot(trackless);
        let layout = &app.media_control_layouts[&17];
        assert_eq!(layout.trackless_timeline, Some(MediaTimelineShape::Elapsed { time_columns: 8 }));
        assert!(layout.position_ms.is_none() && layout.duration_ms.is_none());
        assert!(layout.track_title.is_none() && layout.track_token.is_none() && !layout.seekable);
    }

    fn direction_fixture(saved: bool) -> (App, DaemonSnapshot) {
        let device = Peer {
            id: "direction-peer".into(),
            name: "Phone".into(),
            kind: PeerKind::Android,
        };
        let mut snapshot = if saved {
            DaemonSnapshot {
                listening: true,
                peers: vec![device.clone()],
                known_peers: vec![device.clone()],
                ..DaemonSnapshot::default()
            }
        } else {
            let mut state = seek_snapshot("direction-session", None);
            state.live.as_mut().unwrap().peer = Some(device.clone());
            state
        };
        snapshot.direction = Direction::Send;
        let mut app = App::new();
        app.apply_snapshot(snapshot.clone());
        app.activate(if saved {
            Field::SavedPeerAudio(0)
        } else {
            Field::PeerAudio
        });
        (app, snapshot)
    }

    #[test]
    fn status_outage_preserves_settings_edits_and_exposes_staleness_over_other_notices() {
        let (mut app, snapshot) = direction_fixture(false);
        app.activate(Field::PeerReceive);
        assert_eq!(app.direction_edits.len(), 1);
        assert_eq!(app.peer_audio_toggle_direction(), Direction::Duplex);
        app.help();
        app.notice = Some(Notice::Info("Earlier notice".into()));
        // A busy service controller must not hide stale status on an attached UI.
        assert!(app.daemon_status_unavailable(None));
        assert!(app.attached && app.status_stale);
        assert!(app.overlay.is_some());
        assert!(app.state == snapshot);
        assert_eq!(app.direction_edits.len(), 1);
        assert_eq!(app.peer_audio_toggle_direction(), Direction::Duplex);
        assert!(matches!(app.visible_notice(), Some(Notice::Error(message))
            if message.contains("Showing last known status")));
        let action = app.take_actions().pop().unwrap();
        assert!(matches!(
            action.command,
            DaemonCommand::SetPeerReceive { enabled: true, .. }
        ));
        assert!(app.finish_direction_edit(&action));
        assert!(app.apply_status(snapshot, Instant::now()));
        assert!(!app.status_stale);
        assert!(app.overlay.is_some());
        assert!(
            matches!(app.visible_notice(), Some(Notice::Info(message)) if message == "Earlier notice")
        );
        assert!(app.take_actions().is_empty());
    }

    #[test]
    fn retained_status_never_replays_unsent_media_or_seek_and_still_allows_disconnect() {
        let mut app = App::new();
        let mut snapshot = seek_snapshot("first", Some(11));
        snapshot.live.as_mut().unwrap().media.players[0].can_play = true;
        app.apply_snapshot(snapshot.clone());
        app.activate(Field::Media(17, MediaAction::Play));
        app.begin_pointer_seek(17, 2, 5);
        app.finish_pointer_seek();
        assert_eq!(app.actions.len(), 2);
        assert!(app.pending_seeks.contains_key(&17));
        app.begin_pointer_seek(17, 3, 5);
        assert!(app.pointer_seek_player().is_some());

        app.daemon_status_unavailable(Some("Could not refresh VOW status.".into()));
        assert!(app.state == snapshot);
        assert!(app.fields().contains(&Field::Media(17, MediaAction::Play)));
        assert!(app.take_actions().is_empty());
        assert!(app.pending_seeks.is_empty());
        assert!(app.pointer_seek_player().is_none());
        // A new click may use the independent action channel. Another failed
        // status poll must neither erase it nor replay it after dispatch.
        app.activate(Field::Media(17, MediaAction::Play));
        app.begin_pointer_seek(17, 4, 5);
        app.finish_pointer_seek();
        app.daemon_status_unavailable(None);
        assert_eq!(
            app.take_commands(),
            [DaemonCommand::MediaAction {
                session_id: "first".into(),
                player_id: 17,
                action: MediaAction::Play,
            }]
        );
        app.daemon_status_unavailable(None);
        assert!(app.take_actions().is_empty());
        assert!(app.pending_seeks.is_empty());

        app.disconnect();
        assert_eq!(
            app.take_commands(),
            [DaemonCommand::Disconnect {
                link_id: "seek-link".into()
            }]
        );
        snapshot.live.as_mut().unwrap().session_id = "replacement".into();
        snapshot.live.as_mut().unwrap().media.players[0].seek_token = Some(12);
        app.apply_status(snapshot, Instant::now());
        app.finish_pointer_seek();
        assert!(app.take_actions().is_empty());
        app.activate(Field::Media(17, MediaAction::Play));
        assert_eq!(
            app.take_commands(),
            [DaemonCommand::MediaAction {
                session_id: "replacement".into(),
                player_id: 17,
                action: MediaAction::PlayPause,
            }]
        );
    }

    #[test]
    fn seek_cannot_start_from_stale_status_and_commit_after_same_track_recovers() {
        let mut app = App::new();
        let snapshot = seek_snapshot("same-session", Some(11));
        app.apply_snapshot(snapshot.clone());
        app.daemon_status_unavailable(None);
        app.begin_pointer_seek(17, 4, 5);
        assert!(app.pointer_seek_player().is_none());
        app.apply_status(snapshot, Instant::now());
        app.finish_pointer_seek();
        assert!(app.take_actions().is_empty());
        assert!(app.pending_seeks.is_empty());
        // Only a new gesture on the fresh presentation may send a seek.
        app.begin_pointer_seek(17, 1, 5);
        app.finish_pointer_seek();
        assert_eq!(
            app.take_commands(),
            [DaemonCommand::SeekMedia {
                session_id: "same-session".into(),
                player_id: 17,
                track_token: 11,
                position_ms: 20_000,
            }]
        );
    }

    #[test]
    fn rapid_direction_toggles_emit_opposite_edits_before_any_reply() {
        for saved in [false, true] {
            let (mut app, _) = direction_fixture(saved);
            app.activate(Field::PeerReceive);
            app.activate(Field::PeerReceive);
            let enabled = app
                .take_commands()
                .into_iter()
                .map(|command| match command {
                    DaemonCommand::SetPeerReceive { enabled, .. } if !saved => enabled,
                    DaemonCommand::SetSavedPeerAudio {
                        edit: SavedAudioEdit::Receive(enabled),
                        ..
                    } if saved => enabled,
                    unexpected => panic!("unexpected command: {unexpected:?}"),
                })
                .collect::<Vec<_>>();
            assert_eq!(enabled, [true, false]);
        }
    }

    #[test]
    fn direction_intent_survives_an_old_status_and_intermediate_reply() {
        let (mut app, initial) = direction_fixture(false);
        app.activate(Field::PeerReceive);
        assert_eq!(app.peer_audio_toggle_direction(), Direction::Duplex);
        assert_eq!(app.peer_audio_direction(), Direction::Send);

        app.apply_snapshot(initial.clone());
        app.activate(Field::PeerReceive);
        let mut actions = app.take_actions().into_iter();
        let first = actions.next().unwrap();
        let second = actions.next().unwrap();

        assert!(!app.finish_direction_edit(&first));
        let mut intermediate = initial;
        intermediate.direction = Direction::Duplex;
        app.apply_snapshot(intermediate);

        assert_eq!(app.peer_audio_toggle_direction(), Direction::Send);
        app.show_action_error(first, "An older request failed.".into());
        assert!(app.peer_notices().next().is_none());

        app.show_action_error(second, "The current request failed.".into());
        assert_eq!(app.peer_audio_toggle_direction(), Direction::Duplex);
        assert!(app.peer_notices().any(|notice| {
            notice.message == Notice::Error("The current request failed.".into())
        }));
    }

    #[test]
    fn direction_timeout_waits_for_a_fresh_status_even_when_it_is_unchanged() {
        for applied in [false, true] {
            let (mut app, initial) = direction_fixture(false);
            let now = Instant::now();
            app.activate(Field::PeerReceive);
            let action = app.take_actions().pop().unwrap();
            app.apply_status(initial.clone(), now);
            assert_eq!(app.peer_audio_toggle_direction(), Direction::Duplex);

            assert!(app.wait_for_direction_confirmation(&action, now));
            let mut unrelated_reply = initial.clone();
            unrelated_reply.nearby_refreshing = true;
            app.apply_snapshot_at(unrelated_reply.clone(), now);
            assert_eq!(app.peer_audio_toggle_direction(), Direction::Duplex);
            assert!(app.peer_notices().next().is_none());

            if applied {
                unrelated_reply.direction = Direction::Duplex;
            }
            assert!(app.apply_status(unrelated_reply, now));
            assert_eq!(
                app.peer_audio_toggle_direction(),
                app.peer_audio_direction()
            );
            assert!(app.direction_edits.is_empty());
        }
    }

    #[test]
    fn awaiting_direction_confirmation_is_bounded_and_never_spills_into_a_new_intent() {
        let (mut app, initial) = direction_fixture(false);
        let now = Instant::now();
        let timeout = now + DIRECTION_CONFIRMATION_WINDOW;
        app.activate(Field::PeerReceive);
        let first = app.take_actions().pop().unwrap();
        assert!(app.wait_for_direction_confirmation(&first, now));
        assert!(!app.expire_direction_confirmations(now));

        app.activate(Field::PeerReceive);
        let second = app.take_actions().pop().unwrap();
        assert!(!app.wait_for_direction_confirmation(&first, now));
        assert!(!app.expire_direction_confirmations(timeout));
        assert!(app.wait_for_direction_confirmation(&second, timeout));
        assert!(app.expire_direction_confirmations(timeout + DIRECTION_CONFIRMATION_WINDOW));
        assert!(app.direction_edits.is_empty());

        app.activate(Field::PeerReceive);
        let third = app.take_actions().pop().unwrap();
        assert!(app.wait_for_direction_confirmation(&third, now));
        assert!(app.daemon_unavailable(Some("daemon stopped".into())));
        app.apply_status(initial, now);
        assert_eq!(app.peer_audio_toggle_direction(), Direction::Send);
        assert!(app.direction_edits.is_empty());
    }

    #[test]
    fn direction_replies_retire_each_toggle_independently() {
        let (mut app, mut snapshot) = direction_fixture(false);
        app.activate(Field::PeerSend);
        app.activate(Field::PeerReceive);
        assert_eq!(app.peer_audio_toggle_direction(), Direction::Receive);
        assert_eq!(app.peer_audio_direction(), Direction::Send);
        let mut actions = app.take_actions().into_iter();
        let send = actions.next().unwrap();
        let receive = actions.next().unwrap();

        assert!(app.finish_direction_edit(&send));
        snapshot.direction = Direction::Paused;
        app.apply_snapshot(snapshot.clone());
        assert_eq!(app.peer_audio_toggle_direction(), Direction::Receive);

        assert!(app.finish_direction_edit(&receive));
        snapshot.direction = Direction::Receive;
        app.apply_snapshot(snapshot);
        assert_eq!(app.peer_audio_toggle_direction(), Direction::Receive);
        assert!(app.direction_edits.is_empty());
    }

    #[test]
    fn direction_intent_does_not_cross_a_new_link_for_the_same_peer() {
        let (mut app, mut snapshot) = direction_fixture(false);
        app.activate(Field::PeerReceive);
        let action = app.take_actions().pop().unwrap();
        snapshot.live.as_mut().unwrap().id = "replacement-link".into();
        app.apply_snapshot(snapshot);
        assert_eq!(app.peer_audio_toggle_direction(), Direction::Send);
        assert!(!app.finish_direction_edit(&action));
    }

    #[test]
    fn center_media_click_preserves_the_displayed_intent_while_status_is_stale() {
        for (playback, action) in [
            (MediaPlayback::Paused, MediaAction::Play),
            (MediaPlayback::Playing, MediaAction::Pause),
        ] {
            let mut snapshot = seek_snapshot("media-link", None);
            let player = &mut snapshot.live.as_mut().unwrap().media.players[0];
            player.playback = playback;
            player.can_play = true;
            player.can_pause = true;
            let mut app = App::new();
            app.apply_snapshot(snapshot);
            app.daemon_status_unavailable(None);
            app.activate(Field::Media(17, action));
            assert_eq!(
                app.take_commands(),
                [DaemonCommand::MediaAction {
                    session_id: "media-link".into(),
                    player_id: 17,
                    action,
                }]
            );
            assert!(app.take_actions().is_empty());
        }
    }

    #[test]
    fn repeated_center_media_actions_toggle_without_waiting_for_a_snapshot() {
        let command = |action| DaemonCommand::MediaAction {
            session_id: "media-link".into(),
            player_id: 17,
            action,
        };
        for (playback, action) in [
            (MediaPlayback::Paused, MediaAction::Play),
            (MediaPlayback::Playing, MediaAction::Pause),
        ] {
            let mut snapshot = seek_snapshot("media-link", None);
            let player = &mut snapshot.live.as_mut().unwrap().media.players[0];
            player.playback = playback;
            player.can_play = true;
            player.can_pause = true;
            player.can_next = true;
            let mut app = App::new();
            app.apply_snapshot(snapshot);

            let center = Field::Media(17, action);
            app.activate(center);
            app.activate(center);
            app.activate(Field::Media(17, MediaAction::Next));

            assert_eq!(
                app.take_commands(),
                [
                    command(MediaAction::PlayPause),
                    command(MediaAction::PlayPause),
                    command(MediaAction::Next),
                ]
            );
        }
    }

    #[test]
    fn media_clock_advances_independently_of_polling_and_tracks_transport_changes() {
        let mut app = App::new();
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let displayed = |app: &App, index: usize, ms| {
            let (position, deadline) =
                app.media_position_at(&app.active_live().unwrap().media.players[index], at(ms));
            (position, deadline.is_some())
        };
        let mut snapshot = seek_snapshot("first", Some(11));
        let original = snapshot
            .live
            .as_mut()
            .unwrap()
            .media
            .players
            .first_mut()
            .unwrap();
        original.playback = MediaPlayback::Playing;
        let mut second = original.clone();
        second.id = 18;
        second.position_ms = None;
        second.seek_token = None;
        snapshot.live.as_mut().unwrap().media.players.push(second);
        app.apply_snapshot_at(snapshot.clone(), at(0));
        assert_eq!(displayed(&app, 0, 900), (Some(20_900), true));
        assert_eq!(displayed(&app, 1, 900), (None, false));

        let live = snapshot.live.as_mut().unwrap();
        live.stats.rtt_ms = Some(12.0);
        live.media.players[1].position_ms = Some(0);
        app.apply_snapshot_at(snapshot.clone(), at(1_000));
        assert_eq!(displayed(&app, 0, 1_125), (Some(21_125), true));
        assert_eq!(displayed(&app, 1, 1_125), (Some(125), true));

        let first = &mut snapshot.live.as_mut().unwrap().media.players[0];
        first.position_ms = Some(21_250);
        app.apply_snapshot_at(snapshot.clone(), at(1_350));
        assert_eq!(displayed(&app, 0, 1_350), (Some(21_350), true));

        snapshot.live.as_mut().unwrap().media.players[0].playback = MediaPlayback::Paused;
        app.apply_snapshot_at(snapshot.clone(), at(1_400));
        assert_eq!(displayed(&app, 0, 1_900), (Some(21_350), false));
        assert_eq!(displayed(&app, 1, 1_900), (Some(900), true));

        let first = &mut snapshot.live.as_mut().unwrap().media.players[0];
        first.position_ms = Some(21_300);
        app.apply_snapshot_at(snapshot.clone(), at(2_000));
        assert_eq!(displayed(&app, 0, 2_000), (Some(21_300), false));
        snapshot.live.as_mut().unwrap().media.players[0].playback = MediaPlayback::Playing;
        app.apply_snapshot_at(snapshot.clone(), at(2_050));
        assert_eq!(displayed(&app, 0, 2_100), (Some(21_350), true));

        snapshot.live.as_mut().unwrap().media.players[0].position_ms = Some(20_000);
        app.apply_snapshot_at(snapshot.clone(), at(2_150));
        assert_eq!(displayed(&app, 0, 2_150), (Some(20_000), true));
        snapshot.live.as_mut().unwrap().media.players[0].seek_token = Some(12);
        app.apply_snapshot_at(snapshot.clone(), at(2_650));
        assert_eq!(displayed(&app, 0, 2_650), (Some(20_000), true));
        assert_eq!(displayed(&app, 0, 5_649), (Some(22_999), true));
        assert_eq!(displayed(&app, 0, 5_650), (Some(23_000), false));
        assert!(!app.apply_snapshot_at(snapshot.clone(), at(7_000)));
        assert_eq!(displayed(&app, 0, 8_000), (Some(23_000), false));

        snapshot.live.as_mut().unwrap().media.players[0].playback = MediaPlayback::Paused;
        app.apply_snapshot_at(snapshot.clone(), at(8_050));
        snapshot.live.as_mut().unwrap().media.players[0].playback = MediaPlayback::Playing;
        app.apply_snapshot_at(snapshot.clone(), at(8_100));
        assert_eq!(displayed(&app, 0, 8_150), (Some(23_000), false));

        let mut near_end = snapshot.clone();
        near_end.live.as_mut().unwrap().media.players[0].position_ms = Some(99_500);
        app.apply_snapshot_at(near_end, at(8_200));
        assert_eq!(displayed(&app, 0, 8_750), (Some(100_000), false));

        app.clear_daemon();
        app.apply_snapshot_at(snapshot, at(9_000));
        assert_eq!(displayed(&app, 0, 9_025), (Some(20_025), true));
    }

    #[test]
    fn media_seek_preview_overrides_the_playing_clock_until_confirmation() {
        let start = Instant::now();
        let mut app = App::new();
        let mut snapshot = seek_snapshot("first", Some(11));
        snapshot.live.as_mut().unwrap().media.players[0].playback = MediaPlayback::Playing;
        app.apply_snapshot_at(snapshot.clone(), start);
        app.begin_pointer_seek(17, 3, 4);
        let now = Instant::now();
        let displayed = |app: &App, now| {
            app.media_position_at(&app.active_live().unwrap().media.players[0], now)
        };
        let (position, advancing) = displayed(&app, now);
        assert_eq!(position, Some(75_000));
        assert!(advancing.is_none());
        app.finish_pointer_seek();
        let (position, advancing) = displayed(&app, now);
        assert_eq!(position, Some(75_000));
        assert!(advancing.is_none());
        snapshot.live.as_mut().unwrap().media.players[0].position_ms = Some(75_400);
        app.apply_snapshot_at(snapshot, now);
        let (position, advancing) = displayed(&app, now + Duration::from_millis(100));
        assert_eq!(position, Some(75_500));
        assert_eq!(
            advancing.unwrap().until,
            now + Duration::from_millis(PLAYBACK_PROJECTION_LIMIT_MS)
        );
    }

    #[test]
    fn media_clock_learns_half_and_double_speed_without_reversing_on_sample_arrival() {
        for rate in [500, 2_000] {
            let mut app = App::new();
            let start = Instant::now();
            let at = |ms| start + Duration::from_millis(ms);
            let current = |app: &App, ms| {
                app.media_position_at(&app.active_live().unwrap().media.players[0], at(ms))
            };
            let mut snapshot = seek_snapshot("rate", Some(11));
            snapshot.live.as_mut().unwrap().media.players[0].playback = MediaPlayback::Playing;
            app.apply_snapshot_at(snapshot.clone(), at(0));
            for sample in 1..=3 {
                let timestamp = 1_000 * sample;
                let before = current(&app, timestamp).0.unwrap();
                snapshot.live.as_mut().unwrap().media.players[0].position_ms =
                    Some(20_000 + sample * rate);
                app.apply_snapshot_at(snapshot.clone(), at(timestamp));
                assert!(current(&app, timestamp).0.unwrap() >= before);
                if rate == 2_000 && sample == 1 {
                    assert_eq!(app.playback_clocks[&17].rate, NORMAL_PLAYBACK_RATE);
                }
            }
            assert_eq!(app.playback_clocks[&17].rate, rate);
            let (position, advancing) = current(&app, 3_000);
            assert_eq!(position, Some(20_000 + 3 * rate));
            assert_eq!(
                current(&app, 4_200).0,
                Some(20_000 + 4_200 * rate / NORMAL_PLAYBACK_RATE)
            );
            assert_eq!(
                advancing.unwrap().next_frame(1_000, Duration::ZERO),
                at(3_000 + 1_000_000 / rate)
            );
            let (position, advancing) = current(&app, 6_200);
            assert_eq!(position, Some(20_000 + 6 * rate));
            assert!(advancing.is_none());

            // A backward provider seek is authoritative and is not a playback speed sample.
            snapshot.live.as_mut().unwrap().media.players[0].position_ms = Some(10_000);
            app.apply_snapshot_at(snapshot, at(6_500));
            assert_eq!(current(&app, 6_500).0, Some(10_000));
        }
    }

    #[test]
    fn same_raw_seek_waits_for_changed_provider_position_even_after_applied() {
        let mut app = App::new();
        let now = Instant::now();
        let mut snapshot = seek_snapshot("same-raw", Some(11));
        snapshot.live.as_mut().unwrap().media.players[0].playback = MediaPlayback::Playing;
        app.apply_snapshot_at(snapshot.clone(), now - Duration::from_millis(2_100));
        let position = |app: &App, now| {
            app.media_position_at(&app.active_live().unwrap().media.players[0], now)
                .0
        };
        assert_eq!(position(&app, now), Some(22_100));
        app.begin_pointer_seek(17, 1, 5);
        app.finish_pointer_seek();
        snapshot.live.as_mut().unwrap().media_action_status = MediaActionStatus::Applied;
        app.apply_snapshot_at(snapshot.clone(), now + Duration::from_millis(60));
        assert_eq!(
            position(&app, now + Duration::from_millis(60)),
            Some(20_000)
        );
        assert_eq!(app.seek_preview(17), Some(20_000));

        assert_eq!(
            position(&app, now + Duration::from_millis(1_300)),
            Some(20_000)
        );
        app.playback_clocks.get_mut(&17).unwrap().rate = 2_000;
        snapshot.live.as_mut().unwrap().media.players[0].position_ms = Some(22_800);
        app.apply_snapshot_at(snapshot, now + Duration::from_millis(1_400));
        assert_eq!(
            position(&app, now + Duration::from_millis(1_450)),
            Some(22_900)
        );
        assert_eq!(app.seek_preview(17), None);
    }

    #[test]
    fn rejected_seek_only_clears_its_own_local_attempt() {
        let mut app = App::new();
        app.apply_snapshot(seek_snapshot("first", Some(11)));
        app.begin_pointer_seek(17, 2, 5);
        app.finish_pointer_seek();
        let first = app.take_actions().pop().unwrap();
        app.begin_pointer_seek(17, 2, 5);
        app.finish_pointer_seek();
        let second = app.take_actions().pop().unwrap();
        assert_eq!(first.command, second.command);
        app.show_action_error(first, "previous request rejected".into());
        assert_eq!(app.seek_preview(17), Some(40_000));
        app.show_action_error(second, "latest request rejected".into());
        assert_eq!(app.seek_preview(17), None);
    }

    #[test]
    fn media_feedback_follows_local_admission_then_native_confirmation() {
        use crate::{ipc::Update, DaemonStatus};

        let now = Instant::now();
        let mut app = App::new();
        let mut daemon = DaemonStatus::default();
        let mut snapshot = seek_snapshot("media-link", Some(11));
        snapshot.live.as_mut().unwrap().media.players[0].can_play = true;
        app.apply_snapshot_at(snapshot.clone(), now);
        app.activate(Field::Media(17, MediaAction::Play));
        app.begin_pointer_seek(17, 3, 5);
        app.finish_pointer_seek();
        let mut actions = app.take_actions().into_iter();
        let play = actions.next().unwrap();
        let seek = actions.next().unwrap();
        assert!(actions.next().is_none());
        assert_eq!(app.media_pending_feedback(), Some("Sending player command…"));

        snapshot.live.as_mut().unwrap().media_action_status = MediaActionStatus::Pending;
        assert!(daemon.update(&mut app, Update::Action(play, Ok(snapshot.clone())), now));
        assert_eq!(app.media_pending_feedback(), Some("Sending player command…"));
        assert_eq!(app.seek_preview(17), Some(60_000));
        assert!(daemon.update(
            &mut app,
            Update::Action(seek, Err(io::Error::other("Seek rejected."))),
            now,
        ));
        assert_eq!(app.seek_preview(17), None);
        assert_eq!(app.media_pending_feedback(), Some("Waiting for the player…"));

        snapshot.live.as_mut().unwrap().media_action_status = MediaActionStatus::Applied;
        assert!(daemon.update(&mut app, Update::Status(Ok(snapshot)), now));
        assert_eq!(app.media_pending_feedback(), None);
    }

    #[test]
    fn replaced_media_owner_discards_only_its_admission_feedback() {
        let mut app = App::new();
        let mut before = seek_snapshot("old-media", Some(11));
        let live = before.live.as_mut().unwrap();
        live.media.players[0].can_play = true;
        live.peer = Some(Peer {
            id: "phone".into(),
            name: "Phone".into(),
            kind: PeerKind::Android,
        });
        app.apply_snapshot(before.clone());
        let play = Field::Media(17, MediaAction::Play);

        app.activate(play);
        let old = app.take_actions().pop().unwrap();
        assert_eq!(app.media_pending_feedback(), Some("Sending player command…"));

        let mut replacement = before;
        replacement.live.as_mut().unwrap().session_id = "new-media".into();
        app.apply_snapshot(replacement.clone());
        assert_eq!(app.media_pending_feedback(), None);
        assert!(app.pending_media_admissions.is_empty());
        app.activate(play);
        let current = app.take_actions().pop().unwrap();

        app.show_action_error(old, "Old player command rejected.".into());
        assert!(app.peer_notices().next().is_none());
        assert_eq!(app.media_pending_feedback(), Some("Sending player command…"));
        assert!(app.finish_media_admission(&current));
        replacement.live.as_mut().unwrap().media_action_status = MediaActionStatus::Failed;
        app.apply_snapshot(replacement);
        assert_eq!(app.media_pending_feedback(), None);
        assert_eq!(
            app.active_live().unwrap().media_error(),
            Some("The player could not perform that action."),
        );
    }

    #[test]
    fn seek_drafts_commit_once_and_cancel_if_the_track_or_session_changes() {
        let mut app = App::new();
        app.apply_snapshot(seek_snapshot("first", Some(11)));
        app.begin_pointer_seek(17, 4, 8);
        app.move_pointer_seek(7, 8);
        assert_eq!(app.seek_preview(17), Some(87_500));
        assert!(app.take_commands().is_empty());
        app.finish_pointer_seek();
        app.finish_pointer_seek();
        assert_eq!(
            app.take_commands(),
            [DaemonCommand::SeekMedia {
                session_id: "first".into(),
                player_id: 17,
                track_token: 11,
                position_ms: 87_500,
            }]
        );

        app.activate(Field::Seek(17));
        app.key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE));
        app.key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
        assert_eq!(app.seek_preview(17), Some(5_000));
        assert!(app.take_commands().is_empty());
        app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(
            app.take_commands(),
            [DaemonCommand::SeekMedia {
                session_id: "first".into(),
                player_id: 17,
                track_token: 11,
                position_ms: 5_000,
            }]
        );

        app.begin_pointer_seek(17, 0, 8);
        app.apply_snapshot(seek_snapshot("first", Some(12)));
        app.finish_pointer_seek();
        app.begin_pointer_seek(17, 8, 8);
        app.apply_snapshot(seek_snapshot("second", Some(12)));
        app.finish_pointer_seek();
        assert!(app.take_commands().is_empty());

        app.activate(Field::Seek(17));
        app.key(KeyEvent::new(KeyCode::End, KeyModifiers::NONE));
        app.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(!app.keyboard_seeking());
        assert!(app.take_commands().is_empty());

        app.apply_snapshot(seek_snapshot("second", None));
        assert!(!app.fields().contains(&Field::Seek(17)));
        app.activate(Field::Seek(17));
        assert_eq!(app.seek_preview(17), None);
    }

    #[test]
    fn committed_seek_keeps_the_thumb_until_authoritative_metadata_or_timeout() {
        let mut app = App::new();
        let mut snapshot = seek_snapshot("first", Some(11));
        app.apply_snapshot(snapshot.clone());
        app.begin_pointer_seek(17, 3, 4);
        app.finish_pointer_seek();
        assert_eq!(app.seek_preview(17), Some(75_000));
        assert_eq!(app.take_commands().len(), 1);

        snapshot.live.as_mut().unwrap().media_action_status = MediaActionStatus::Applied;
        app.apply_snapshot(snapshot.clone());
        assert_eq!(app.seek_preview(17), Some(75_000));
        app.activate(Field::Seek(17));
        assert_eq!(app.seek_preview(17), Some(75_000));
        app.cancel_seek();

        snapshot.live.as_mut().unwrap().media.players[0].position_ms = Some(75_400);
        app.apply_snapshot(snapshot.clone());
        assert_eq!(app.seek_preview(17), None);

        app.begin_pointer_seek(17, 0, 4);
        app.finish_pointer_seek();
        assert_eq!(app.seek_preview(17), Some(0));
        app.pending_seeks.get_mut(&17).unwrap().until = Instant::now();
        assert!(app.tick());
        assert_eq!(app.seek_preview(17), None);

        app.begin_pointer_seek(17, 0, 4);
        app.finish_pointer_seek();
        snapshot.live.as_mut().unwrap().media.players[0].seek_token = Some(12);
        app.apply_snapshot(snapshot);
        assert_eq!(app.seek_preview(17), None);
    }

    fn start_host(app: &mut Engine, key: PairingKey) -> SocketAddr {
        app.preferences.set_test_local_id(TEST_PREFERENCE_LOCAL_ID);
        let socket = UdpSocket::bind(LOOPBACK).unwrap();
        let bind = socket.local_addr().unwrap();
        app.start(
            "test-link".into(),
            Config {
                bind,
                mode: Mode::Host,
                key,
            },
            socket,
            &Peer {
                id: TEST_PREFERENCE_PEER_ID.into(),
                name: "Loopback".into(),
                kind: PeerKind::Unknown,
            },
        )
        .unwrap();
        bind
    }

    #[test]
    fn status_snapshot_reports_peer_media_confirmation_before_the_next_engine_tick() {
        let mut engine = Engine {
            state: DaemonSnapshot {
                direction: Direction::Paused,
                ..Default::default()
            },
            ..Engine::default()
        };
        let key = PairingKey::generate().unwrap();
        let address = start_host(&mut engine, key.clone());
        let live = engine.live.as_mut().unwrap();
        // The synthetic peer supplies the player and its application result.
        live._media = None;
        let session = Arc::clone(&live.session);
        let session_id = live.view.session_id.clone();
        let peer = Session::start(Config {
            bind: LOOPBACK,
            mode: Mode::Join(address),
            key,
        })
        .unwrap();
        let wait = |ready: &dyn Fn() -> bool| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !ready() {
                assert!(
                    Instant::now() < deadline,
                    "synthetic player did not respond"
                );
                thread::sleep(Duration::from_millis(2));
            }
        };
        wait(&|| session.stats().peer.is_some() && peer.stats().peer.is_some());
        let mut player = seek_snapshot("test", Some(11))
            .live
            .unwrap()
            .media
            .players
            .remove(0);
        peer.publish_media(vec![player.clone()]).unwrap();
        wait(&|| session.remote_media().players.as_slice() == std::slice::from_ref(&player));

        for (result, expected, position) in [
            (
                airbridge_core::MediaControlResult::Failed,
                MediaActionStatus::Failed,
                21_000,
            ),
            (
                airbridge_core::MediaControlResult::Applied,
                MediaActionStatus::Applied,
                70_000,
            ),
        ] {
            engine
                .apply(DaemonCommand::SeekMedia {
                    session_id: session_id.clone(),
                    player_id: player.id,
                    track_token: 11,
                    position_ms: 70_000,
                })
                .unwrap();
            let request = peer.wait_for_media_control(Duration::from_secs(5)).unwrap();
            assert_eq!(request.seek.unwrap().position_ms, 70_000);
            assert_eq!(
                engine.snapshot().live.unwrap().media_action_status,
                MediaActionStatus::Pending
            );

            player.position_ms = Some(position);
            peer.publish_media(vec![player.clone()]).unwrap();
            peer.complete_media_control(request.request_id, result);
            wait(&|| {
                session.media_action_status() == expected
                    && session.remote_media().players.as_slice() == std::slice::from_ref(&player)
            });
            let observed = engine.snapshot().live.unwrap();
            assert_eq!(observed.media_action_status, expected);
            assert_eq!(
                observed.media.players.as_slice(),
                std::slice::from_ref(&player)
            );
        }
    }

    #[test]
    #[ignore = "requires an isolated PulseAudio or PipeWire Pulse server with the vow_test output and an unused managed VOW sink"]
    fn peer_starting_and_stopping_send_preserves_our_active_desktop_source() {
        let devices = crate::audio::discover().unwrap();
        assert!(devices
            .outputs
            .iter()
            .any(|device| device.is_default && device.name == "vow_test"));
        assert!(devices.vow_monitor_available && !devices.vow_has_playback);
        let mut engine = Engine {
            state: DaemonSnapshot {
                devices,
                direction: Direction::Send,
                ..Default::default()
            },
            desired: Some(ConnectionIntent::new(
                "test-link".into(),
                Peer {
                    id: TEST_PREFERENCE_PEER_ID.into(),
                    name: "Phone".into(),
                    kind: PeerKind::Android,
                },
                true,
                true,
            )),
            ..Engine::default()
        };
        let key = PairingKey::generate().unwrap();
        let address = start_host(&mut engine, key.clone());
        let peer = Session::start(Config {
            bind: LOOPBACK,
            mode: Mode::Join(address),
            key,
        })
        .unwrap();
        let wait = |engine: &mut Engine, ready: &dyn Fn(&Engine) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(4);
            loop {
                engine.tick();
                if ready(engine) {
                    return;
                }
                assert!(
                    Instant::now() < deadline,
                    "Timed out waiting for peer route transition"
                );
                thread::sleep(Duration::from_millis(5));
            }
        };
        wait(&mut engine, &|engine| {
            engine.live.as_ref().unwrap().view.stats.peer.is_some()
        });
        let session_id = engine.live.as_ref().unwrap().view.session_id.clone();
        let selected_capture =
            |route: &Route| route.capture.as_ref().map(|device| device.name.clone());
        assert_eq!(
            selected_capture(&engine.live.as_ref().unwrap().route).as_deref(),
            Some("vow_test.monitor")
        );

        // Active desktop Send asks the phone to play once the capture source opens.
        // Settle that normal startup request before checking either toggle for echoes.
        wait(&mut engine, &|_| {
            let requests = peer.take_audio_route_requests();
            if requests.is_empty() {
                return false;
            }
            assert_eq!(requests.len(), 1);
            let request = &requests[0];
            assert_eq!(request.route, AudioRoute::Receive);
            assert_eq!(request.intent, AudioRouteIntent::StartLive);
            peer.complete_audio_route_request(request.request_id, AudioRouteResult::Applied);
            true
        });
        wait(&mut engine, &|engine| {
            engine
                .live
                .as_ref()
                .unwrap()
                .session
                .audio_route_status(AudioRoute::Receive)
                == AudioRouteStatus::Applied
        });

        for (enabled, direction) in [(true, Direction::Duplex), (false, Direction::Send)] {
            peer.request_audio_route(
                AudioRoute::Receive,
                if enabled {
                    AudioRouteIntent::RememberOn
                } else {
                    AudioRouteIntent::RememberOff
                },
            )
            .unwrap();
            wait(&mut engine, &|engine| engine.state.direction == direction);
            let live = engine.live.as_ref().unwrap();
            assert_eq!(live.view.session_id, session_id);
            assert_eq!(
                selected_capture(&live.route).as_deref(),
                Some("vow_test.monitor")
            );
            assert_eq!(live.route.playback.is_some(), enabled);
            assert!(engine.state.capture_request.is_none());
            assert_eq!(
                engine
                    .peer_directions
                    .get(TEST_PREFERENCE_PEER_ID)
                    .direction,
                direction
            );
            wait(&mut engine, &|_| {
                peer.audio_route_status(AudioRoute::Receive) == AudioRouteStatus::Applied
            });
            assert!(peer.take_audio_route_requests().is_empty());
        }
    }

    #[test]
    fn loopback_live_routes_preserve_preferences_and_remembered_off_blocks_startup() {
        let peer_view = Peer {
            id: TEST_PREFERENCE_PEER_ID.into(),
            name: "Loopback".into(),
            kind: PeerKind::Unknown,
        };
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let directory =
            std::env::temp_dir().join(format!("vow-route-intent-{}-{nonce}", std::process::id()));
        fs::create_dir(&directory).unwrap();
        let path = directory.join("peer-audio.json");
        // Old settings have no explicit-off markers. Saved Receive defaults to
        // off, but the peer's ordinary startup offer can still select playback.
        let legacy = BTreeMap::from([(
            TEST_PREFERENCE_PEER_ID,
            serde_json::json!({
                "direction": Direction::Send,
                "capture": "Remembered input",
                "duplex_capture": null
            }),
        )]);
        write_audio_setting(&path, &legacy).unwrap();
        let mut engine = Engine {
            state: DaemonSnapshot {
                known_peers: vec![peer_view.clone()],
                ..Default::default()
            },
            peer_directions: PeerDirections::read(path.clone()).unwrap(),
            desired: Some(ConnectionIntent::new(
                "test-link".into(),
                peer_view,
                false,
                true,
            )),
            ..Engine::default()
        };
        engine.select_peer_audio(TEST_PREFERENCE_PEER_ID);
        let key = PairingKey::generate().unwrap();
        let address = start_host(&mut engine, key.clone());
        let peer = Session::start(Config {
            bind: LOOPBACK,
            mode: Mode::Join(address),
            key,
        })
        .unwrap();
        let wait = |engine: &mut Engine, condition: &dyn Fn(&Engine) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                engine.tick();
                if condition(engine) {
                    break;
                }
                assert!(Instant::now() < deadline, "loopback route did not settle");
                thread::sleep(Duration::from_millis(5));
            }
        };
        wait(&mut engine, &|engine| {
            peer.stats().peer.is_some() && engine.live.as_ref().unwrap().view.stats.peer.is_some()
        });
        let send = |engine: &mut Engine, route, intent, direction, expected_rejection| {
            peer.request_audio_route(route, intent).unwrap();
            wait(engine, &|engine| {
                let status = peer.audio_route_status(route);
                engine.state.direction == direction
                    && if expected_rejection {
                        status == AudioRouteStatus::Rejected
                    } else {
                        matches!(
                            status,
                            AudioRouteStatus::Applied | AudioRouteStatus::Rejected
                        )
                    }
            });
            assert!(peer.take_audio_route_requests().is_empty());
        };
        let read = || {
            PeerDirections::read(path.clone())
                .unwrap()
                .get(TEST_PREFERENCE_PEER_ID)
        };
        use AudioRouteIntent::{RememberOff, RememberOn, StartLive, StopLive};

        send(
            &mut engine,
            AudioRoute::Receive,
            StartLive,
            Direction::Duplex,
            false,
        );
        assert_eq!(read().direction, Direction::Send);
        // A temporary pause of the other route must not become a saved edit
        // when the peer remembers its playback choice.
        send(
            &mut engine,
            AudioRoute::Send,
            StopLive,
            Direction::Receive,
            false,
        );
        assert_eq!(read().direction, Direction::Send);
        send(
            &mut engine,
            AudioRoute::Receive,
            RememberOn,
            Direction::Receive,
            false,
        );
        assert_eq!(read().direction, Direction::Duplex);
        send(
            &mut engine,
            AudioRoute::Receive,
            StopLive,
            Direction::Paused,
            false,
        );
        assert_eq!(read().direction, Direction::Duplex);
        send(
            &mut engine,
            AudioRoute::Receive,
            RememberOff,
            Direction::Paused,
            false,
        );
        assert_eq!(
            peer.audio_route_status(AudioRoute::Receive),
            AudioRouteStatus::Applied
        );
        let saved = read();
        assert_eq!(saved.direction, Direction::Send);
        assert_eq!(saved.capture.as_deref(), Some("Remembered input"));
        assert!(saved.explicitly_off(AudioRoute::Receive));
        assert!(!saved.explicitly_off(AudioRoute::Send));
        send(
            &mut engine,
            AudioRoute::Receive,
            StartLive,
            Direction::Paused,
            true,
        );
        assert!(read().explicitly_off(AudioRoute::Receive));
        send(
            &mut engine,
            AudioRoute::Receive,
            RememberOn,
            Direction::Receive,
            false,
        );
        assert!(!read().explicitly_off(AudioRoute::Receive));
        assert!(engine.state.capture_request.is_none());
        drop(engine);
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn peer_capture_request_requires_local_consent_and_does_not_echo() {
        let mut engine = Engine {
            state: DaemonSnapshot {
                direction: Direction::Paused,
                ..Default::default()
            },
            desired: Some(ConnectionIntent::new(
                "test-link".into(),
                Peer {
                    id: TEST_PREFERENCE_PEER_ID.into(),
                    name: "Loopback".into(),
                    kind: PeerKind::Unknown,
                },
                false,
                true,
            )),
            ..Engine::default()
        };
        let key = PairingKey::generate().unwrap();
        let address = start_host(&mut engine, key.clone());
        let peer = Session::start(Config {
            bind: LOOPBACK,
            mode: Mode::Join(address),
            key,
        })
        .unwrap();
        let wait = |engine: &mut Engine, ready: &dyn Fn(&Engine) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                engine.tick();
                if ready(engine) {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "The synchronized audio state did not arrive."
                );
                thread::sleep(Duration::from_millis(5));
            }
        };
        wait(&mut engine, &|engine| {
            peer.stats().peer.is_some() && engine.live.as_ref().unwrap().view.stats.peer.is_some()
        });

        peer.request_audio_route(AudioRoute::Send, AudioRouteIntent::RememberOn)
            .unwrap();
        wait(&mut engine, &|engine| {
            engine.state.capture_request.is_some()
        });
        let prompt = engine.state.capture_request.clone().unwrap();
        assert!(!engine.state.direction.capture());

        // Simulate the cached route state while this native session is temporarily
        // unauthenticated. The consumed request will not be redelivered.
        let connected = engine.live.as_mut().unwrap().view.stats.peer.take();
        assert!(!engine.poll_peer_audio(Instant::now()));
        assert!(engine.snapshot().capture_request.is_none());
        assert!(engine.state.capture_request.as_ref() == Some(&prompt));
        engine.live.as_mut().unwrap().view.stats.peer = connected;
        engine.poll_peer_audio(Instant::now());
        assert!(engine.snapshot().capture_request.as_ref() == Some(&prompt));

        assert!(engine
            .apply(DaemonCommand::RespondCapture {
                session_id: "old-link".into(),
                request_id: prompt.request_id,
                allow: true,
                with_headphones: false,
            })
            .is_err());
        engine
            .apply(DaemonCommand::RespondCapture {
                session_id: prompt.session_id,
                request_id: prompt.request_id,
                allow: false,
                with_headphones: false,
            })
            .unwrap();
        wait(&mut engine, &|_| {
            peer.audio_route_status(AudioRoute::Send) == AudioRouteStatus::Rejected
        });
        assert!(!engine.state.direction.capture());

        peer.request_audio_route(AudioRoute::Send, AudioRouteIntent::RememberOn)
            .unwrap();
        wait(&mut engine, &|engine| {
            engine.state.capture_request.is_some()
        });
        let superseded = engine.state.capture_request.clone().unwrap();
        peer.request_audio_route(AudioRoute::Send, AudioRouteIntent::RememberOff)
            .unwrap();
        wait(&mut engine, &|engine| {
            engine.state.capture_request.is_none()
                && peer.audio_route_status(AudioRoute::Send) == AudioRouteStatus::Applied
        });
        assert!(engine
            .apply(DaemonCommand::RespondCapture {
                session_id: superseded.session_id,
                request_id: superseded.request_id,
                allow: true,
                with_headphones: false,
            })
            .is_err());
        assert!(!engine.state.direction.capture());
        assert!(engine
            .peer_directions
            .get(TEST_PREFERENCE_PEER_ID)
            .explicitly_off(AudioRoute::Send));

        peer.request_audio_route(AudioRoute::Send, AudioRouteIntent::RememberOn)
            .unwrap();
        wait(&mut engine, &|engine| {
            engine.state.capture_request.is_some()
        });
        let prompt = engine.state.capture_request.clone().unwrap();
        engine
            .apply(DaemonCommand::RespondCapture {
                session_id: prompt.session_id,
                request_id: prompt.request_id,
                allow: true,
                with_headphones: false,
            })
            .unwrap();
        assert!(engine.state.direction.capture());
        // There is no capture endpoint in this fixture, so the setting cannot be
        // acknowledged as effective just because the user granted local consent.
        wait(&mut engine, &|_| {
            peer.audio_route_status(AudioRoute::Send) == AudioRouteStatus::Rejected
        });
        assert!(peer.take_audio_route_requests().is_empty());

        peer.request_audio_route(AudioRoute::Send, AudioRouteIntent::RememberOff)
            .unwrap();
        wait(&mut engine, &|engine| {
            !engine.state.direction.capture()
                && peer.audio_route_status(AudioRoute::Send) == AudioRouteStatus::Applied
        });
    }

    #[test]
    fn unanswered_peer_route_update_survives_socket_replacement_once() {
        let mut engine = Engine {
            state: DaemonSnapshot {
                direction: Direction::Receive,
                ..Default::default()
            },
            desired: Some(ConnectionIntent::new(
                "test-link".into(),
                Peer {
                    id: TEST_PREFERENCE_PEER_ID.into(),
                    name: "Loopback".into(),
                    kind: PeerKind::Unknown,
                },
                true,
                true,
            )),
            ..Engine::default()
        };

        let wait = |engine: &mut Engine, ready: &mut dyn FnMut(&Engine) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                engine.tick();
                if ready(engine) {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "The peer route update did not arrive."
                );
                thread::sleep(Duration::from_millis(5));
            }
        };
        let connect = |engine: &mut Engine| {
            let key = PairingKey::generate().unwrap();
            let address = start_host(engine, key.clone());
            let peer = Session::start(Config {
                bind: LOOPBACK,
                mode: Mode::Join(address),
                key,
            })
            .unwrap();
            wait(engine, &mut |engine| {
                peer.stats().peer.is_some()
                    && engine.live.as_ref().unwrap().view.stats.peer.is_some()
            });
            peer
        };
        let take_request = |engine: &mut Engine, peer: &Session| {
            let mut request = None;
            wait(engine, &mut |_| {
                request = peer.take_audio_route_requests().into_iter().next();
                request.is_some()
            });
            let request = request.unwrap();
            assert_eq!(request.route, AudioRoute::Send);
            assert_eq!(request.intent, AudioRouteIntent::RememberOff);
            request.request_id
        };

        let first_peer = connect(&mut engine);
        assert_eq!(
            engine
                .live
                .as_ref()
                .unwrap()
                .session
                .audio_route_status(AudioRoute::Send),
            AudioRouteStatus::Idle,
            "a saved Receive preference cannot request remote capture"
        );
        engine
            .set_local_route(TEST_PREFERENCE_PEER_ID, AudioRoute::Receive, false)
            .unwrap();
        take_request(&mut engine, &first_peer);
        assert_eq!(
            engine.live.as_ref().unwrap().view.route_notice.as_deref(),
            Some("Syncing audio settings…")
        );
        engine.release_audio_link_for_retry();
        drop(first_peer);

        let second_peer = connect(&mut engine);
        let request = take_request(&mut engine, &second_peer);
        second_peer.complete_audio_route_request(request, AudioRouteResult::Rejected);
        wait(&mut engine, &mut |engine| {
            engine.live.as_ref().unwrap().view.route_notice.as_deref()
                == Some("The other device could not apply the audio change.")
        });
        engine.release_audio_link_for_retry();
        drop(second_peer);

        let third_peer = connect(&mut engine);
        let live = engine.live.as_ref().unwrap();
        assert_eq!(
            live.session.audio_route_status(AudioRoute::Send),
            AudioRouteStatus::Idle
        );
        assert_eq!(
            live.view.route_notice.as_deref(),
            Some("The other device could not apply the audio change.")
        );
        assert!(third_peer.take_audio_route_requests().is_empty());
        engine.disconnect().unwrap();
        assert!(engine.desired.is_none());
    }

    #[test]
    fn home_has_nearby_refresh_and_source_only_while_sending() {
        let mut app = App::new();
        app.sync_service_controls(&ServiceStatus {
            state: crate::service::ServiceState::Stopped,
            enabled: Some(false),
            ..ServiceStatus::default()
        });
        app.apply_snapshot(DaemonSnapshot::default());
        assert!(!app.listening());
        assert_eq!(app.focus, Field::Refresh);
        assert_eq!(
            app.fields(),
            [Field::Settings, Field::Connections, Field::Refresh]
        );
        app.activate(Field::PeerSend);
        assert!(app.take_commands().is_empty());

        app.activate(Field::Settings);
        assert_eq!(app.page, Page::Settings);
        assert_eq!(app.focus, Field::Output);
        assert!(app.fields().contains(&Field::RunService));
        assert!(app.fields().contains(&Field::EnableService));
        assert!(app.fields().contains(&Field::RefreshAudio));
        assert!(!app.fields().contains(&Field::Refresh));
        assert!(!app.fields().contains(&Field::Capture));
        assert!(app.fields().contains(&Field::Output));
        app.activate(Field::Output);
        assert!(matches!(app.overlay, Some(Overlay::Picker(_))));
        app.choose(0);
        assert_eq!(app.take_commands(), [DaemonCommand::SetOutput(None)]);

        app.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(app.page, Page::Home);
        assert_eq!(app.focus, Field::Settings);
        app.activate(Field::Connections);
        assert_eq!(app.page, Page::Connections);
        assert_eq!(app.fields(), [Field::Home, Field::Settings]);
        app.activate(Field::Settings);
        assert_eq!(app.page, Page::Settings);
        app.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(app.page, Page::Connections);
        assert_eq!(app.focus, Field::Settings);
        app.activate(Field::Home);
        assert_eq!(app.page, Page::Home);
        assert_eq!(app.focus, Field::Connections);

        app.activate(Field::About);
        assert_eq!(app.page, Page::About);
        assert_eq!(app.fields(), [Field::Home, Field::OpenGitHub]);
        app.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(app.page, Page::Home);
        assert_eq!(app.focus, Field::Refresh);

        let selected = SelectedLink {
            id: "link".into(),
            peer: Peer {
                id: "first".into(),
                name: "Phone".into(),
                kind: PeerKind::Android,
            },
            audio_warning: None,
        };
        app.apply_snapshot(DaemonSnapshot {
            direction: Direction::Receive,
            selected: Some(selected.clone()),
            ..DaemonSnapshot::default()
        });
        assert_eq!(&app.fields()[3..], &[Field::PeerAudio, Field::Disconnect]);
        app.activate(Field::PeerAudio);
        assert_eq!(app.page, Page::PeerAudio);
        assert!(!app.fields().contains(&Field::Capture));
        app.apply_snapshot(DaemonSnapshot {
            direction: Direction::Send,
            selected: Some(selected),
            ..DaemonSnapshot::default()
        });
        assert!(app.fields().contains(&Field::Capture));
        app.activate(Field::Capture);
        app.choose(0);
        assert_eq!(
            app.take_commands(),
            [DaemonCommand::SetPeerInput {
                peer_id: "first".into(),
                name: None,
                duplex: false
            }]
        );
        app.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(app.page, Page::Home);
        assert_eq!(app.focus, Field::PeerAudio);
        app.activate(Field::PeerAudio);
        app.apply_snapshot(DaemonSnapshot::default());
        assert_eq!(app.page, Page::Home);
        assert!(!app.fields().contains(&Field::PeerAudio));
    }

    #[test]
    fn horizontal_header_navigation_skips_about() {
        let mut app = App::default();
        app.key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
        assert_eq!(app.focus, Field::Refresh);
        app.focus(Field::Settings);
        app.key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
        assert_eq!(app.focus, Field::Connections);
        app.key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
        assert_eq!(app.focus, Field::Connections);
        app.key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
        assert_eq!(app.focus, Field::Settings);
        app.key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(app.focus, Field::Connections);

        app.key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE));
        assert_eq!(app.page, Page::About);
        assert_eq!(app.focus, Field::Home);
    }

    #[test]
    fn settings_arrows_follow_enabled_actions_and_output_choices() {
        let mut app = App::new();
        app.apply_snapshot(DaemonSnapshot {
            devices: Devices {
                outputs: vec![sound_device("Test output", DeviceKind::Output, true)],
                ..Devices::default()
            },
            ..DaemonSnapshot::default()
        });
        let mut status = ServiceStatus {
            state: crate::service::ServiceState::Stopped,
            enabled: Some(false),
            ..ServiceStatus::default()
        };
        app.sync_service_controls(&status);
        app.activate(Field::Settings);
        let press = |app: &mut App, key| app.key(KeyEvent::new(key, KeyModifiers::NONE));
        assert_eq!(app.focus, Field::Output);
        for field in [
            Field::EnableService,
            Field::RunService,
            Field::Home,
            Field::RefreshAudio,
        ] {
            press(&mut app, KeyCode::Left);
            assert_eq!(app.focus, field);
        }
        press(&mut app, KeyCode::Right);
        press(&mut app, KeyCode::Right);
        assert_eq!(app.focus, Field::RunService);
        assert!(app.take_service_actions().is_empty());
        assert!(app.take_commands().is_empty());
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.take_service_actions(), [ServiceAction::ToggleRunning]);

        status.enabled = None;
        app.sync_service_controls(&status);
        press(&mut app, KeyCode::Right);
        assert_eq!(app.focus, Field::Output);
        press(&mut app, KeyCode::Left);
        assert_eq!(app.focus, Field::RunService);
        status.busy = true;
        app.sync_service_controls(&status);
        assert_eq!(app.focus, Field::Home);
        press(&mut app, KeyCode::Tab);
        assert_eq!(app.focus, Field::Output);
        press(&mut app, KeyCode::Down);
        assert_eq!(app.focus, Field::RefreshAudio);
        press(&mut app, KeyCode::Up);
        assert_eq!(app.focus, Field::Output);
        assert!(app.take_service_actions().is_empty());

        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Right);
        assert!(matches!(&app.overlay, Some(Overlay::Picker(picker)) if picker.index == 1));
        press(&mut app, KeyCode::Left);
        assert!(matches!(&app.overlay, Some(Overlay::Picker(picker)) if picker.index == 0));
        assert!(app.take_commands().is_empty());
        press(&mut app, KeyCode::Right);
        press(&mut app, KeyCode::Enter);
        assert_eq!(
            app.take_commands(),
            [DaemonCommand::SetOutput(Some("Test output".into()))]
        );
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Esc);
        assert!(app.overlay.is_none());
        assert_eq!(app.focus, Field::Output);
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.page, Page::Home);
        assert_eq!(app.focus, Field::Settings);
    }

    #[test]
    fn audio_toggles_belong_to_the_selected_device() {
        let first = Peer {
            id: "first".into(),
            name: "Phone".into(),
            kind: PeerKind::Android,
        };
        let second = Peer {
            id: "second".into(),
            ..first.clone()
        };
        let default_monitor = sound_device("Speakers", DeviceKind::Monitor, true);
        let send_monitor = sound_device("Headphones", DeviceKind::Monitor, false);
        let mut engine = Engine {
            state: DaemonSnapshot {
                known_peers: vec![first.clone(), second.clone()],
                devices: Devices {
                    captures: vec![default_monitor.clone(), send_monitor.clone()],
                    ..Devices::default()
                },
                ..DaemonSnapshot::default()
            },
            desired: Some(ConnectionIntent::new(
                "link".into(),
                first.clone(),
                true,
                true,
            )),
            ..Engine::default()
        };
        engine
            .peer_directions
            .update(&first.id, &engine.state.known_peers, |audio| {
                audio.set_source(false, Some(send_monitor.name.clone()));
                audio.set_source(true, Some(default_monitor.name.clone()));
            })
            .unwrap();
        engine.select_peer_audio(&first.id);
        let mut app = App::default();
        app.apply_snapshot(engine.snapshot());
        app.activate(Field::PeerAudio);
        app.activate(Field::PeerReceive);
        let commands = app.take_commands();
        assert_eq!(
            commands,
            [DaemonCommand::SetPeerReceive {
                peer_id: first.id.clone(),
                enabled: true
            }]
        );
        // The pending Receive toggle cannot change which Source slot the daemon accepts.
        app.activate(Field::Capture);
        let Some(Overlay::Picker(picker)) = &app.overlay else {
            panic!("expected the Send source picker");
        };
        assert_eq!(picker.original, Some(2));
        assert_eq!(picker.choices[0].detail, default_monitor.title());
        for command in commands {
            engine.apply(command).unwrap();
        }
        assert_eq!(
            engine.peer_directions.get(&first.id).direction,
            Direction::Duplex
        );
        assert_eq!(
            engine.peer_directions.get(&second.id).direction,
            Direction::Send
        );
        assert!(engine
            .apply(DaemonCommand::SetPeerSend {
                peer_id: second.id,
                enabled: false
            })
            .is_err());

        app.apply_snapshot(engine.snapshot());
        let Some(Overlay::Picker(picker)) = &app.overlay else {
            panic!("expected the refreshed Duplex source picker");
        };
        assert_eq!(picker.index, 2);
        assert_eq!(picker.original, Some(1));
        assert_eq!(picker.choices[0].detail, send_monitor.title());
        app.choose(0);
        let source = DaemonCommand::SetPeerInput {
            peer_id: first.id.clone(),
            name: None,
            duplex: true,
        };
        assert_eq!(app.take_commands(), [source.clone()]);
        engine.apply(source).unwrap();
        let audio = engine.peer_directions.get(&first.id);
        assert_eq!(audio.capture.as_ref(), Some(&send_monitor.name));
        assert_eq!(audio.duplex_capture, None);

        app.activate(Field::Home);
        app.activate(Field::Connections);
        assert!(!app.fields().contains(&Field::PeerSend));
        assert!(!app.fields().contains(&Field::PeerReceive));
    }

    #[test]
    fn source_picker_disarms_old_choice_indices_on_snapshot_changes() {
        let (mut app, mut original) = direction_fixture(false);
        original.devices.captures = vec![
            sound_device("Speakers", DeviceKind::Monitor, true),
            sound_device("Headphones", DeviceKind::Monitor, false),
        ];

        let mut reordered = original.clone();
        reordered.devices.captures.swap(0, 1);
        let mut removed = original.clone();
        removed.devices.captures.remove(0);
        let mut receive_only = original.clone();
        receive_only.direction = Direction::Receive;
        let mut new_link = original.clone();
        new_link.live.as_mut().unwrap().id = "replacement-link".into();
        let mut different_peer = original.clone();
        different_peer.live.as_mut().unwrap().peer.as_mut().unwrap().id = "other-peer".into();

        for (snapshot, hidden) in [
            (reordered, false),
            (removed, true),
            (receive_only, true),
            (new_link, false),
            (different_peer, false),
        ] {
            app.apply_snapshot(original.clone());
            if app.page == Page::Home {
                app.activate(Field::PeerAudio);
            }
            app.activate(Field::Capture);
            assert!(app.hover_choice(1));
            if hidden {
                app.help();
            }
            app.apply_snapshot(snapshot);
            // The original snapshot can return before the next input event.
            app.apply_snapshot(original.clone());
            if hidden {
                assert!(matches!(app.overlay, Some(Overlay::Help)));
                app.close_overlay();
            }
            assert!(app.overlay.is_none());
            app.choose(1);
            assert!(app.take_commands().is_empty());
        }
    }

    #[test]
    fn saves_a_nearby_devices_explicit_monitor_without_connecting() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let directory = std::env::temp_dir().join(format!("vow-prelink-audio-{nonce}"));
        fs::create_dir(&directory).unwrap();
        let path = directory.join("peer-audio.json");
        let first = Peer {
            id: "first".into(),
            name: "Phone".into(),
            kind: PeerKind::Android,
        };
        let second = Peer {
            id: "second".into(),
            name: "Tablet".into(),
            ..first.clone()
        };
        let guest = Peer {
            id: "guest".into(),
            name: "Guest".into(),
            ..first.clone()
        };
        let ordinary_monitor = sound_device("Ordinary Monitor", DeviceKind::Monitor, true);
        let monitor = sound_device(
            crate::virtual_audio::MONITOR_NAME,
            DeviceKind::Monitor,
            false,
        );
        let mut engine = Engine {
            state: DaemonSnapshot {
                direction: Direction::Receive,
                peers: vec![first.clone(), second.clone(), guest.clone()],
                known_peers: vec![first.clone(), second],
                devices: Devices {
                    captures: vec![ordinary_monitor.clone(), monitor.clone()],
                    vow_monitor_available: true,
                    ..Devices::default()
                },
                ..DaemonSnapshot::default()
            },
            peer_directions: PeerDirections::read(path.clone()).unwrap(),
            ..Engine::default()
        };
        let mut app = App::new();
        let mut snapshot = engine.snapshot();
        snapshot.listening = true;
        app.apply_snapshot(snapshot);
        assert!(app.fields().contains(&Field::SavedPeerAudio(0)));
        assert!(!app.fields().contains(&Field::SavedPeerAudio(2)));
        app.activate(Field::SavedPeerAudio(0));
        assert_eq!(app.peer_audio_direction(), Direction::Send);
        assert!(app.take_commands().is_empty());
        app.activate(Field::Capture);
        app.choose(1);
        let send_source = DaemonCommand::SetSavedPeerAudio {
            peer_id: first.id.clone(),
            edit: SavedAudioEdit::Source {
                name: Some(ordinary_monitor.name.clone()),
                duplex: false,
            },
        };
        assert_eq!(app.take_commands(), [send_source.clone()]);
        engine.apply(send_source).unwrap();
        let mut snapshot = engine.snapshot();
        snapshot.listening = true;
        app.apply_snapshot(snapshot);

        app.activate(Field::Capture);
        assert!(app.hover_choice(2));
        app.help();
        engine
            .apply(DaemonCommand::SetSavedPeerAudio {
                peer_id: first.id.clone(),
                edit: SavedAudioEdit::Receive(true),
            })
            .unwrap();
        engine.state.peers.swap(0, 1);
        let mut snapshot = engine.snapshot();
        snapshot.listening = true;
        app.apply_snapshot(snapshot);
        assert!(app
            .peer_audio_device()
            .is_some_and(|peer| peer.id == first.id));
        assert!(matches!(app.overlay, Some(Overlay::Help)));
        app.close_overlay();
        let Some(Overlay::Picker(picker)) = &app.overlay else {
            panic!("expected the source picker")
        };
        assert_eq!(picker.index, 2);
        assert_eq!(picker.choices[picker.index].label, monitor.title());
        app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let command = DaemonCommand::SetSavedPeerAudio {
            peer_id: first.id.clone(),
            edit: SavedAudioEdit::Source {
                name: Some(monitor.name.clone()),
                duplex: true,
            },
        };
        assert_eq!(app.take_commands(), [command.clone()]);
        engine.apply(command.clone()).unwrap();
        for (enabled, direction) in [(false, Direction::Receive), (true, Direction::Duplex)] {
            engine
                .apply(DaemonCommand::SetSavedPeerAudio {
                    peer_id: first.id.clone(),
                    edit: SavedAudioEdit::Send(enabled),
                })
                .unwrap();
            assert_eq!(engine.peer_directions.get(&first.id).direction, direction);
            assert_eq!(
                engine.peer_directions.get("second").direction,
                Direction::Send
            );
        }
        assert_eq!(engine.state.direction, Direction::Receive);
        assert!(engine.state.capture.is_none());
        assert!(
            engine.desired.is_none() && engine.live.is_none() && engine.state.pending.is_none()
        );
        assert!(engine
            .apply(DaemonCommand::SetSavedPeerAudio {
                peer_id: guest.id,
                edit: SavedAudioEdit::Send(false),
            })
            .is_err());

        engine.peer_directions = PeerDirections::read(path).unwrap();
        let audio = engine.peer_directions.get(&first.id);
        assert_eq!(audio.capture.as_ref(), Some(&ordinary_monitor.name));
        assert_eq!(audio.duplex_capture.as_ref(), Some(&monitor.name));
        let other_audio = engine.peer_directions.get("second");
        assert!(other_audio.capture.is_none() && other_audio.duplex_capture.is_none());
        let mut snapshot = engine.snapshot();
        snapshot.listening = true;
        app.apply_snapshot(snapshot);
        assert_eq!(app.peer_audio_capture_label(), monitor.title());
        app.activate(Field::Home);
        assert_eq!(app.focus, Field::SavedPeerAudio(1));
        app.activate(Field::SavedPeerAudio(1));
        app.activate(Field::Capture);

        engine.desired = Some(ConnectionIntent::new(
            "fixture".into(),
            first.clone(),
            false,
            true,
        ));
        engine.select_peer_audio(&first.id);
        assert_eq!(
            engine.state.capture().map(|device| &device.name),
            Some(&monitor.name)
        );
        assert!(engine.apply(command).is_err());
        app.apply_snapshot(engine.snapshot());
        assert_eq!(app.page, Page::Home);
        assert!(app.overlay.is_none());
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn unreadable_audio_settings_start_paused_and_preserve_the_file() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let directory = std::env::temp_dir().join(format!("vow-unreadable-audio-{nonce}"));
        fs::create_dir(&directory).unwrap();
        let path = directory.join("peer-audio.json");
        let old = br#"{"listener":"Receive"}"#;
        fs::write(&path, old).unwrap();

        let (mut session, error) = PeerDirections::load(path.clone());
        assert!(error.is_some());
        assert_eq!(session.get("listener").direction, Direction::Paused);
        session
            .update("listener", &[], |audio| {
                assert_eq!(audio.direction, Direction::Paused);
                audio.direction = Direction::Send;
            })
            .unwrap();
        assert_eq!(session.get("listener").direction, Direction::Send);
        assert_eq!(session.get("other").direction, Direction::Paused);
        assert_eq!(fs::read(&path).unwrap(), old);
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn missing_legacy_codec_stays_unset_and_explicit_lc3_round_trips() {
        let legacy = r#"{"direction":"Receive","capture":null,"duplex_capture":null}"#;
        let unset: PeerAudio = serde_json::from_str(legacy).unwrap();
        assert!(unset.send_codec_preference.is_none());
        let serialized = serde_json::to_value(&unset).unwrap();
        assert!(serialized.get("send_codec_preference").is_none());
        let mut snapshot = DaemonSnapshot::default();
        snapshot.saved_audio.insert("peer".into(), unset.clone());
        assert_eq!(snapshot.send_codec_preference("peer"), SendCodecPreference::preferred_default());
        assert_eq!(snapshot.send_codec_preference("missing"), SendCodecPreference::preferred_default());

        let explicit = PeerAudio {
            send_codec_preference: Some(SendCodecPreference::default()),
            ..unset
        };
        let encoded = serde_json::to_value(&explicit).unwrap();
        assert!(encoded.get("send_codec_preference").is_some());
        let restored: PeerAudio = serde_json::from_value(encoded).unwrap();
        assert_eq!(restored.send_codec_preference, Some(SendCodecPreference::default()));
        snapshot.saved_audio.insert("peer".into(), restored);
        assert_eq!(snapshot.send_codec_preference("peer"), SendCodecPreference::default());
    }

    #[test]
    fn invalid_legacy_codec_choices_stay_unset_and_preserve_valid_peer_settings() {
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let directory = std::env::temp_dir().join(format!(
            "vow-invalid-codec-{}-{nonce}", std::process::id()
        ));
        fs::create_dir(&directory).unwrap();
        let path = directory.join("peer-audio.json");
        let common = PeerAudio {
            direction: Direction::Duplex,
            capture: Some("saved-source".into()),
            duplex_capture: Some("saved-duplex-source".into()),
            send_explicitly_off: true,
            receive_explicitly_off: false,
            ..PeerAudio::default()
        };
        let lc3 = SendCodecPreference {
            codec: airbridge_core::SendCodec::Lc3,
            lc3_bitrate_kbps: 64,
            lc3_channels: airbridge_core::SendChannels::Stereo,
            opus_bitrate_kbps: 96,
            opus_channels: airbridge_core::SendChannels::Mono,
            opus_signal: airbridge_core::OpusSignal::Voice,
        };
        let opus = SendCodecPreference {
            codec: airbridge_core::SendCodec::Opus,
            lc3_bitrate_kbps: 32,
            lc3_channels: airbridge_core::SendChannels::Mono,
            opus_bitrate_kbps: 160,
            opus_channels: airbridge_core::SendChannels::Stereo,
            opus_signal: airbridge_core::OpusSignal::Auto,
        };
        let invalid = [
            ("invalid-lc3-selected", SendCodecPreference { lc3_bitrate_kbps: 17, ..lc3 }),
            ("invalid-opus-selected", SendCodecPreference { opus_bitrate_kbps: 17, ..opus }),
            ("invalid-lc3-inactive", SendCodecPreference { lc3_bitrate_kbps: 17, ..opus }),
            ("invalid-opus-inactive", SendCodecPreference { opus_bitrate_kbps: 17, ..lc3 }),
        ];
        let mut records = BTreeMap::from([("missing".to_owned(), common.clone())]);
        for (id, preference) in [("valid-lc3", lc3), ("valid-opus", opus)].into_iter().chain(invalid) {
            records.insert(id.to_owned(), PeerAudio {
                send_codec_preference: Some(preference),
                ..common.clone()
            });
        }
        let original = serde_json::to_vec(&records).unwrap();
        fs::write(&path, &original).unwrap();
        let (mut loaded, error) = PeerDirections::load(path.clone());
        assert!(error.is_none());
        assert!(!loaded.unreadable);
        assert_eq!(fs::read(&path).unwrap(), original, "loading must not rewrite settings");
        let snapshot = DaemonSnapshot {
            saved_audio: loaded.values.clone(),
            ..DaemonSnapshot::default()
        };
        assert!(loaded.get("missing").send_codec_preference.is_none());
        assert_eq!(snapshot.send_codec_preference("missing"), SendCodecPreference::preferred_default());
        for (id, preference) in [("valid-lc3", lc3), ("valid-opus", opus)] {
            assert!(&loaded.get(id) == records.get(id).unwrap(), "saved peer {id} changed");
            assert_eq!(snapshot.send_codec_preference(id), preference, "saved peer {id} changed");
        }
        for (id, _) in invalid {
            let actual = loaded.get(id);
            let mut expected = records.get(id).unwrap().clone();
            expected.send_codec_preference = actual.send_codec_preference;
            assert!(actual == expected, "unrelated settings changed for peer {id}");
        }
        // An unrelated local save must not turn discarded invalid values into
        // explicit settings that a later synchronized-profile migration can adopt.
        let mut changed = loaded.values.clone();
        changed.get_mut("missing").unwrap().capture = Some("updated-source".into());
        loaded.save(changed).unwrap();
        let saved: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let reopened = PeerDirections::read(path).unwrap();
        for id in ["valid-lc3", "valid-opus"] {
            assert!(&reopened.get(id) == records.get(id).unwrap(), "saved sibling {id} changed");
        }
        assert_eq!(reopened.get("missing").capture.as_deref(), Some("updated-source"));
        assert_eq!(reopened.values.len(), records.len());
        for (id, _) in invalid {
            assert!(reopened.get(id) == loaded.get(id), "round-trip changed peer {id}");
        }
        let outcomes: Vec<_> = invalid.into_iter().map(|(id, _)| (
            id,
            loaded.get(id).send_codec_preference.is_none(),
            snapshot.send_codec_preference(id) == SendCodecPreference::preferred_default(),
            reopened.get(id).send_codec_preference.is_none()
                && saved[id].get("send_codec_preference").is_none(),
        )).collect();
        fs::remove_dir_all(directory).unwrap();
        for (id, unset, preferred, persisted_unset) in outcomes {
            assert_eq!(
                (unset, preferred, persisted_unset),
                (true, true, true),
                "invalid legacy codec entry {id} must remain unset"
            );
        }
    }

    #[test]
    fn sending_codec_persists_per_peer_and_updates_only_the_matching_live_session() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let directory = std::env::temp_dir().join(format!("vow-send-codec-{nonce}"));
        fs::create_dir(&directory).unwrap();
        let path = directory.join("peer-audio.json");
        let peer = Peer {
            id: TEST_PREFERENCE_PEER_ID.into(),
            name: "Loopback".into(),
            kind: PeerKind::Unknown,
        };
        let other_peer = Peer {
            id: "33".repeat(32),
            name: "Second device".into(),
            ..peer.clone()
        };
        fs::write(
            &path,
            format!(
                r#"{{"{}":{{"direction":"Receive","capture":"Speaker","duplex_capture":null}}}}"#,
                peer.id
            ),
        )
        .unwrap();
        let mut engine = Engine {
            state: DaemonSnapshot {
                direction: Direction::Receive,
                known_peers: vec![peer.clone(), other_peer.clone()],
                ..DaemonSnapshot::default()
            },
            peer_directions: PeerDirections::read(path.clone()).unwrap(),
            ..Engine::default()
        };
        let opus = SendCodecPreference {
            codec: airbridge_core::SendCodec::Opus,
            lc3_bitrate_kbps: 64,
            lc3_channels: airbridge_core::SendChannels::Stereo,
            opus_bitrate_kbps: 96,
            opus_channels: airbridge_core::SendChannels::Mono,
            opus_signal: airbridge_core::OpusSignal::Voice,
        };
        let default = SendCodecPreference::default();
        let set = |peer_id: &str, preference| DaemonCommand::SetPeerSendCodecPreference {
            peer_id: peer_id.into(),
            preference,
        };
        assert_eq!(engine.snapshot().send_codec_preference(&peer.id), SendCodecPreference::preferred_default());
        assert!(engine.apply(set("unknown", opus)).is_err());
        engine.apply(set(&peer.id, opus)).unwrap();
        assert_eq!(engine.state.direction, Direction::Receive);
        assert!(engine.live.is_none());

        start_host(&mut engine, PairingKey::generate().unwrap());
        let session = Arc::clone(&engine.live.as_ref().unwrap().session);
        assert_eq!(session.send_codec_preference(), opus);
        engine.apply(set(&other_peer.id, opus)).unwrap();
        engine.apply(set(&other_peer.id, default)).unwrap();
        assert_eq!(session.send_codec_preference(), opus);

        let lc3 = SendCodecPreference {
            codec: airbridge_core::SendCodec::Lc3,
            ..opus
        };
        engine.apply(set(&peer.id, lc3)).unwrap();
        assert_eq!(session.send_codec_preference(), lc3);
        assert_eq!(engine.state.direction, Direction::Receive);

        drop(engine);
        let reopened = PeerDirections::read(path).unwrap();
        let saved = reopened.get(&peer.id);
        assert_eq!(saved.send_codec_preference, Some(lc3));
        assert_eq!(saved.direction, Direction::Receive);
        assert_eq!(saved.capture.as_deref(), Some("Speaker"));
        assert_eq!(reopened.get(&other_peer.id).send_codec_preference, Some(default));
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn playback_boost_persists_per_peer_without_enabling_an_audio_route() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let directory = std::env::temp_dir().join(format!("vow-playback-boost-{nonce}"));
        fs::create_dir(&directory).unwrap();
        let path = directory.join("peer-audio.json");
        let legacy = br#"{"phone":{"direction":"Send","capture":"Speaker","duplex_capture":null}}"#;
        fs::write(&path, legacy).unwrap();
        let phone = Peer {
            id: "phone".into(),
            name: "Phone".into(),
            kind: PeerKind::Android,
        };
        let tablet = Peer {
            id: "tablet".into(),
            name: "Tablet".into(),
            ..phone.clone()
        };
        let mut engine = Engine {
            state: DaemonSnapshot {
                known_peers: vec![phone.clone(), tablet.clone()],
                ..DaemonSnapshot::default()
            },
            peer_directions: PeerDirections::read(path.clone()).unwrap(),
            ..Engine::default()
        };
        let set = |peer_id: &str, percent| DaemonCommand::SetPeerPlaybackGain {
            peer_id: peer_id.into(),
            percent,
        };
        assert_eq!(
            engine
                .peer_directions
                .get(&phone.id)
                .playback_gain_percent(),
            100
        );
        assert!(engine.apply(set(&phone.id, 99)).is_err());
        assert!(engine.apply(set(&phone.id, 201)).is_err());
        assert!(engine.apply(set("unknown", 160)).is_err());
        assert_eq!(fs::read(&path).unwrap(), legacy);

        engine.apply(set(&phone.id, 137)).unwrap();
        engine.apply(set(&tablet.id, 200)).unwrap();
        assert!(engine.desired.is_none() && engine.live.is_none());
        assert_eq!(engine.state.direction, Direction::Send);

        let mut reopened = Engine {
            state: DaemonSnapshot {
                known_peers: vec![tablet.clone(), phone.clone()],
                ..DaemonSnapshot::default()
            },
            peer_directions: PeerDirections::read(path.clone()).unwrap(),
            ..Engine::default()
        };
        reopened.select_peer_audio(&tablet.id);
        assert_eq!(
            reopened
                .peer_directions
                .get(&tablet.id)
                .playback_gain_percent(),
            200
        );
        reopened.select_peer_audio(&phone.id);
        assert_eq!(reopened.state.capture.as_deref(), Some("Speaker"));
        assert_eq!(reopened.state.direction, Direction::Send);
        assert_eq!(
            reopened
                .peer_directions
                .get(&phone.id)
                .playback_gain_percent(),
            137
        );
        reopened.apply(set(&phone.id, 100)).unwrap();
        let persisted = PeerDirections::read(path).unwrap();
        assert_eq!(persisted.get(&phone.id).playback_gain_percent(), 100);
        assert_eq!(persisted.get(&tablet.id).playback_gain_percent(), 200);
        assert_eq!(persisted.get(&phone.id).capture.as_deref(), Some("Speaker"));
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn audio_preferences_survive_reopening_the_store() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let directory = std::env::temp_dir().join(format!(
            "vow-peer-directions-{}-{nonce}",
            std::process::id()
        ));
        fs::create_dir(&directory).unwrap();
        let path = directory.join("peer-audio.json");
        let mut store = PeerDirections::read(path.clone()).unwrap();
        assert_eq!(store.get("listener").direction, Direction::Send);
        store
            .save(BTreeMap::from([
                (
                    "listener".into(),
                    PeerAudio {
                        direction: Direction::Receive,
                        capture: Some("Monitor".into()),
                        ..PeerAudio::default()
                    },
                ),
                (
                    "silent".into(),
                    PeerAudio {
                        direction: Direction::Paused,
                        duplex_capture: Some("Microphone".into()),
                        ..PeerAudio::default()
                    },
                ),
            ]))
            .unwrap();
        let mut reopened = PeerDirections::read(path.clone()).unwrap();
        assert_eq!(reopened.get("listener").direction, Direction::Receive);
        assert_eq!(reopened.get("listener").capture.as_deref(), Some("Monitor"));
        assert_eq!(reopened.get("silent").direction, Direction::Paused);
        assert_eq!(
            reopened.get("silent").duplex_capture.as_deref(),
            Some("Microphone")
        );
        assert_eq!(reopened.get("new").direction, Direction::Send);
        let mut remaining = reopened.values.clone();
        remaining.remove("silent");
        reopened.save(remaining).unwrap();
        assert_eq!(
            PeerDirections::read(path).unwrap().get("silent").direction,
            Direction::Send
        );
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn pending_request_actions_stay_out_of_the_saved_connections_list() {
        let mut app = App::new();
        app.apply_snapshot(DaemonSnapshot {
            pending: Some(Pending {
                id: "offer".into(),
                device: Peer {
                    id: "peer".into(),
                    name: "Phone".into(),
                    kind: PeerKind::Android,
                },
                direction: OfferDirection::Incoming,
            }),
            ..DaemonSnapshot::default()
        });
        assert!(app.fields().contains(&Field::Accept));
        app.activate(Field::Connections);
        assert_eq!(app.fields(), [Field::Home, Field::Settings]);
        app.activate(Field::Settings);
        assert_eq!(app.page, Page::Settings);
        assert_eq!(app.focus, Field::Decline);
        app.key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(app.focus, Field::Accept);
    }

    #[test]
    fn action_errors_follow_peer_and_offer_identity_and_expire() {
        let mut app = App::new();
        let nearby = Peer {
            id: "nearby-phone".into(),
            name: "Phone".into(),
            kind: PeerKind::Android,
        };
        let saved = Peer {
            id: "saved-phone".into(),
            ..nearby.clone()
        };
        app.apply_snapshot(DaemonSnapshot {
            known_peers: vec![saved.clone()],
            peers: vec![nearby.clone()],
            pending: Some(Pending {
                id: "current-offer".into(),
                device: nearby.clone(),
                direction: OfferDirection::Incoming,
            }),
            ..DaemonSnapshot::default()
        });
        let connect = DaemonCommand::Connect {
            peer_id: nearby.id.clone(),
        };
        let forget = DaemonCommand::Forget {
            peer_id: saved.id.clone(),
        };
        app.show_action_error(app.capture_action(connect), "Could not connect".into());
        app.show_action_error(
            app.capture_action(forget.clone()),
            "Could not forget".into(),
        );
        app.show_action_error(
            app.capture_action(DaemonCommand::Respond {
                offer_id: "expired-offer".into(),
                decision: Decision::Decline,
            }),
            "This failure belongs to an expired offer".into(),
        );
        assert_eq!(
            app.peer_notices()
                .map(|notice| (notice.peer.id.as_str(), &notice.message))
                .collect::<Vec<_>>(),
            [
                (
                    nearby.id.as_str(),
                    &Notice::Error("Could not connect".into())
                ),
                (saved.id.as_str(), &Notice::Error("Could not forget".into())),
            ]
        );
        app.show_action_error(
            app.capture_action(DaemonCommand::Respond {
                offer_id: "current-offer".into(),
                decision: Decision::Decline,
            }),
            "Could not decline".into(),
        );
        assert_eq!(
            app.peer_notices().next().unwrap().message,
            Notice::Error("Could not decline".into())
        );
        assert!(app.visible_notice().is_none());

        app.send(forget);
        assert_eq!(app.peer_notices().count(), 1);
        assert_eq!(app.peer_notices().next().unwrap().peer, nearby);
        app.action_peer_notices.get_mut(&nearby.id).unwrap().until = Instant::now();
        assert!(app.tick());
        assert_eq!(app.peer_notices().count(), 0);

        app.show_action_error(
            app.capture_action(DaemonCommand::RefreshPeers),
            "Scan failed".into(),
        );
        assert_eq!(
            app.visible_notice(),
            Some(&Notice::Error("Scan failed".into()))
        );
    }

    #[test]
    fn rejected_connect_keeps_the_target_after_a_status_removes_it() {
        let mut app = App::new();
        let phone = Peer {
            id: "original-phone".into(),
            name: "Phone".into(),
            kind: PeerKind::Android,
        };
        let replacement = Peer {
            id: "replacement-phone".into(),
            ..phone.clone()
        };
        let mut snapshot = DaemonSnapshot {
            peers: vec![phone.clone()],
            listening: true,
            ..Default::default()
        };
        app.apply_snapshot(snapshot.clone());
        app.activate(Field::Peer(0));
        let action = app.take_actions().pop().unwrap();
        assert_eq!(
            action.command,
            DaemonCommand::Connect {
                peer_id: phone.id.clone()
            }
        );

        snapshot.peers = vec![replacement];
        app.apply_snapshot(snapshot);
        let mut daemon = crate::DaemonStatus::default();
        assert!(daemon.update(
            &mut app,
            crate::ipc::Update::Action(action, Err(io::Error::other("Device no longer nearby"))),
            Instant::now(),
        ));
        assert!(app.visible_notice().is_none());
        let mut warnings = app.peer_notices();
        let warning = warnings.next().unwrap();
        assert!(warnings.next().is_none());
        assert_eq!(warning.peer, phone);
        assert_eq!(
            warning.message,
            Notice::Error("Device no longer nearby".into())
        );
    }

    #[test]
    fn an_active_peer_clears_only_its_own_connect_rejection() {
        let phone = Peer {
            id: "phone".into(),
            name: "Phone".into(),
            kind: PeerKind::Android,
        };
        let other = Peer {
            id: "other-phone".into(),
            ..phone.clone()
        };
        let disconnected = DaemonSnapshot {
            peers: vec![phone.clone(), other.clone()],
            listening: true,
            ..Default::default()
        };
        let mut app = App::new();
        app.apply_snapshot(disconnected.clone());
        let connect = DaemonCommand::Connect {
            peer_id: phone.id.clone(),
        };
        let late_reply = app.capture_action(connect.clone());
        let rejection = "Could not connect";
        let has_error = |app: &App, peer: &Peer, text: &str| {
            app.peer_notices().any(|notice| {
                notice.peer.id == peer.id && notice.message == Notice::Error(text.into())
            })
        };
        app.activate(Field::Peer(0));
        let action = app.take_actions().pop().unwrap();
        assert_eq!(action.command, connect);
        app.show_action_error(action, rejection.into());
        app.activate(Field::Peer(1));
        let action = app.take_actions().pop().unwrap();
        app.show_action_error(action, rejection.into());
        assert!(has_error(&app, &phone, rejection));
        assert!(has_error(&app, &other, rejection));

        let mut connected = disconnected.clone();
        connected.live = seek_snapshot("recovered-session", None).live;
        let live = connected.live.as_mut().unwrap();
        live.peer = Some(phone.clone());
        live.peer_name = phone.name.clone();
        let link = SelectedLink {
            id: live.id.clone(),
            peer: phone.clone(),
            audio_warning: None,
        };
        connected.selected = Some(link.clone());
        app.apply_snapshot(DaemonSnapshot {
            recovering: Some(link),
            ..disconnected.clone()
        });
        assert!(has_error(&app, &phone, rejection));
        let mut connecting = connected.clone();
        connecting.live.as_mut().unwrap().stats.peer = None;
        app.apply_snapshot(connecting);
        assert!(has_error(&app, &phone, rejection));

        // A backend status update can be the first evidence of a remembered incoming connection.
        app.apply_status(connected.clone(), Instant::now());
        assert!(!has_error(&app, &phone, rejection));
        assert!(has_error(&app, &other, rejection));
        app.show_action_error(late_reply, rejection.into());
        assert!(!has_error(&app, &phone, rejection));

        let unrelated_failures = [
            (
                DaemonCommand::MediaAction {
                    session_id: "recovered-session".into(),
                    player_id: 17,
                    action: MediaAction::PlayPause,
                },
                "Could not play",
            ),
            (
                DaemonCommand::SetPeerPlaybackGain {
                    peer_id: phone.id.clone(),
                    percent: 125,
                },
                "Could not change playback boost",
            ),
            (
                DaemonCommand::Disconnect {
                    link_id: connected.live.as_ref().unwrap().id.clone(),
                },
                "Could not disconnect",
            ),
        ];
        for (command, message) in unrelated_failures {
            app.show_action_error(app.capture_action(command), message.into());
            connected.live.as_mut().unwrap().stats.received_packets += 1;
            app.apply_status(connected.clone(), Instant::now());
            assert!(has_error(&app, &phone, message));
            assert!(has_error(&app, &other, rejection));
        }
        app.apply_snapshot(disconnected);
        assert!(!has_error(&app, &phone, rejection));
    }

    fn sound_device(name: &str, kind: DeviceKind, is_default: bool) -> Device {
        Device {
            name: name.into(),
            label: name.into(),
            kind,
            is_default,
        }
    }

    #[test]
    fn a_reply_expiring_in_transit_keeps_the_original_event_deadline() {
        let now = Instant::now();
        let mut state = seek_snapshot("one", None);
        state.direction = Direction::Receive;
        let sample = measured_snapshot(
            LatencyOrigin::PresentedAt(1_000_000_000),
            65,
            93,
            2_500_000_000,
        );
        state.live.as_mut().unwrap().receive_latency = Some(sample);
        let mut metrics = DisplayedMetrics::default();
        metrics.update(&state, &state, now, 2_526_000_000);
        let last = metrics.receive.unwrap();
        assert_eq!(last.observation, sample.observation.unwrap());
        assert_eq!(last.until, now + Duration::from_millis(28_474));

        // Hardware can reopen the same selected endpoint without changing its name.
        let mut reopened = state.clone();
        let snapshot = reopened
            .live
            .as_mut()
            .unwrap()
            .receive_latency
            .as_mut()
            .unwrap();
        snapshot.scope.route += 1;
        snapshot.observation = None;
        metrics.update(&state, &reopened, now, 2_527_000_000);
        assert!(metrics.receive.is_none());
    }

    #[test]
    fn measured_latency_history_stays_with_its_route_and_session() {
        let now = Instant::now();
        let mut state = seek_snapshot("one", None);
        state.direction = Direction::Duplex;
        state
            .devices
            .outputs
            .push(sound_device("speaker", DeviceKind::Output, true));
        let origin = airbridge_core::monotonic_ns();
        let send = measured_snapshot(
            LatencyOrigin::MappedEarliest(origin),
            10,
            20,
            origin + 1_000_000_000,
        );
        let live = state.live.as_mut().unwrap();
        live.send_latency = Some(send);
        live.receive_latency = Some(measured_snapshot(
            LatencyOrigin::PresentedAt(origin),
            10,
            20,
            origin + 1_000_000_000,
        ));
        live.stats.received_packets = 11;
        let mut app = App::new();
        app.apply_snapshot_at(state.clone(), now);

        let original_deadline = app.displayed_metrics.receive.unwrap().until;
        // A repeated observation cannot renew its lifetime.
        state.live.as_mut().unwrap().stats.received_packets += 1;
        app.apply_snapshot_at(state.clone(), now + Duration::from_secs(1));
        assert_eq!(
            app.displayed_metrics.receive.unwrap().until,
            original_deadline
        );
        let live = state.live.as_mut().unwrap();
        live.send_latency.as_mut().unwrap().observation = None;
        live.receive_latency.as_mut().unwrap().observation = None;
        state.devices.outputs[0].name = "headphones".into();
        app.apply_snapshot_at(state.clone(), now + Duration::from_secs(2));
        assert!(app.displayed_metrics.receive.is_none());
        assert!(app.displayed_metrics.send.is_some());
        state.direction = Direction::Receive;
        app.apply_snapshot_at(state.clone(), now + Duration::from_secs(3));
        assert!(app.displayed_metrics.send.is_none());

        let mut resumed = seek_snapshot("one", None);
        resumed.live.as_mut().unwrap().send_latency = Some(send);
        app.apply_snapshot_at(resumed, now);
        assert!(app.displayed_metrics.send.is_some());
        app.apply_snapshot_at(seek_snapshot("two", None), now + Duration::from_secs(1));
        assert!(app.displayed_metrics.send.is_none());
        assert!(app.displayed_metrics.receive.is_none());
    }

    #[test]
    fn sound_scan_errors_stay_visible_until_a_scan_succeeds() {
        let error = "Connecting to the sound server timed out";
        let fail = move || Err(io::Error::new(io::ErrorKind::TimedOut, error));
        let mut engine = Engine::default();
        engine.spawn_audio_scan(false, fail);
        let outcome = engine.scan.take().unwrap().join();
        engine.finish_audio_scan(outcome);
        assert_eq!(engine.snapshot().scan_error.as_deref(), Some(error));

        for manual in [false, false, true] {
            engine.spawn_audio_scan(manual, fail);
            let retry = engine.snapshot();
            assert_eq!(retry.scanning(), manual);
            assert_eq!(retry.scan_error.as_deref(), Some(error));
            let outcome = engine.scan.take().unwrap().join();
            engine.finish_audio_scan(outcome);
            let failed = engine.snapshot();
            assert!(!failed.scanning());
            assert_eq!(failed.scan_error.as_deref(), Some(error));
        }

        engine.spawn_audio_scan(false, || Ok(Devices::default()));
        assert_eq!(engine.snapshot().scan_error.as_deref(), Some(error));
        let outcome = engine.scan.take().unwrap().join();
        engine.finish_audio_scan(outcome);
        assert!(engine.snapshot().scan_error.is_none());
    }

    #[test]
    fn failed_sound_streams_keep_their_error_through_reopen_attempts() {
        let mut view = seek_snapshot("fixture", None).live.unwrap();
        let error = "Opening sound streams timed out";
        assert!(view.update_audio_failure(Some(error.into()), None));

        for _ in 0..3 {
            for phase in [None, Some(Phase::Waiting), Some(Phase::Opening)] {
                assert!(!view.update_audio_failure(None, phase));
                assert_eq!(view.audio_error.as_deref(), Some(error));
            }
            assert!(!view.update_audio_failure(Some(error.into()), None));
        }

        assert!(view.update_audio_failure(None, Some(Phase::Running)));
        assert!(view.audio_error.is_none());
        assert!(!view.update_audio_failure(None, Some(Phase::Running)));
    }

    #[test]
    fn sound_warning_stays_on_home_through_link_recovery() {
        use ratatui::{backend::TestBackend, Terminal};

        let warning = "Opening sound streams timed out";
        let phone = Peer {
            id: TEST_PREFERENCE_PEER_ID.into(),
            name: "Loopback".into(),
            kind: PeerKind::Android,
        };
        let mut engine = Engine {
            state: DaemonSnapshot {
                direction: Direction::Receive,
                known_peers: vec![phone.clone()],
                devices: Devices {
                    outputs: vec![sound_device("Fixture speaker", DeviceKind::Output, true)],
                    ..Devices::default()
                },
                ..DaemonSnapshot::default()
            },
            desired: Some(ConnectionIntent::new("test-link".into(), phone, true, true)),
            ..Engine::default()
        };
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        let mut view = crate::ui::View::new();
        let service = crate::service::ServiceStatus::default();
        let mut render_warning = |snapshot: DaemonSnapshot, connections: bool| {
            let mut app = App::new();
            app.apply_snapshot(snapshot);
            if connections {
                app.activate(Field::Connections);
            }
            terminal
                .draw(|frame| view.draw(frame, &mut app, &service))
                .unwrap();
            let screen: String = terminal
                .backend()
                .buffer()
                .content()
                .iter()
                .map(|cell| cell.symbol())
                .collect();
            assert!(!screen.contains(warning));
            screen.contains("Audio failed. Check the selected audio devices.")
        };
        let key = PairingKey::generate().unwrap();
        start_host(&mut engine, key.clone());
        let now = Instant::now();
        let live = engine.live.as_mut().unwrap();
        live.view.audio_error = Some(warning.into());
        live.view.stats.peer = Some(LOOPBACK);
        live.has_connected = true;
        assert_eq!(
            engine.snapshot().live.unwrap().audio_error.as_deref(),
            Some(warning)
        );
        assert!(render_warning(engine.snapshot(), false));

        engine
            .desired
            .as_mut()
            .unwrap()
            .schedule(now, SOFT_RECOVERY_WINDOW);
        engine.live.as_mut().unwrap().soft_recovery_deadline = Some(now + SOFT_RECOVERY_WINDOW);
        engine.poll_link(now);
        assert!(render_warning(engine.snapshot(), false));

        engine.poll_link(now + SOFT_RECOVERY_WINDOW);
        assert!(engine.live.is_none());
        assert!(render_warning(engine.snapshot(), false));
        assert!(!render_warning(engine.snapshot(), true));

        start_host(&mut engine, key);
        assert!(render_warning(engine.snapshot(), false));
        engine
            .live
            .as_mut()
            .unwrap()
            .view
            .update_audio_failure(None, Some(Phase::Running));
        assert!(!render_warning(engine.snapshot(), false));

        engine.live.as_mut().unwrap().view.audio_error = Some(warning.into());
        engine.clear_connection();
        assert!(!render_warning(engine.snapshot(), false));
    }

    #[test]
    fn restored_playback_uses_the_selected_sink_until_auto_is_chosen() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let directory = std::env::temp_dir().join(format!(
            "vow-selected-output-{}-{nonce}",
            std::process::id()
        ));
        fs::create_dir(&directory).unwrap();
        let wireless = sound_device("Wireless", DeviceKind::Output, true);
        let wired = sound_device("Wired", DeviceKind::Output, false);
        let devices = Devices {
            outputs: vec![wireless.clone(), wired.clone()],
            ..Devices::default()
        };
        let open = || {
            let mut engine = Engine::with_audio_preferences(directory.clone());
            engine.select_direction(Direction::Receive);
            engine.update_audio_devices(devices.clone());
            engine
        };
        let mut first = open();
        assert_eq!(first.route().0.playback.unwrap().name, wireless.name);
        first
            .apply(DaemonCommand::SetOutput(Some(wired.name.clone())))
            .unwrap();
        drop(first);

        let mut restored = open();
        assert_eq!(restored.route().0.playback.unwrap().name, wired.name);
        restored.update_audio_devices(Devices {
            outputs: vec![wireless.clone()],
            ..Devices::default()
        });
        assert!(restored.route().0.playback.is_none());
        restored.update_audio_devices(devices.clone());
        assert_eq!(restored.route().0.playback.unwrap().name, wired.name);
        restored.apply(DaemonCommand::SetOutput(None)).unwrap();
        drop(restored);
        let mut automatic = open();
        assert_eq!(automatic.route().0.playback.unwrap().name, wireless.name);

        let path = directory.join("output-device.json");
        fs::remove_file(&path).unwrap();
        fs::create_dir(path).unwrap();
        assert!(automatic
            .apply(DaemonCommand::SetOutput(Some(wired.name)))
            .is_err());
        assert_eq!(automatic.route().0.playback.unwrap().name, wireless.name);
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn auto_audio_follows_defaults_and_preserves_explicit_selections() {
        let mut app = Engine {
            desired: Some(ConnectionIntent::new(
                "fixture".into(),
                Peer {
                    id: "first".into(),
                    name: "First".into(),
                    kind: PeerKind::Android,
                },
                true,
                true,
            )),
            ..Engine::default()
        };
        let mut first_monitor = sound_device("Built-in Audio", DeviceKind::Monitor, true);
        let mut second_monitor = sound_device("Headphones", DeviceKind::Monitor, false);
        let first_output = sound_device("Built-in Speakers", DeviceKind::Output, true);
        let second_output = sound_device("Headset", DeviceKind::Output, false);
        app.update_audio_devices(Devices {
            captures: vec![first_monitor.clone(), second_monitor.clone()],
            outputs: vec![first_output.clone(), second_output.clone()],
            ..Devices::default()
        });
        assert_eq!(app.state.capture_selection_label(), "Auto");
        assert_eq!(app.state.output_selection_label(), "Auto");
        assert_eq!(app.state.capture().unwrap().name, first_monitor.name);
        assert_eq!(app.state.output().unwrap().name, first_output.name);

        app.apply(DaemonCommand::SetPeerInput {
            peer_id: "first".into(),
            name: Some(first_monitor.name.clone()),
            duplex: false,
        })
        .unwrap();
        app.apply(DaemonCommand::SetOutput(Some(second_output.name.clone())))
            .unwrap();
        assert_eq!(app.state.capture_selection_label(), first_monitor.title());
        assert_eq!(app.state.output_selection_label(), second_output.title());

        first_monitor.is_default = false;
        second_monitor.is_default = true;
        app.update_audio_devices(Devices {
            captures: vec![first_monitor.clone(), second_monitor.clone()],
            outputs: vec![first_output.clone(), second_output.clone()],
            ..Devices::default()
        });
        assert_eq!(app.state.capture().unwrap().name, first_monitor.name);
        assert_eq!(app.state.output().unwrap().name, second_output.name);

        assert!(app
            .apply(DaemonCommand::SetPeerInput {
                peer_id: "second".into(),
                name: Some(second_monitor.name.clone()),
                duplex: false,
            })
            .is_err());
        app.select_peer_audio("second");
        assert_eq!(app.state.capture().unwrap().name, second_monitor.name);
        app.select_peer_audio("first");
        assert_eq!(app.state.capture().unwrap().name, first_monitor.name);

        app.apply(DaemonCommand::SetPeerInput {
            peer_id: "first".into(),
            name: None,
            duplex: false,
        })
        .unwrap();
        app.apply(DaemonCommand::SetOutput(None)).unwrap();
        assert_eq!(app.state.capture().unwrap().name, second_monitor.name);
        assert_eq!(app.state.output().unwrap().name, first_output.name);
    }

    #[test]
    fn audio_updates_restart_only_for_changed_endpoints_and_reconfirm_duplex() {
        let mut monitor = sound_device("Monitor", DeviceKind::Monitor, true);
        let microphone = sound_device("Microphone", DeviceKind::Input, true);
        let mut first_output = sound_device("Headset", DeviceKind::Output, true);
        let mut second_output = sound_device("Speakers", DeviceKind::Output, false);
        let mut app = Engine {
            state: DaemonSnapshot {
                direction: Direction::Duplex,
                headphones: true,
                duplex_capture: Some(microphone.name.clone()),
                devices: Devices {
                    captures: vec![monitor.clone(), microphone.clone()],
                    outputs: vec![first_output.clone(), second_output.clone()],
                    ..Devices::default()
                },
                ..DaemonSnapshot::default()
            },
            ..Engine::default()
        };
        start_host(&mut app, PairingKey::generate().unwrap());
        let session = Arc::clone(&app.live.as_ref().unwrap().session);
        app.live.as_mut().unwrap().view.phase = Phase::Opening;
        monitor.is_default = false;
        first_output.label = "New label".into();
        app.update_audio_devices(Devices {
            captures: vec![monitor.clone(), microphone.clone()],
            outputs: vec![first_output.clone(), second_output.clone()],
            ..Devices::default()
        });
        let live = app.live.as_ref().unwrap();
        assert!(live.view.phase == Phase::Opening);
        assert!(app.state.headphones);
        assert_eq!(live.route.capture.as_ref().unwrap().name, microphone.name);

        first_output.is_default = false;
        second_output.is_default = true;
        app.update_audio_devices(Devices {
            captures: vec![monitor, microphone],
            outputs: vec![first_output, second_output],
            ..Devices::default()
        });
        assert!(!app.state.headphones);
        let live = app.live.as_ref().unwrap();
        assert!(Arc::ptr_eq(&live.session, &session));
        assert!(live.route.capture.is_none());
        assert_eq!(live.route.playback.as_ref().unwrap().name, "Speakers");
    }

    #[test]
    fn auto_send_prefers_the_vow_monitor_when_apps_play_into_it() {
        let desktop = sound_device("desktop.monitor", DeviceKind::Monitor, true);
        let vow = sound_device(
            crate::virtual_audio::MONITOR_NAME,
            DeviceKind::Monitor,
            false,
        );
        let microphone = sound_device("microphone", DeviceKind::Input, true);
        let mut state = DaemonSnapshot {
            devices: Devices {
                captures: vec![desktop.clone(), vow.clone(), microphone.clone()],
                vow_monitor_available: true,
                ..Devices::default()
            },
            ..Default::default()
        };

        assert_eq!(state.capture().unwrap().name, desktop.name);
        state.devices.vow_has_playback = true;
        assert_eq!(state.capture().unwrap().name, vow.name);
        state.capture = Some(desktop.name.clone());
        assert_eq!(state.capture().unwrap().name, desktop.name);
        state.direction = Direction::Duplex;
        assert_eq!(state.capture().unwrap().name, desktop.name);
        state.capture = None;
        state.devices.vow_has_playback = false;
        assert_eq!(state.capture().unwrap().name, desktop.name);
        state.devices.vow_has_playback = true;
        assert_eq!(state.capture().unwrap().name, vow.name);

        state.devices.vow_monitor_available = false;
        assert_eq!(state.capture().unwrap().name, desktop.name);
        let usb = sound_device("USB.monitor", DeviceKind::Monitor, false);
        state.devices.captures.push(usb.clone());
        state.capture = Some(usb.name.clone());
        assert_eq!(state.capture().unwrap().name, usb.name);
        state.duplex_capture = Some(desktop.name.clone());
        assert_eq!(state.capture().unwrap().name, desktop.name);
        state.duplex_capture = Some(microphone.name.clone());
        assert_eq!(state.capture().unwrap().name, microphone.name);
    }

    #[test]
    fn duplex_monitor_sends_without_headphones_and_never_falls_back_to_a_microphone() {
        let vow = sound_device(
            crate::virtual_audio::MONITOR_NAME,
            DeviceKind::Monitor,
            false,
        );
        let microphone = sound_device("microphone", DeviceKind::Input, true);
        let output = sound_device("speakers", DeviceKind::Output, true);
        let mut app = Engine {
            state: DaemonSnapshot {
                direction: Direction::Duplex,
                devices: Devices {
                    captures: vec![vow.clone(), microphone.clone()],
                    outputs: vec![output.clone()],
                    vow_monitor_available: true,
                    ..Devices::default()
                },
                ..DaemonSnapshot::default()
            },
            ..Engine::default()
        };

        let (route, notice) = app.route();
        assert!(route.capture.as_ref() == Some(&vow));
        assert!(route.playback.as_ref() == Some(&output));
        assert!(notice.is_none());

        app.state.devices.vow_monitor_available = false;
        let (route, notice) = app.route();
        assert!(route.capture.is_none() && route.playback.as_ref() == Some(&output));
        assert!(notice.is_some());

        app.state.duplex_capture = Some(microphone.name.clone());
        assert!(app.route().0.capture.is_none());
        assert_eq!(app.route().1, Some("Confirm headphones for duplex."));
        app.state.headphones = true;
        assert!(app.route().0.capture.as_ref() == Some(&microphone));
    }

    #[test]
    fn media_click_during_status_outage_never_retargets_a_replaced_session() {
        let mut engine = Engine {
            state: DaemonSnapshot {
                direction: Direction::Paused,
                ..Default::default()
            },
            ..Engine::default()
        };
        start_host(&mut engine, PairingKey::generate().unwrap());
        let original = engine.live.as_ref().unwrap().view.session_id.clone();
        let mut snapshot = seek_snapshot(&original, None);
        snapshot.live.as_mut().unwrap().media.players[0].can_play = true;
        let mut app = App::new();
        app.apply_snapshot(snapshot.clone());
        app.daemon_status_unavailable(None);
        app.activate(Field::Media(17, MediaAction::Play));

        engine.live.as_mut().unwrap().view.session_id = "replacement".into();
        snapshot.live.as_mut().unwrap().session_id = "replacement".into();
        app.apply_status(snapshot, Instant::now());
        let action = app.take_actions().pop().unwrap();
        assert_eq!(
            action.command,
            DaemonCommand::MediaAction {
                session_id: original,
                player_id: 17,
                action: MediaAction::Play,
            }
        );
        assert_eq!(
            engine.apply(action.command).unwrap_err().to_string(),
            "That media session has already ended."
        );
        assert_eq!(engine.live.as_ref().unwrap().view.session_id, "replacement");
        assert!(app.take_actions().is_empty());
    }

    #[test]
    fn closing_frontend_preserves_the_active_engine() {
        let mut engine = Engine {
            state: DaemonSnapshot {
                direction: Direction::Paused,
                ..Default::default()
            },
            ..Engine::default()
        };
        start_host(&mut engine, PairingKey::generate().unwrap());
        let mut first_client = App::new();
        first_client.apply_snapshot(engine.snapshot());
        first_client.key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE));
        assert!(first_client.quit);
        assert!(first_client.clear_daemon());
        drop(first_client);

        let mut next_client = App::new();
        next_client.apply_snapshot(engine.snapshot());
        assert!(next_client.live.is_some());
        assert!(engine.live.is_some());
    }

    #[test]
    fn nearby_focus_tracks_device_identity_as_rows_move() {
        let mut app = App::default();
        let mut target = Peer {
            id: "target".into(),
            name: "Alpha".into(),
            kind: PeerKind::Laptop,
        };
        let other = Peer {
            id: "other".into(),
            name: "Beta".into(),
            kind: PeerKind::Android,
        };
        app.apply_snapshot(DaemonSnapshot {
            peers: vec![target.clone(), other.clone()],
            listening: true,
            ..Default::default()
        });
        app.focus(Field::Peer(0));

        target.name = "Zulu".into();
        app.apply_snapshot(DaemonSnapshot {
            peers: vec![other.clone(), target.clone()],
            listening: true,
            ..Default::default()
        });
        assert_eq!(app.peers[0], other);
        assert_eq!(app.focus, Field::Peer(1));
        assert_eq!(app.peers[1], target);

        let replacement = Peer {
            id: "replacement".into(),
            ..target
        };
        app.apply_snapshot(DaemonSnapshot {
            peers: vec![other, replacement],
            listening: true,
            ..Default::default()
        });
        assert_eq!(app.focus, Field::Connections);
        app.activate(Field::Peer(1));
        assert!(
            matches!(app.take_commands().as_slice(), [DaemonCommand::Connect { peer_id }] if peer_id == "replacement")
        );
        assert!(app.pending.is_none());
    }

    #[test]
    fn handshake_timeout_applies_with_audio_paused() {
        let mut app = Engine {
            state: DaemonSnapshot {
                direction: Direction::Paused,
                ..Default::default()
            },
            ..Engine::default()
        };
        start_host(&mut app, PairingKey::generate().unwrap());
        app.live.as_mut().unwrap().connection_deadline = Instant::now();
        app.tick();
        assert!(app.live.is_none());
        let mut frontend = App::new();
        frontend.apply_snapshot(app.snapshot());
        assert!(frontend.visible_notice().is_none());
        assert!(frontend.peer_notices().any(|notice| {
            notice.peer.id == TEST_PREFERENCE_PEER_ID
                && matches!(&notice.message, Notice::Error(message) if message == "Connection timed out.")
        }));
    }

    #[test]
    fn remembered_rows_and_recovery_are_bound_to_the_same_identity() {
        let online = Peer {
            id: "online".into(),
            name: "Device".into(),
            kind: PeerKind::Pc,
        };
        let offline = Peer {
            id: "offline".into(),
            ..online.clone()
        };
        let mut app = App::new();
        app.apply_snapshot(DaemonSnapshot {
            known_peers: vec![offline, online.clone()],
            peers: vec![online.clone()],
            listening: true,
            ..Default::default()
        });
        app.activate(Field::Connections);
        assert!(app.fields().contains(&Field::Forget(0)));
        app.activate(Field::Forget(1));
        assert_eq!(
            app.take_commands(),
            [DaemonCommand::Forget {
                peer_id: online.id.clone()
            }]
        );
        app.activate(Field::Home);

        let now = Instant::now();
        let mut intent = ConnectionIntent::new("selected-link".into(), online, true, true);
        intent.schedule(now, Duration::ZERO);
        let mut engine = Engine {
            desired: Some(intent),
            ..Default::default()
        };
        app.apply_snapshot(engine.snapshot());
        assert!(app.recovering().is_some());
        app.activate(Field::Disconnect);
        assert!(engine
            .apply(DaemonCommand::Disconnect {
                link_id: "old-link".into()
            })
            .is_err());
        for command in app.take_commands() {
            engine.apply(command).unwrap();
        }
        assert!(engine.desired.is_none());
        assert!(!engine.try_recovery(now + MAX_RECOVERY_RETRY * 2));
    }

    #[test]
    fn explicit_route_feedback_preserves_terminal_status_and_ignores_stale_acks() {
        use AudioRouteStatus::{Applied, Disconnected, Idle, Pending, Rejected, TimedOut};

        let mut change = PeerRouteRequest {
            enabled: false,
            deadline: Instant::now() + PEER_ROUTE_REQUEST_WINDOW,
            progress: PeerRouteProgress::Queued,
        };
        change.observe(Rejected, false);
        assert!(
            change.progress == PeerRouteProgress::Queued,
            "the old ack cannot finish a new request"
        );
        change.progress = PeerRouteProgress::Submitted;
        change.observe(Pending, false);
        assert!(
            change.progress == PeerRouteProgress::Submitted,
            "the same epoch keeps its pending request"
        );
        change.observe(Disconnected, false);
        assert!(
            change.progress == PeerRouteProgress::Queued,
            "the new epoch can receive a fresh request"
        );
        change.progress = PeerRouteProgress::Submitted;
        change.observe(Applied, true);
        assert_eq!(change.status(), Applied);
        change.observe(Disconnected, true);
        assert_eq!(change.status(), Applied);

        assert_eq!(
            user_route_notice([Idle, Pending]),
            Some("Syncing audio settings…")
        );
        assert_eq!(
            user_route_notice([TimedOut, Pending]),
            Some("Peer did not answer the audio request.")
        );
        assert_eq!(
            user_route_notice([Rejected, Pending]),
            Some("The other device could not apply the audio change.")
        );
        assert_eq!(user_route_notice([Idle, Applied]), None);
    }

    #[test]
    fn brief_authenticated_recoveries_preserve_retry_backoff() {
        let peer = Peer {
            id: TEST_PREFERENCE_PEER_ID.into(),
            name: "Phone".into(),
            kind: PeerKind::Android,
        };
        let mut intent = ConnectionIntent::new("test-link".into(), peer, true, true);
        let mut now = Instant::now();

        for delay in [500, 1_000, 2_000, 4_000, 8_000, 8_000] {
            let delay = Duration::from_millis(delay);
            intent.schedule(now, SOFT_RECOVERY_WINDOW);
            now += SOFT_RECOVERY_WINDOW + delay;
            assert_eq!(intent.retry_at, Some(now));

            intent.connected(now);
            assert_eq!(intent.retry_at, None);
            now += STABLE_LINK_WINDOW - Duration::from_millis(1);
            intent.connected(now);
            assert_eq!(intent.retry_delay, (delay * 2).min(MAX_RECOVERY_RETRY));
        }

        intent.connected(now + Duration::from_millis(1));
        assert_eq!(intent.retry_delay, FIRST_RECOVERY_RETRY);
        intent.schedule(now + Duration::from_millis(2), SOFT_RECOVERY_WINDOW);
        assert_eq!(
            intent.retry_at,
            Some(now + Duration::from_millis(2) + SOFT_RECOVERY_WINDOW + FIRST_RECOVERY_RETRY)
        );
    }

    #[test]
    fn lost_intent_after_restart_requires_a_new_connection_without_claiming_decline() {
        let initiator = Peer {
            id: "phone".into(),
            name: "Phone".into(),
            kind: PeerKind::Android,
        };
        let receiver = Peer {
            id: "desktop".into(),
            name: "Desktop".into(),
            kind: PeerKind::Pc,
        };
        let mut offer = Offer {
            id: "recovery".into(),
            device: initiator.clone(),
            remembered: true,
            recovering: true,
        };
        let restarted = Engine {
            state: DaemonSnapshot {
                known_peers: vec![initiator],
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(
            restarted.incoming_offer_action(&offer),
            IncomingOfferAction::RecoveryUnavailable
        );
        offer.recovering = false;
        assert_eq!(
            restarted.incoming_offer_action(&offer),
            IncomingOfferAction::Receive
        );

        for recovering in [true, false] {
            let mut desired = ConnectionIntent::new("link".into(), receiver.clone(), true, true);
            desired.accepted_by_both = recovering;
            let mut sender = Engine {
                state: DaemonSnapshot {
                    pending: Some(Pending {
                        id: "offer".into(),
                        device: receiver.clone(),
                        direction: OfferDirection::Outgoing,
                    }),
                    approved: true,
                    ..Default::default()
                },
                desired: Some(desired),
                ..Default::default()
            };
            sender.finish_declined_offer(receiver.clone());
            assert!(sender.desired.is_none() && sender.state.pending.is_none());
            assert!(!sender.state.approved);
            assert!(!sender.try_recovery(Instant::now() + MAX_RECOVERY_RETRY));
            assert_eq!(
                sender.state.peer_notice.unwrap().message,
                if recovering {
                    Notice::Info("Connect again to resume.".into())
                } else {
                    Notice::Error("Connection request declined.".into())
                }
            );
        }
    }

    #[test]
    fn repeated_connect_keeps_the_same_approved_request_and_recovery_schedule() {
        let peer = Peer {
            id: TEST_PREFERENCE_PEER_ID.into(),
            name: "Phone".into(),
            kind: PeerKind::Android,
        };
        let other = Peer {
            id: "other".into(),
            ..peer.clone()
        };
        let connect = |peer: &Peer| DaemonCommand::Connect {
            peer_id: peer.id.clone(),
        };
        let desired = ConnectionIntent::new("original-link".into(), peer.clone(), true, true);
        let mut engine = Engine {
            desired: Some(desired),
            ..Default::default()
        };
        for direction in [OfferDirection::Outgoing, OfferDirection::Incoming] {
            engine.state.pending = Some(Pending {
                id: "original-offer".into(),
                device: peer.clone(),
                direction,
            });
            engine.state.approved = true;
            let pending = engine.state.pending.clone();
            engine.apply(connect(&peer)).unwrap();
            assert!(engine.state.pending == pending);
            assert!(engine.state.approved);
            assert_eq!(
                engine.apply(connect(&other)).unwrap_err().kind(),
                io::ErrorKind::ResourceBusy
            );
            assert!(engine.state.pending == pending);
        }

        engine.state.pending = None;
        engine.state.approved = false;
        let desired = engine.desired.as_mut().unwrap();
        desired.accepted_by_both = true;
        desired.schedule(Instant::now(), Duration::ZERO);
        let schedule = (desired.retry_at, desired.retry_delay);
        engine.apply(connect(&peer)).unwrap();
        assert!(engine.state.pending.is_none());
        let desired = engine.desired.as_ref().unwrap();
        assert_eq!(desired.view.id, "original-link");
        assert_eq!((desired.retry_at, desired.retry_delay), schedule);
        assert!(desired.accepted_by_both);
    }

    #[test]
    fn connect_does_not_consent_to_a_same_peer_incoming_prompt() {
        let peer = Peer {
            id: TEST_PREFERENCE_PEER_ID.into(),
            name: "Phone".into(),
            kind: PeerKind::Android,
        };
        let mut engine = Engine {
            state: DaemonSnapshot {
                pending: Some(Pending {
                    id: "incoming".into(),
                    device: peer.clone(),
                    direction: OfferDirection::Incoming,
                }),
                ..Default::default()
            },
            ..Default::default()
        };
        let pending = engine.state.pending.clone();
        assert_eq!(
            engine
                .apply(DaemonCommand::Connect { peer_id: peer.id })
                .unwrap_err()
                .kind(),
            io::ErrorKind::ResourceBusy
        );
        assert!(engine.state.pending == pending);
        assert!(!engine.state.approved);
        assert!(engine.desired.is_none());
    }

    #[test]
    fn incoming_recovery_preserves_a_live_link_and_allows_crossed_attempts() {
        let peer = Peer {
            id: TEST_PREFERENCE_PEER_ID.into(),
            name: "Phone".into(),
            kind: PeerKind::Android,
        };
        let mut engine = Engine {
            state: DaemonSnapshot {
                direction: Direction::Paused,
                ..Default::default()
            },
            desired: Some(ConnectionIntent::new(
                "test-link".into(),
                peer.clone(),
                true,
                true,
            )),
            ..Default::default()
        };
        let mut offer = Offer {
            id: "incoming".into(),
            device: peer.clone(),
            remembered: true,
            recovering: true,
        };
        start_host(&mut engine, PairingKey::generate().unwrap());
        engine.live.as_mut().unwrap().view.stats.peer = Some(LOOPBACK);
        assert_eq!(
            engine.incoming_offer_action(&offer),
            IncomingOfferAction::Busy
        );
        let session = Arc::clone(&engine.live.as_ref().unwrap().session);
        engine
            .apply(DaemonCommand::Connect {
                peer_id: peer.id.clone(),
            })
            .unwrap();
        assert!(Arc::ptr_eq(&engine.live.as_ref().unwrap().session, &session));
        assert_eq!(engine.live.as_ref().unwrap().view.session_id, "test-link");
        let mut other = offer.clone();
        other.device.id = "different-peer".into();
        assert_eq!(
            engine.incoming_offer_action(&other),
            IncomingOfferAction::RecoveryUnavailable
        );

        engine.live = None;
        engine.state.pending = Some(Pending {
            id: "displaced-outgoing".into(),
            device: peer,
            direction: OfferDirection::Outgoing,
        });
        assert_eq!(
            engine.incoming_offer_action(&offer),
            IncomingOfferAction::Receive
        );
        offer.id = "displaced-outgoing".into();
        assert_eq!(
            engine.incoming_offer_action(&offer),
            IncomingOfferAction::Ignore
        );
        engine.state.pending = None;
        offer.remembered = false;
        assert_eq!(
            engine.incoming_offer_action(&offer),
            IncomingOfferAction::RecoveryUnavailable
        );
    }

    fn unsaved_established_link() -> Engine {
        let mut engine = Engine {
            state: DaemonSnapshot {
                direction: Direction::Paused,
                ..Default::default()
            },
            ..Default::default()
        };
        start_host(&mut engine, PairingKey::generate().unwrap());
        let live = engine.live.as_mut().unwrap();
        live.has_connected = true;
        assert!(live.view.stats.peer.is_none());
        engine.desired = Some(ConnectionIntent::new(
            live.view.id.clone(),
            live.view.peer.clone().unwrap(),
            true,
            false,
        ));
        engine
    }

    #[test]
    fn unsaved_link_defers_a_busy_confirmation_and_keeps_the_current_binding() {
        let mut engine = unsaved_established_link();
        let owner = Arc::clone(&engine.live.as_ref().unwrap().session);
        let now = Instant::now();
        assert!(!engine.poll_link_transport_with(now, |session| {
            assert!(std::ptr::eq(session, owner.as_ref()));
            None
        }));
        assert!(!engine.poll_link_transport_with(now, |session| {
            assert!(std::ptr::eq(session, owner.as_ref()));
            Some(UnboundRetirement::Bound(LOOPBACK))
        }));
        let live = engine.live.as_ref().unwrap();
        assert!(Arc::ptr_eq(&owner, &live.session));
        assert_eq!(live.view.stats.peer, None); // No complete bound sample yet.
        assert!(live.soft_recovery_deadline.is_none());
        assert!(!engine.desired.as_ref().unwrap().remembered);
        assert!(engine.state.peer_notice.is_none());
    }

    #[test]
    fn stale_absence_preserves_paused_presentation_until_an_authoritative_poll() {
        let now = Instant::now();
        let backoff = now + Duration::from_secs(300);
        let mut engine = unsaved_established_link();
        let bound = Stats { peer: Some(LOOPBACK), ..Stats::default() };
        let paused = seek_snapshot("test-link", None).live.unwrap().media;
        let mut playing = paused.clone();
        playing.players[0].playback = MediaPlayback::Playing;
        let live = engine.live.as_mut().unwrap();
        live.route.playback = Some(sound_device("speakers", DeviceKind::Output, true));
        live.set_media_peer_revision(Some(1));
        // Exercise the real helper backoff without starting an MPRIS child.
        *live.remote_players.helper_retry() = Some(backoff);
        let no_claim = |_: &Session| panic!("a bound sample does not request retirement");
        engine.poll_sampled_link(now, bound, no_claim, |_| (Some(1), playing));
        engine.poll_sampled_link(now, bound, no_claim, |_| (Some(1), paused.clone()));
        assert_eq!(*engine.live.as_mut().unwrap().remote_players.helper_retry(), Some(backoff));

        for result in [None, Some(UnboundRetirement::Bound(LOOPBACK))] {
            let changed = engine.poll_sampled_link(now, Stats::default(), |_| result, |_| {
                panic!("an indeterminate sample cannot publish media")
            });
            let live = engine.live.as_mut().unwrap();
            assert!(!changed);
            assert_eq!(live.view.stats, bound);
            assert_eq!(live.view.media, paused);
            assert_eq!(*live.remote_players.helper_retry(), Some(backoff));
            engine.poll_sampled_link(now, bound, no_claim, |_| (Some(1), paused.clone()));
            assert_eq!(*engine.live.as_mut().unwrap().remote_players.helper_retry(), Some(backoff));
        }

        // A different epoch advertises the same ID already paused.
        engine.poll_sampled_link(now, bound, no_claim, |_| (Some(2), paused.clone()));
        assert!(engine.live.as_mut().unwrap().remote_players.helper_retry().is_none());
        let live = engine.live.as_mut().unwrap();
        let (active, _, _) = live.media_presentation.select(now, true, 0, 0, &paused.players);
        assert!(active.is_empty());
        assert!(engine.poll_sampled_link(now, Stats::default(), Session::try_retire_if_unbound, |_| {
            panic!("terminal absence cannot publish media")
        }));
        assert!(engine.live.is_none());
    }

    #[test]
    fn unconfirmed_return_preserves_the_selected_session_and_current_media() {
        let now = Instant::now();
        let mut engine = unsaved_established_link();
        let session = Arc::clone(&engine.live.as_ref().unwrap().session);
        let selected = engine.desired.as_ref().unwrap().view.id.clone();
        let media = seek_snapshot("test-link", None).live.unwrap().media;
        let live = engine.live.as_mut().unwrap();
        live.route.capture = Some(sound_device("microphone", DeviceKind::Input, true));
        live.route.playback = Some(sound_device("speakers", DeviceKind::Output, true));
        let route = live.route.clone();
        live.set_media_peer_revision(Some(1));
        *live.remote_players.helper_retry() = Some(now + Duration::from_secs(60));
        let bound = Stats { peer: Some(LOOPBACK), rtt_ms: Some(15.0), ..Stats::default() };
        let no_retirement = |_: &Session| panic!("retained binding must not be retired");
        engine.poll_sampled_link(now, bound, no_retirement, |_| (Some(1), media.clone()));
        let recovering = Stats { return_unconfirmed: true, rtt_ms: None, ..bound };
        engine.poll_sampled_link(now, recovering, no_retirement, |_| (Some(1), media.clone()));
        let live = engine.live.as_ref().unwrap();
        assert!(Arc::ptr_eq(&session, &live.session));
        assert_eq!(engine.desired.as_ref().unwrap().view.id, selected);
        assert_eq!(live.view.stats, recovering);
        assert_eq!(live.view.media, media);
        assert!(live.route == route);
        assert!(live.soft_recovery_deadline.is_none());
    }

    #[test]
    fn stale_media_is_withdrawn_when_the_owner_or_receive_route_changes() {
        let now = Instant::now();
        for replace in [false, true] {
            let mut engine = unsaved_established_link();
            let live = engine.live.as_mut().unwrap();
            live.set_media_peer_revision(Some(1));
            if replace {
                live.route.playback = Some(sound_device("speakers", DeviceKind::Output, true));
                engine.desired.as_mut().unwrap().view.id = "replacement".into();
            }
            live.view.stats.peer = Some(LOOPBACK);
            live.view.media = seek_snapshot("test-link", None).live.unwrap().media;
            live.view.media_action_status = MediaActionStatus::Pending;
            *live.remote_players.helper_retry() = Some(now + Duration::from_secs(300));
            assert!(engine.poll_sampled_link(now, Stats::default(), |_| None, |_| {
                panic!("a discarded sample cannot supply replacement media")
            }));
            let live = engine.live.as_mut().unwrap();
            assert_eq!(live.view.media, MediaSnapshot::default());
            assert_eq!(live.view.media_action_status, MediaActionStatus::Idle);
            assert!(live.remote_players.helper_retry().is_none());
            assert!(live.media_peer_revision.is_none());
        }
    }

    #[test]
    fn sampled_goodbye_records_the_terminal_cause_for_a_remembered_link() {
        let mut engine = unsaved_established_link();
        engine.desired.as_mut().unwrap().remembered = true;
        let sampled = Stats {
            remote_disconnected: true,
            sent_signal_packets: 7,
            ..Stats::default()
        };
        assert!(engine.poll_sampled_link(
            Instant::now(),
            sampled,
            |_| panic!("a sampled Goodbye already confirms retirement"),
            |_| panic!("terminal status must not request media"),
        ));
        assert!(engine.live.is_none() && engine.desired.is_none());
        let [row] = engine.terminal_link_diagnostics.as_slice() else {
            panic!("expected one terminal diagnostic");
        };
        assert!(row.starts_with("VOWAudio event=link_lost reason=remote_disconnect terminal=true "));
        assert!(row.contains("tx_signal_packets_total=7"));
    }

    #[test]
    fn unsaved_link_retires_confirmed_absence_without_a_recovery_window() {
        let mut engine = unsaved_established_link();
        assert!(engine.poll_link_transport(Instant::now()));
        assert!(engine.live.is_none() && engine.desired.is_none());
        let [row] = engine.terminal_link_diagnostics.as_slice() else {
            panic!("expected one terminal diagnostic");
        };
        assert!(row.starts_with(
            "VOWAudio event=link_lost reason=transport_interrupted terminal=true ",
        ));
        assert_eq!(
            engine.state.peer_notice.unwrap().message,
            Notice::Error("Peer disconnected.".into())
        );

        let mut engine = unsaved_established_link();
        assert!(engine.poll_link_transport_with(Instant::now(), |_| {
            Some(UnboundRetirement::RemoteDisconnected)
        }));
        assert!(engine.live.is_none() && engine.desired.is_none());
        let [row] = engine.terminal_link_diagnostics.as_slice() else {
            panic!("expected one terminal diagnostic");
        };
        assert!(row.starts_with("VOWAudio event=link_lost reason=remote_disconnect terminal=true "));
        assert_eq!(
            engine.state.peer_notice.unwrap().message,
            Notice::Info("Peer disconnected.".into())
        );
    }

    #[test]
    fn superseded_unsaved_link_cannot_clear_another_selection_or_pending_offer() {
        let mut engine = unsaved_established_link();
        let desired = engine.desired.as_mut().unwrap();
        desired.view.id = "replacement".into();
        engine.state.pending = Some(Pending {
            id: "replacement-offer".into(),
            device: desired.view.peer.clone(),
            direction: OfferDirection::Outgoing,
        });
        let now = Instant::now();
        let retry_at = now + FIRST_RECOVERY_RETRY;
        engine.desired.as_mut().unwrap().retry_at = Some(retry_at);
        assert!(!engine.poll_link_transport_with(now, |_| Some(UnboundRetirement::Bound(LOOPBACK))));
        assert!(engine.terminal_link_diagnostics.is_empty());
        engine.live.as_mut().unwrap().view.stats.peer = Some(LOOPBACK);
        assert!(!engine.poll_link_transport_with(now, |_| panic!("already sampled a bound peer")));
        let desired = engine.desired.as_ref().unwrap();
        assert_eq!(desired.retry_at, Some(retry_at));
        assert!(desired.connected_since.is_none());
        assert_eq!(engine.state.pending.as_ref().unwrap().id, "replacement-offer");
        engine.live.as_mut().unwrap().view.stats.peer = None;
        assert!(engine.poll_link_transport(now));
        assert!(engine.live.is_none());
        assert_eq!(engine.desired.unwrap().view.id, "replacement");
        assert_eq!(engine.state.pending.unwrap().id, "replacement-offer");
        assert!(engine.state.peer_notice.is_none());
    }

    #[test]
    fn opening_deadline_keeps_authentication_after_the_stats_sample() {
        let key = PairingKey::generate().unwrap();
        let mut engine = Engine {
            state: DaemonSnapshot {
                direction: Direction::Paused,
                ..Default::default()
            },
            ..Default::default()
        };
        let address = start_host(&mut engine, key.clone());
        let peer = Session::start(Config {
            bind: LOOPBACK,
            mode: Mode::Join(address),
            key,
        })
        .unwrap();
        let live = engine.live.as_mut().unwrap();
        let fixture_deadline = Instant::now() + Duration::from_secs(3);
        while live.session.stats().peer.is_none() || peer.stats().peer.is_none() {
            assert!(
                Instant::now() < fixture_deadline,
                "The fixture link did not open."
            );
            thread::sleep(Duration::from_millis(5));
        }
        assert!(live.view.stats.peer.is_none() && !live.has_connected);
        let now = Instant::now();
        live.connection_deadline = now;
        assert!(engine.poll_link_transport(now));
        let live = engine.live.as_ref().unwrap();
        assert!(live.view.stats.peer.is_some() && live.has_connected);
    }

    #[test]
    fn soft_timeout_recheck_honors_goodbye_after_the_stats_sample() {
        let mut engine = Engine {
            state: DaemonSnapshot {
                direction: Direction::Paused,
                ..Default::default()
            },
            desired: Some(ConnectionIntent::new(
                "test-link".into(),
                Peer {
                    id: TEST_PREFERENCE_PEER_ID.into(),
                    name: "Loopback".into(),
                    kind: PeerKind::Unknown,
                },
                true,
                true,
            )),
            ..Default::default()
        };
        let key = PairingKey::generate().unwrap();
        let address = start_host(&mut engine, key.clone());
        let peer = Session::start(Config {
            bind: LOOPBACK,
            mode: Mode::Join(address),
            key,
        })
        .unwrap();
        let host = Arc::clone(&engine.live.as_ref().unwrap().session);
        let deadline = Instant::now() + Duration::from_secs(3);
        while host.stats().peer.is_none() || peer.stats().peer.is_none() {
            assert!(Instant::now() < deadline, "The fixture link did not open.");
            thread::sleep(Duration::from_millis(5));
        }

        let now = Instant::now();
        let live = engine.live.as_mut().unwrap();
        live.view.stats = host.stats();
        live.view.stats.peer = None;
        live.has_connected = true;
        live.soft_recovery_deadline = Some(now);
        engine
            .desired
            .as_mut()
            .unwrap()
            .schedule(now, Duration::ZERO);
        assert!(!engine.recheck_soft_timeout());

        peer.disconnect();
        let deadline = Instant::now() + Duration::from_secs(3);
        while !host.stats().remote_disconnected {
            assert!(
                Instant::now() < deadline,
                "The fixture Goodbye did not arrive."
            );
            thread::sleep(Duration::from_millis(5));
        }
        assert!(!engine.live.as_ref().unwrap().view.stats.remote_disconnected);
        assert!(engine.terminal_link_diagnostics.is_empty());
        assert!(engine.recheck_soft_timeout());
        assert!(engine.live.is_none() && engine.desired.is_none());
        let [row] = engine.terminal_link_diagnostics.as_slice() else {
            panic!("expected one terminal diagnostic");
        };
        assert!(row.starts_with("VOWAudio event=link_lost reason=remote_disconnect terminal=true "));
        assert!(!engine.try_recovery(Instant::now() + MAX_RECOVERY_RETRY));
        assert_eq!(
            engine.state.peer_notice.unwrap().message,
            Notice::Info("Peer disconnected.".into())
        );
    }

    #[test]
    fn failed_incoming_offer_does_not_start_a_new_manual_offer() {
        let peer = Peer {
            id: TEST_PREFERENCE_PEER_ID.into(),
            name: "Loopback".into(),
            kind: PeerKind::Unknown,
        };
        let mut engine = Engine {
            state: DaemonSnapshot {
                pending: Some(Pending {
                    id: "incoming".into(),
                    device: peer.clone(),
                    direction: OfferDirection::Incoming,
                }),
                approved: true,
                ..Default::default()
            },
            desired: Some(ConnectionIntent::new("incoming".into(), peer, false, true)),
            ..Default::default()
        };
        let now = Instant::now();
        engine.attempt_failed(now, "Connection request expired.".into());
        assert!(engine.desired.is_none() && engine.state.pending.is_none());
        assert!(!engine.try_recovery(now + MAX_RECOVERY_RETRY));
    }

    #[test]
    #[ignore = "requires IPv4 multicast loopback on the default network interface"]
    fn recovery_keeps_intent_and_remote_disconnect_ends_it_on_both_sides() {
        let directory = std::env::temp_dir().join(format!(
            "vow-desktop-recovery-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
        ));
        std::fs::create_dir(&directory).unwrap();
        let make_engine = |name: &str| {
            let discovery = Discovery::start_remembering(
                DiscoveryConfig {
                    name: name.into(),
                    audio_port: DEFAULT_AUDIO_PORT,
                    prefer_host: false,
                },
                PeerKind::Pc,
                0,
                &directory.join(name),
            )
            .unwrap();
            let (wake, input) = crate::wake::Wake::pair().unwrap();
            let mut engine = Engine {
                control_wake: Some(wake),
                state: DaemonSnapshot {
                    direction: Direction::Paused,
                    ..Default::default()
                },
                ..Default::default()
            };
            engine.watch_discovery(&discovery);
            engine.discovery = Some(discovery);
            (engine, input)
        };
        let (mut left, mut left_input) = make_engine("VOW recovery left");
        let (mut right, mut right_input) = make_engine("VOW recovery right");
        let right_id = right.discovery.as_ref().unwrap().local_id().to_owned();
        let wait = |left: &mut Engine, right: &mut Engine, ready: fn(&Engine, &Engine) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(12);
            loop {
                left.tick();
                right.tick();
                if ready(left, right) {
                    return;
                }
                assert!(Instant::now() < deadline);
                thread::sleep(Duration::from_millis(20));
            }
        };
        wait(&mut left, &mut right, |left, right| {
            !left.state.peers.is_empty() && !right.state.peers.is_empty()
        });
        left.offer(&right_id).unwrap();
        wait(&mut left, &mut right, |_, right| {
            right.state.pending.is_some()
        });
        let offer = right.state.pending.as_ref().unwrap().id.clone();
        right.respond(&offer, Decision::Accept).unwrap();
        let linked = |left: &Engine, right: &Engine| {
            [left, right].into_iter().all(|engine| {
                engine
                    .live
                    .as_ref()
                    .is_some_and(|link| link.view.stats.peer.is_some())
            })
        };
        wait(&mut left, &mut right, linked);

        let selected = left.live.as_ref().unwrap().view.id.clone();
        let previous_session = left.live.take().unwrap().view.session_id;
        left.attempt_failed(Instant::now(), "Simulated transport outage.".into());
        assert_eq!(left.snapshot().recovering().unwrap().id, right_id);
        wait(&mut left, &mut right, linked);
        assert_eq!(left.live.as_ref().unwrap().view.id, selected);
        assert_ne!(
            left.live.as_ref().unwrap().view.session_id,
            previous_session
        );

        left.apply(DaemonCommand::Disconnect { link_id: selected })
            .unwrap();
        wait(&mut left, &mut right, |left, right| {
            left.desired.is_none() && right.desired.is_none()
        });
        assert!(!left.try_recovery(Instant::now() + MAX_RECOVERY_RETRY * 2));
        assert!(!right.try_recovery(Instant::now() + MAX_RECOVERY_RETRY * 2));
        // With periodic maintenance paused, both control loops must still accept the
        // saved offer and publish the new sessions. No manual answer on the peer.
        left.offer(&right_id).unwrap();
        let deadline = Instant::now() + Duration::from_secs(4);
        while left.live.is_none() || right.live.is_none() {
            for (engine, input) in [(&mut left, &mut left_input), (&mut right, &mut right_input)] {
                match input.read(&mut [0; 128]) {
                    Ok(n) if n > 0 => engine.handle_control_wake(),
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => (),
                    result => panic!("control wake failed: {result:?}"),
                }
            }
            assert!(Instant::now() < deadline, "saved offer waited for maintenance");
            thread::sleep(Duration::from_millis(2));
        }
        wait(&mut left, &mut right, linked);
        drop((left, right));
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    #[ignore = "requires an isolated Pulse server with active playback on its default vow_test null sink and a vow_input null source"]
    fn live_direction_changes_keep_the_reserved_socket_and_peer() {
        let devices = audio::discover().unwrap();
        let output = devices
            .outputs
            .iter()
            .find(|device| device.is_default)
            .unwrap();
        assert_eq!(output.name, "vow_test");
        let capture = devices
            .captures
            .iter()
            .find(|device| device.name == "vow_test.monitor")
            .unwrap();
        let input = devices
            .captures
            .iter()
            .find(|device| device.name == "vow_input" && device.kind == DeviceKind::Input)
            .unwrap();
        let mut app = Engine {
            state: DaemonSnapshot {
                duplex_capture: Some(input.name.clone()),
                capture: Some(capture.name.clone()),
                output: Some(output.name.clone()),
                devices,
                direction: Direction::Paused,
                ..DaemonSnapshot::default()
            },
            ..Engine::default()
        };
        let host_key = PairingKey::generate().unwrap();
        let join_key = zeroize::Zeroizing::new(host_key.to_string())
            .parse()
            .unwrap();
        let bind = start_host(&mut app, host_key);
        let join = Session::start(Config {
            bind: LOOPBACK,
            mode: Mode::Join(bind),
            key: join_key,
        })
        .unwrap();
        let session = Arc::clone(&app.live.as_ref().unwrap().session);
        let wait = |app: &mut Engine, phase, capture, playback| {
            let end = Instant::now() + Duration::from_secs(4);
            loop {
                app.tick();
                let live = app.live.as_ref().unwrap();
                assert!(Arc::ptr_eq(&live.session, &session));
                if live.view.phase() == phase {
                    assert_eq!(live.view.stats.peer, Some(join.local_addr()));
                    assert_eq!(
                        live.route
                            .capture
                            .as_ref()
                            .map(|device| device.name.as_str()),
                        capture
                    );
                    assert_eq!(
                        live.route
                            .playback
                            .as_ref()
                            .map(|device| device.name.as_str()),
                        playback
                    );
                    break;
                }
                assert!(
                    Instant::now() < end,
                    "audio phase timed out for capture {capture:?} and playback {playback:?}: {:?}",
                    live.view.audio_error
                );
                thread::sleep(Duration::from_millis(10));
            }
        };
        wait(&mut app, Phase::Paused, None, None);
        let peer = app.live.as_ref().unwrap().view.peer.clone().unwrap();
        let peer_id = peer.id.clone();
        app.desired = Some(ConnectionIntent::new("test-link".into(), peer, true, false));

        app.apply(DaemonCommand::SetPeerSend {
            peer_id: peer_id.clone(),
            enabled: true,
        })
        .unwrap();
        wait(&mut app, Phase::Running, Some("vow_test.monitor"), None);
        let end = Instant::now() + Duration::from_secs(3);
        while join.stats().received_packets == 0 {
            assert!(Instant::now() < end, "no Pulse capture packets received");
            thread::sleep(Duration::from_millis(10));
        }

        app.apply(DaemonCommand::SetPeerReceive {
            peer_id: peer_id.clone(),
            enabled: true,
        })
        .unwrap();
        assert_eq!(app.state.direction, Direction::Duplex);
        wait(&mut app, Phase::Running, None, Some("vow_test"));
        app.apply(DaemonCommand::SetHeadphones(true)).unwrap();
        wait(
            &mut app,
            Phase::Running,
            Some("vow_input"),
            Some("vow_test"),
        );
        app.apply(DaemonCommand::SetHeadphones(false)).unwrap();
        wait(&mut app, Phase::Running, None, Some("vow_test"));

        app.apply(DaemonCommand::SetPeerSend {
            peer_id,
            enabled: false,
        })
        .unwrap();
        wait(&mut app, Phase::Running, None, Some("vow_test"));
        assert_eq!(session.local_addr(), bind);
        // A silent peer can remain connected beyond the original receive timeout.
        let end = Instant::now() + AUDIO_START_TIMEOUT + Duration::from_millis(100);
        while Instant::now() < end {
            wait(&mut app, Phase::Running, None, Some("vow_test"));
            assert_eq!(session.stats().received_packets, 0);
            thread::sleep(Duration::from_millis(100));
        }

        drop(join);
        let end = Instant::now() + Duration::from_secs(4);
        while app.live.is_some() && Instant::now() < end {
            app.tick();
            thread::sleep(Duration::from_millis(10));
        }
        assert!(app.live.is_none());
    }
}

#[cfg(test)]
#[path = "app/restart_intent_tests.rs"]
mod restart_intent_tests;
