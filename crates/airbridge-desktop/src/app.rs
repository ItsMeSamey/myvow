use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    net::UdpSocket,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use airbridge_core::SendCodecPreference;
use airbridge_core::{
    discovery::{Device as Peer, DeviceKind as PeerKind, Discovery, DiscoveryConfig, Event, Offer},
    AudioDiagnostics, AudioPreferenceField, AudioPreferenceSnapshot,
    AudioPreferences, AudioRoute, AudioRouteIntent, AudioRouteRequest, AudioRouteResult,
    AudioRouteStatus, Config, LatencySnapshot,
    MediaAction, MediaActionStatus, MediaSeek, MediaSnapshot,
    Session, SoftTimeoutState, Stats, UnboundRetirement,
    PLAYBACK_GAIN_MAX_PERCENT, PLAYBACK_GAIN_MIN_PERCENT,
};
#[cfg(test)]
use airbridge_core::{AudioPreferenceRegister, MediaPlayback, MediaPlayer, SendChannels, SendCodec};
use serde::{Deserialize, Serialize};

use crate::audio::{self, audio_endpoint, Device, DeviceKind, Devices, Phase, Route, Worker};

#[path = "app_preferences.rs"]
mod preference_engine;
mod streams;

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
const WORKER_RETRY: Duration = Duration::from_millis(750);
const PEER_ROUTE_REQUEST_WINDOW: Duration = Duration::from_secs(60);
const AUDIO_REFRESH_INTERVAL: Duration = Duration::from_secs(5);
const VOW_STREAM_REFRESH_INTERVAL: Duration = Duration::from_secs(1);
const MAX_AUDIO_PREFERENCES_BYTES: u64 = 64 * 1024;
const HEADPHONES_GUIDANCE: &str = "Confirm headphones for duplex.";
const INPUT_GUIDANCE: &str = "No input source is available. Check Source for this device.";
const OUTPUT_GUIDANCE: &str = "No output device is available. Check Settings.";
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
    #[serde(default)]
    linear_codecs_supported: bool,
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
    #[serde(default)]
    pub local_streams: Vec<airbridge_core::Stream>,
    #[serde(default)]
    pub remote_streams: Vec<airbridge_core::Stream>,
    pub virtual_output: VirtualOutputStatus,
}

impl Default for DaemonSnapshot {
    fn default() -> Self {
        Self {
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
            local_streams: Vec::new(),
            remote_streams: Vec::new(),
            virtual_output: VirtualOutputStatus::Starting,
        }
    }
}

impl DaemonSnapshot {
    #[cfg(test)]
    pub fn send_codec_preference(&self, peer_id: &str) -> SendCodecPreference {
        self.saved_audio
            .get(peer_id)
            .and_then(|audio| audio.send_codec_preference)
            .unwrap_or_else(SendCodecPreference::preferred_default)
    }

    #[cfg(test)]
    pub fn scanning(&self) -> bool {
        self.scanning
    }

    #[cfg(test)]
    pub fn recovering(&self) -> Option<&Peer> {
        self.recovering.as_ref().map(|link| &link.peer)
    }

    fn saved_device(&self, peer_id: &str) -> Option<&Peer> {
        self.known_peers.iter().find(|peer| peer.id == peer_id)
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

    #[cfg(test)]
    pub fn capture_selection_label(&self) -> String {
        selection_label(
            self.selected_capture(self.direction).is_some(),
            self.capture(),
        )
    }

    #[cfg(test)]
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
    SetStreamVolume { id: u32, volume: u16 },
    SetRemoteStreamVolume { session_id: String, id: u32, volume: u16 },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SavedAudioEdit {
    Send(bool),
    Receive(bool),
    Source { name: Option<String>, duplex: bool },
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
    worker_retry_at: Option<Instant>,
    last_drop_report: Option<Instant>,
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

// Re-selecting the already applied output may still be a legitimate request
// to reapply its route. Avoid the durable settings replacement only when the
// actual private file remains exactly the value we would write.
fn output_setting_matches(path: &Path, choice: &Option<String>) -> bool {
    let Ok(bytes) = serde_json::to_vec(choice) else {
        return false;
    };
    if bytes.len() as u64 > MAX_AUDIO_PREFERENCES_BYTES {
        return false;
    }
    let Ok(mut file) = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    else {
        return false;
    };
    let Ok(before) = file.metadata() else {
        return false;
    };
    // geteuid takes no arguments and returns this process's effective uid.
    if !before.is_file()
        || before.nlink() != 1
        || before.mode() & 0o7777 != 0o600
        || before.uid() != unsafe { libc::geteuid() }
        || before.len() != bytes.len() as u64
    {
        return false;
    }
    let mut scratch = [0u8; 4096];
    for chunk in bytes.chunks(scratch.len()) {
        if file.read_exact(&mut scratch[..chunk.len()]).is_err() || scratch[..chunk.len()] != *chunk {
            return false;
        }
    }
    if file.read(&mut scratch[..1]).ok() != Some(0) {
        return false;
    }
    let Ok(after) = path.symlink_metadata() else {
        return false;
    };
    after.is_file()
        && after.dev() == before.dev()
        && after.ino() == before.ino()
        && after.uid() == before.uid()
        && after.nlink() == before.nlink()
        && after.mode() == before.mode()
        && after.len() == before.len()
        && after.mtime() == before.mtime()
        && after.mtime_nsec() == before.mtime_nsec()
        && after.ctime() == before.ctime()
        && after.ctime_nsec() == before.ctime_nsec()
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
    mixer: Option<streams::Mixer>,
    stream_refresh_at: Option<Instant>,
    discovery_changed: Arc<AtomicBool>,
    control_wake: Option<crate::wake::Wake>,
    state: DaemonSnapshot,
    discovery: Option<Discovery>,
    discovery_wake_ready: bool,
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
        engine.mixer = streams::Mixer::start(engine.pairing_directory.clone(), Some(control_wake.clone())).ok();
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

    pub(crate) fn background_activity(&self) -> crate::background_status::Activity {
        use crate::background_status::Activity;
        let Some(live) = self.live.as_ref() else { return Activity::Idle };
        Activity::from_routes(
            live.audio_route_running(AudioRoute::Send),
            live.audio_route_running(AudioRoute::Receive),
        )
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
        if let Some(live) = self.live.as_ref().filter(|live| live.view.stats.peer.is_some()) {
            snapshot.remote_streams = live.session.remote_streams();
        }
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
            DaemonCommand::SetStreamVolume { id, volume } => {
                return self.mixer.as_ref().ok_or_else(|| stale_action("Mixer is unavailable."))?
                    .set(&self.state.local_streams, id, volume);
            }
            DaemonCommand::SetRemoteStreamVolume { session_id, id, volume } => {
                if self.live.as_ref().is_some_and(|live| live.view.session_id == session_id
                    && live.view.stats.peer.is_some() && volume <= 150
                    && live.session.set_remote_stream_volume(id, volume))
                {
                    return Ok(());
                }
                return Err(stale_action("That remote stream is no longer available."));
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
                    let path = directory.join("output-device.json");
                    if self.state.output_unreadable
                        || self.state.output != name
                        || !output_setting_matches(&path, &name)
                    {
                        write_audio_setting(&path, &name)?;
                    }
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

    /// None means retain the established 80 ms active/unknown cadence.
    /// Some(None) means no timer is needed; Some(Some(t)) is the earliest
    /// actual maintenance deadline. Worker changes independently wake the loop.
    pub(crate) fn idle_tick_deadline(&self, now: Instant) -> Option<Option<Instant>> {
        if self.control_wake.is_none()
            || (self.discovery.is_some() && !self.discovery_wake_ready)
            || self.live.is_some() || self.desired.is_some()
            || self.state.pending.is_some() || self.state.capture_request.is_some()
            || self.scan.is_some() || self.scan_again || self.scan_manual
            || self.nearby_refresh_until.is_some_and(|until| now < until)
            || self.pending_active_peer_write.is_some()
            || self.active_peer_restore_retry.is_some()
            || self.preferences.idle_poll_required()
        {
            return None;
        }
        Some([
            self.next_discovery_refresh,
            self.last_audio_scan.map(|last| last + AUDIO_REFRESH_INTERVAL),
            self.peer_notice_until,
        ].into_iter().flatten().min())
    }

    #[cfg(test)]
    pub(crate) fn idle_inventory_fixture(wake: crate::wake::Wake)
        -> (Self, impl FnMut(Vec<airbridge_core::Stream>))
    {
        let (mixer, publish) = streams::Mixer::test_inventory(wake.clone());
        let mut engine = Self::default();
        engine.mixer = Some(mixer);
        engine.control_wake = Some(wake);
        (engine, publish)
    }

    pub(crate) fn refresh_idle_state(&mut self, virtual_output: VirtualOutputStatus) {
        self.set_virtual_output(virtual_output);
        self.tick();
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
            && self.maintain_discovery(now);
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
        if let Some(mixer) = &self.mixer {
            if let Some(streams) = mixer.latest() {
                self.state.local_streams = streams;
                self.stream_refresh_at = None;
                changed = true;
            }
            if let Some(live) = self.live.as_ref().filter(|live| live.view.stats.peer.is_some()) {
                // An authenticated rebind clears the transport's list, even
                // when Pulse has no change to report. Unchanged lists are cheap.
                if self.stream_refresh_at.is_none_or(|at| now >= at) {
                    live.session.set_local_streams_ref(&self.state.local_streams);
                    self.stream_refresh_at = Some(now + Duration::from_secs(1));
                }
                // Bound work per tick even when a peer continuously moves a slider.
                for _ in 0..16 {
                    let Some((id, value)) = live.session.take_stream_volume() else { break };
                    let _ = mixer.set(&self.state.local_streams, id, value);
                }
            }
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
        let retry_due = live.worker.is_none()
            && live.worker_retry_at.is_some_and(|at| now >= at)
            && live.session.has_bound_peer();
        if retry_due {
            // Re-evaluate the current endpoints and duplex consent. A stale route
            // must never reopen capture after the user changed their settings.
            self.apply_audio_route();
        }
        let Some(live) = &self.live else { return false; };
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
            live.worker_retry_at = Some(now + WORKER_RETRY);
            log_link_event("worker_stopped", &stats);
        }
        let audio_error =
            audio_error.or_else(|| live.worker.as_ref().and_then(Worker::route_error));
        let worker_phase = live.worker.as_ref().map(Worker::phase);
        let changed = live
            .view
            .update_audio_failure(audio_error, worker_phase.filter(|_| stats.peer.is_some()));
        let phase = worker_phase.unwrap_or(Phase::Paused);
        let dropped_frames = live.worker.as_ref().map_or(0, Worker::dropped_frames);
        // Log the first affected interval immediately. Later rows carry totals
        // so chronic jitter cannot flood the journal or the control thread.
        let prev = &live.view.stats;
        if (stats.playback_underruns > prev.playback_underruns
            || stats.dropped_playback_frames > prev.dropped_playback_frames
            || stats.dropped_capture_frames > prev.dropped_capture_frames
            || stats.lost_packets > prev.lost_packets
            || dropped_frames > live.view.dropped_frames)
            && live.last_drop_report.is_none_or(|at| now.saturating_duration_since(at) >= Duration::from_secs(1))
        {
            live.last_drop_report = Some(now);
            let _ = writeln!(io::stderr().lock(),
                "VOWAudio event=audio_gap unix_ms={} underruns={} rx_drop_frames={} tx_drop_frames={} pulse_drop_frames={} lost={} late={} queue_frames={} rtt_ms={:.1}",
                unix_ms(), stats.playback_underruns, stats.dropped_playback_frames,
                stats.dropped_capture_frames, dropped_frames, stats.lost_packets,
                stats.late_packets, stats.queued_frames, stats.rtt_ms.unwrap_or(-1.0));
        }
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
        let linear_codecs_supported = live.session.peer_supports_linear_codecs();
        let changed = changed
            || live.view.codec_profiles_supported != codec_profiles_supported
            || live.view.linear_codecs_supported != linear_codecs_supported
            || live.view.stats != stats
            || live.view.phase != phase
            || live.view.dropped_frames != dropped_frames
            || live.view.media != media
            || live.view.media_action_status != media_action_status;
        live.view.codec_profiles_supported = codec_profiles_supported;
        live.view.linear_codecs_supported = linear_codecs_supported;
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
            if live.soft_recovery_deadline.take().is_some() {
                log_link_event("link_resumed", &stats);
            }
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
                log_link_event("link_timeout", &stats);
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
                log_link_event("link_interrupted", &stats);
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
                self.record_terminal_link(live.session.stats(), false);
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
        let _ = writeln!(io::stderr().lock(), "{row} unix_ms={}", unix_ms());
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

    fn watch_discovery(&self, discovery: &Discovery) -> bool {
        let Some(wake) = self.control_wake.clone() else {
            return false;
        };
        let changed = Arc::clone(&self.discovery_changed);
        // Registered once per instance. The periodic tick also drains discovery.
        discovery.set_change_listener(move || {
            if !changed.swap(true, Ordering::AcqRel) {
                wake.notify();
            }
        }).is_ok()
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
                self.discovery_wake_ready = self.watch_discovery(&discovery);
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

    fn maintain_discovery(&mut self, now: Instant) -> bool {
        // A live healthy mDNS subscription already performs exponential PTR
        // retransmission, cache expiry/refresh, interface-address changes and
        // unsolicited service announcements. Calling browse() every 30s
        // replaces that subscription and resets its transmission backoff.
        // Preserve explicit refresh, startup, active/recovering/outstanding
        // offers and retry of an actual discovery error.
        if self.discovery.is_none()
            || self.state.discovery_error.is_some()
            || self.live.is_some()
            || self.desired.is_some()
            || self.state.pending.is_some()
        {
            return self.refresh_discovery(now);
        }
        self.next_discovery_refresh = Some(now + DISCOVERY_REFRESH_INTERVAL);
        let error = self.discovery.as_ref().unwrap().check_status().err()
            .map(|error| format!("LAN discovery is unavailable. {error}"));
        let changed = self.state.discovery_error != error;
        self.state.discovery_error = error;
        changed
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
        let peers = discovery.devices_if_changed(&self.state.peers);
        let events = discovery.poll();
        let mut changed = peers.is_some_and(|peers| self.update_nearby_peers(peers, now));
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
        live.worker_retry_at = None;
        match Worker::start_with_wake(
            Arc::clone(&live.session),
            live.route.clone(),
            self.control_wake.clone(),
        ) {
            Ok(worker) => live.worker = Some(worker),
            Err(error) => {
                live.worker_retry_at = Some(Instant::now() + WORKER_RETRY);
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
        session.set_local_streams_ref(&self.state.local_streams);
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
                linear_codecs_supported: session.peer_supports_linear_codecs(),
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
            worker_retry_at: None,
            last_drop_report: None,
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

fn unix_ms() -> u128 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis()
}

fn log_link_event(event: &str, stats: &Stats) {
    let _ = writeln!(io::stderr().lock(),
        "VOWAudio event={event} unix_ms={} rtt_ms={:.1} sent={} received={} return_unconfirmed={}",
        unix_ms(), stats.rtt_ms.unwrap_or(-1.0), stats.sent_packets,
        stats.received_packets, stats.return_unconfirmed);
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

#[cfg(test)]
fn selection_label(explicit: bool, device: Option<&Device>) -> String {
    if explicit {
        device.map_or_else(|| "Selected device unavailable".into(), Device::title)
    } else {
        "Auto".into()
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    include!("app/local_route_wake_tests.rs");

    #[test]
    #[ignore = "requires isolated private mDNS namespace, never production LAN"]
    fn idle_discovery_maintenance_preserves_subscription_but_manual_pending_and_recovery_browse() {
        let discovery = Discovery::start(DiscoveryConfig {
            name: "MyVow idle maintenance fixture".into(),
            audio_port: DEFAULT_AUDIO_PORT,
            prefer_host: false,
        }).unwrap();
        let mut engine = Engine::default();
        engine.discovery = Some(discovery);
        let start = Instant::now();
        // The initial refresh indicator is a real startup scan, not a recurring
        // animation caused by checking the health of a continuing subscription.
        engine.nearby_refresh_until = Some(start + NEARBY_SCAN_WINDOW);
        for cycle in 1..=4 {
            let now = start + DISCOVERY_REFRESH_INTERVAL * cycle;
            assert!(!engine.maintain_discovery(now));
            assert_eq!(engine.next_discovery_refresh, Some(now + DISCOVERY_REFRESH_INTERVAL));
            assert_eq!(engine.nearby_refresh_until, Some(start + NEARBY_SCAN_WINDOW));
            assert!(engine.state.discovery_error.is_none());
        }
        let manual = start + DISCOVERY_REFRESH_INTERVAL * 5;
        engine.refresh_discovery(manual);
        assert_eq!(engine.nearby_refresh_until, Some(manual + NEARBY_SCAN_WINDOW));
        let peer = Peer { id: "fixture".into(), name: "Fixture".into(), kind: PeerKind::Unknown };
        engine.state.pending = Some(Pending {
            id: "offer".into(), device: peer.clone(), direction: OfferDirection::Incoming,
        });
        let pending = manual + DISCOVERY_REFRESH_INTERVAL;
        engine.maintain_discovery(pending);
        assert_eq!(engine.nearby_refresh_until, Some(pending + NEARBY_SCAN_WINDOW));
        engine.state.pending = None;
        let mut desired = ConnectionIntent::new("offer".into(), peer, true, false);
        desired.retry_at = Some(pending + Duration::from_secs(1));
        engine.desired = Some(desired);
        let recovery = pending + DISCOVERY_REFRESH_INTERVAL;
        engine.maintain_discovery(recovery);
        assert_eq!(engine.nearby_refresh_until, Some(recovery + NEARBY_SCAN_WINDOW));
        engine.desired = None;
        // A prior real refresh error still receives the established retry path.
        engine.state.discovery_error = Some("synthetic prior refresh error".into());
        let retry = recovery + DISCOVERY_REFRESH_INTERVAL;
        assert!(engine.maintain_discovery(retry));
        assert!(engine.state.discovery_error.is_none());
        assert_eq!(engine.nearby_refresh_until, Some(retry + NEARBY_SCAN_WINDOW));
    }


    #[test]
    fn idle_schedule_uses_only_real_deadlines_and_retains_pending_cadence() {
        let (wake, _input) = crate::wake::Wake::pair().unwrap();
        let now = Instant::now();
        let mut engine = Engine::default();
        assert_eq!(engine.idle_tick_deadline(now), None); // unknown wake availability
        engine.control_wake = Some(wake);
        assert_eq!(engine.idle_tick_deadline(now), Some(None));
        engine.last_audio_scan = Some(now);
        engine.next_discovery_refresh = Some(now + Duration::from_secs(30));
        engine.peer_notice_until = Some(now + Duration::from_secs(2));
        assert_eq!(engine.idle_tick_deadline(now), Some(engine.peer_notice_until));
        engine.peer_notice_until = Some(now - Duration::from_millis(1));
        assert_eq!(engine.idle_tick_deadline(now), Some(engine.peer_notice_until));
        // Real tick expires notices and leaves the next device deadline.
        engine.tick();
        assert_eq!(engine.peer_notice_until, None);
        assert_eq!(engine.idle_tick_deadline(now), Some(Some(now + AUDIO_REFRESH_INTERVAL)));
        engine.nearby_refresh_until = Some(now + NEARBY_SCAN_WINDOW);
        assert_eq!(engine.idle_tick_deadline(now), None);
        assert_eq!(engine.idle_tick_deadline(now + NEARBY_SCAN_WINDOW),
            Some(Some(now + AUDIO_REFRESH_INTERVAL)));
        engine.scan_manual = true;
        assert_eq!(engine.idle_tick_deadline(now + NEARBY_SCAN_WINDOW), None);
        engine.scan_manual = false;
        engine.nearby_refresh_until = None;
        let peer = Peer { id: "fixture".into(), name: "Fixture".into(), kind: PeerKind::Unknown };
        engine.state.pending = Some(Pending {
            id: "offer".into(), device: peer.clone(), direction: OfferDirection::Incoming,
        });
        assert_eq!(engine.idle_tick_deadline(now), None);
        engine.state.pending = None;
        let mut desired = ConnectionIntent::new("offer".into(), peer, true, false);
        desired.retry_at = Some(now + Duration::from_secs(1));
        desired.route_requests[0] = Some(PeerRouteRequest {
            enabled: true, deadline: now + Duration::from_secs(2),
            progress: PeerRouteProgress::Queued,
        });
        engine.desired = Some(desired);
        assert_eq!(engine.idle_tick_deadline(now), None);
        engine.desired = None;
        engine.active_peer_restore_retry = Some(now + Duration::from_secs(3));
        assert_eq!(engine.idle_tick_deadline(now), None);
    }

    #[test]
    fn idle_inventory_wake_refreshes_authoritative_snapshot_without_waiting_for_timer() {
        let (wake, mut input) = crate::wake::Wake::pair().unwrap();
        let mut engine = Engine::default();
        let (mixer, mut publish) = streams::Mixer::test_inventory(wake.clone());
        engine.mixer = Some(mixer);
        engine.control_wake = Some(wake);
        assert_eq!(engine.idle_tick_deadline(Instant::now()), Some(None));
        let row = airbridge_core::Stream {
            id: 42, app: "Fixture".into(), title: "Synthetic".into(), volume: Some(81), muted: false,
        };
        publish(vec![row.clone()]);
        assert_eq!(input.read(&mut [0; 1]).unwrap(), 1);
        assert!(engine.snapshot().local_streams.is_empty());
        engine.refresh_idle_state(VirtualOutputStatus::Unavailable("fixture".into()));
        let snapshot = engine.snapshot();
        assert_eq!(snapshot.local_streams, vec![row]);
        assert_eq!(snapshot.virtual_output, VirtualOutputStatus::Unavailable("fixture".into()));
        assert_eq!(engine.idle_tick_deadline(Instant::now()), Some(None));
        publish(vec![]);
        assert_eq!(input.read(&mut [0; 1]).unwrap(), 1);
        engine.refresh_idle_state(VirtualOutputStatus::Unavailable("fixture".into()));
        assert!(engine.snapshot().local_streams.is_empty());
    }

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
                linear_codecs_supported: false,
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

    fn sound_device(name: &str, kind: DeviceKind, is_default: bool) -> Device {
        Device {
            name: name.into(),
            label: name.into(),
            kind,
            is_default,
        }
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
            engine.discovery_wake_ready = engine.watch_discovery(&discovery);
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
