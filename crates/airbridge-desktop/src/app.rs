use std::{
    io,
    sync::Arc,
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use airbridge_core::{
    discovery::{Device as Peer, Discovery, DiscoveryConfig, Event},
    Config, Session, Stats, PACKET_FRAMES, SAMPLE_RATE,
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::audio::{self, Device, DeviceKind, Devices, Phase, Route, Worker};

const DEFAULT_AUDIO_PORT: u16 = 49760;
const AUDIO_START_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum OfferDirection {
    Incoming,
    Outgoing,
}

pub struct Pending {
    pub id: String,
    pub device: Peer,
    pub direction: OfferDirection,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Send,
    Receive,
    Duplex,
}

impl Direction {
    pub fn title(self) -> &'static str {
        match self {
            Self::Send => "Send",
            Self::Receive => "Receive",
            Self::Duplex => "Duplex",
        }
    }

    pub fn capture(self) -> bool {
        self != Self::Receive
    }
    pub fn playback(self) -> bool {
        self != Self::Send
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Field {
    Peer(usize),
    Accept,
    Decline,
    Cancel,
    Retry,
    Direction,
    Capture,
    Output,
    Jitter,
    Headphones,
    Port,
    Refresh,
    Disconnect,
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
    Direction(Direction),
    Capture(String),
    Output(String),
    Jitter(usize),
}

pub struct Choice {
    value: Value,
    pub label: String,
    pub detail: String,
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
    Edit(Editor),
}

pub struct Editor {
    pub field: Field,
    pub text: String,
    pub cursor: usize,
    pub replace: bool,
    pub error: Option<&'static str>,
}

impl Editor {
    fn new(field: Field, text: &str) -> Self {
        Self {
            field,
            text: text.to_owned(),
            cursor: text.len(),
            replace: true,
            error: None,
        }
    }

    pub fn title(&self) -> &'static str {
        match self.field {
            Field::Port => "Local audio listen port",
            _ => unreachable!(),
        }
    }

    fn insert(&mut self, input: &str) {
        if input.is_empty() {
            return;
        }
        let current_len = if self.replace { 0 } else { self.text.len() };
        if !input.bytes().all(|byte| byte.is_ascii_digit()) || current_len + input.len() > 5 {
            self.error = Some("Enter a port from 1 to 65535.");
            return;
        }
        if self.replace {
            self.clear();
        }
        self.text.insert_str(self.cursor, input);
        self.cursor += input.len();
        self.error = None;
    }

    fn clear(&mut self) {
        self.text.clear();
        self.cursor = 0;
        self.replace = false;
        self.error = None;
    }

    fn key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Char('a') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.replace = true
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => self.clear(),
            KeyCode::Left => {
                self.cursor = if self.replace {
                    0
                } else {
                    self.cursor.saturating_sub(1)
                };
                self.replace = false;
            }
            KeyCode::Right => {
                self.cursor = if self.replace {
                    self.text.len()
                } else {
                    (self.cursor + 1).min(self.text.len())
                };
                self.replace = false;
            }
            KeyCode::Home => {
                self.cursor = 0;
                self.replace = false;
            }
            KeyCode::End => {
                self.cursor = self.text.len();
                self.replace = false;
            }
            KeyCode::Backspace | KeyCode::Delete if self.replace => self.clear(),
            KeyCode::Backspace if self.cursor > 0 => {
                self.cursor -= 1;
                self.text.remove(self.cursor);
                self.error = None;
            }
            KeyCode::Delete if self.cursor < self.text.len() => {
                self.text.remove(self.cursor);
                self.error = None;
            }
            KeyCode::Char(c)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                let mut bytes = [0; 4];
                self.insert(c.encode_utf8(&mut bytes));
            }
            _ => {}
        }
    }
}

pub enum Notice {
    Info(&'static str),
    Error(String),
}

pub struct Live {
    worker: Worker,
    session: Arc<Session>,
    pub peer_name: String,
    peer: Peer,
    pub capture: Option<String>,
    pub output: Option<String>,
    pub stats: Stats,
    connection_deadline: Instant,
    first_audio_deadline: Option<Instant>,
    phase: Phase,
    dropped_frames: u64,
}

impl Live {
    pub fn phase(&self) -> Phase {
        if self.stats.peer.is_some() {
            self.phase
        } else {
            Phase::Waiting
        }
    }

    pub fn dropped_frames(&self) -> u64 {
        self.dropped_frames
    }

    pub fn waiting_for_audio(&self) -> bool {
        self.output.is_some() && self.phase() == Phase::Running && self.stats.received_packets == 0
    }

    fn timed_out_without_audio(&mut self, stats: &Stats, now: Instant) -> bool {
        stats.peer.is_some()
            && self.output.is_some()
            && self.capture.is_none()
            && stats.received_packets == 0
            && now
                >= *self
                    .first_audio_deadline
                    .get_or_insert(now + AUDIO_START_TIMEOUT)
    }
}

pub struct App {
    pub direction: Direction,
    pub audio_port: u16,
    pub peers: Vec<Peer>,
    pub pending: Option<Pending>,
    pub retry: bool,
    pub discovery_error: Option<String>,
    discovery: Option<Discovery>,
    retry_peer: Option<Peer>,
    approved: bool,
    capture: Option<String>,
    output: Option<String>,
    pub jitter: usize,
    pub headphones: bool,
    pub focus: Field,
    pub overlay: Option<Overlay>,
    return_from_help: Option<Overlay>,
    pub body_scroll: Scroll,
    pub overlay_scroll: Scroll,
    pub live: Option<Live>,
    pub notice: Option<Notice>,
    pub scan_error: Option<String>,
    pub devices: Devices,
    scan: Option<JoinHandle<io::Result<Devices>>>,
    pub quit: bool,
}

impl App {
    pub fn new() -> Self {
        let mut app = Self {
            direction: Direction::Send,
            audio_port: DEFAULT_AUDIO_PORT,
            peers: Vec::new(),
            pending: None,
            retry: false,
            discovery_error: None,
            discovery: None,
            retry_peer: None,
            approved: false,
            capture: None,
            output: None,
            jitter: audio::TARGET_PACKETS,
            headphones: false,
            focus: Field::Direction,
            overlay: None,
            return_from_help: None,
            body_scroll: Scroll::default(),
            overlay_scroll: Scroll::default(),
            live: None,
            notice: None,
            scan_error: None,
            devices: Devices::default(),
            scan: None,
            quit: false,
        };
        app.refresh();
        app.start_discovery();
        app
    }

    pub fn scanning(&self) -> bool {
        self.scan.is_some()
    }

    pub fn capture(&self) -> Option<&Device> {
        self.devices
            .captures
            .iter()
            .find(|d| self.capture.as_ref() == Some(&d.name))
    }

    pub fn output(&self) -> Option<&Device> {
        self.devices
            .outputs
            .iter()
            .find(|d| self.output.as_ref() == Some(&d.name))
    }

    pub fn fields(&self) -> Vec<Field> {
        if self.live.is_some() {
            return vec![Field::Disconnect];
        }
        let mut fields = match &self.pending {
            Some(pending) if self.approved || pending.direction == OfferDirection::Outgoing => {
                return vec![Field::Cancel];
            }
            Some(_) => vec![Field::Decline, Field::Accept],
            None => {
                let mut fields: Vec<_> = (0..self.peers.len()).map(Field::Peer).collect();
                if self.retry {
                    fields.push(Field::Retry);
                }
                fields
            }
        };
        fields.push(Field::Direction);
        if self.direction.capture() {
            fields.push(Field::Capture);
        }
        if self.direction.playback() {
            fields.extend([Field::Output, Field::Jitter]);
        }
        if self.direction == Direction::Duplex {
            fields.push(Field::Headphones);
        }
        if self.pending.is_none() {
            fields.push(Field::Port);
        }
        fields.push(Field::Refresh);
        fields
    }

    pub fn tick_interval(&self) -> Duration {
        Duration::from_millis(if self.scanning() { 80 } else { 150 })
    }

    pub fn tick(&mut self) -> bool {
        let mut changed = false;
        if self.scan.as_ref().is_some_and(JoinHandle::is_finished) {
            changed = true;
            match self.scan.take().unwrap().join() {
                Ok(Ok(devices)) => {
                    if self.capture.is_none() && self.direction != Direction::Duplex {
                        self.capture = devices
                            .captures
                            .iter()
                            .find(|d| d.kind == DeviceKind::Monitor && d.is_default)
                            .map(|d| d.name.clone());
                    }
                    if self.output.is_none() {
                        self.output = devices
                            .outputs
                            .iter()
                            .find(|d| d.is_default)
                            .map(|d| d.name.clone());
                    }
                    self.devices = devices;
                }
                Ok(Err(error)) => {
                    self.devices = Devices::default();
                    self.scan_error = Some(error.to_string());
                }
                Err(_) => {
                    self.devices = Devices::default();
                    self.scan_error = Some("Sound device discovery failed.".into());
                }
            }
        }
        if let Some(live) = &mut self.live {
            let stats = live.session.stats();
            let now = Instant::now();
            let phase = live.worker.phase();
            let dropped_frames = live.worker.dropped_frames();
            changed |= stats_changed(&live.stats, &stats)
                || live.phase != phase
                || live.dropped_frames != dropped_frames;
            let failure = if stats.peer.is_none() && live.stats.peer.is_some() {
                Some("Other device disconnected. Send a new request to reconnect.".to_owned())
            } else if stats.peer.is_none() && now >= live.connection_deadline {
                Some(
                    "Audio link did not start. Check the network and the host’s listen port."
                        .to_owned(),
                )
            } else if live.timed_out_without_audio(&stats, now) {
                Some(
                    "No audio arrived. Enable sending on the other device and try again."
                        .to_owned(),
                )
            } else {
                live.worker
                    .finished_error()
                    .map(|error| format!("Audio disconnected. {error}"))
            };
            live.stats = stats;
            live.phase = phase;
            live.dropped_frames = dropped_frames;
            if let Some(message) = failure {
                let peer = live.peer.clone();
                self.disconnect();
                self.connection_failed(peer, message);
                self.focus(Field::Retry);
                changed = true;
            }
        }
        changed | self.poll_discovery()
    }

    fn start_discovery(&mut self) {
        let name = std::fs::read_to_string("/etc/hostname")
            .ok()
            .or_else(|| std::env::var("HOSTNAME").ok())
            .map(|name| name.trim().to_owned())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| "Desktop".into());
        match Discovery::start(DiscoveryConfig {
            name,
            audio_port: self.audio_port,
            prefer_host: false,
        }) {
            Ok(discovery) => {
                self.discovery = Some(discovery);
                self.discovery_error = None;
                self.retry = false;
                self.notice = None;
                self.focus(Field::Direction);
            }
            Err(error) => {
                self.discovery_error = Some(format!("Could not start LAN discovery. {error}"));
                self.retry = true;
            }
        }
    }

    fn poll_discovery(&mut self) -> bool {
        let Some(discovery) = &self.discovery else {
            return false;
        };
        let mut peers = discovery.devices();
        peers.sort_by(|left, right| (&left.name, &left.id).cmp(&(&right.name, &right.id)));
        let events = discovery.poll();
        let mut changed = peers.len() != self.peers.len()
            || peers
                .iter()
                .zip(&self.peers)
                .any(|(left, right)| left.id != right.id || left.name != right.name);
        if changed {
            if let Field::Peer(index) = self.focus {
                self.focus = self
                    .peers
                    .get(index)
                    .and_then(|peer| peers.iter().position(|candidate| candidate.id == peer.id))
                    .map_or(Field::Direction, Field::Peer);
            }
            self.peers = peers;
        }
        for event in events {
            match event {
                Event::Incoming(offer) => {
                    if self.live.is_some() || self.pending.is_some() {
                        if !self
                            .pending
                            .as_ref()
                            .is_some_and(|pending| pending.id == offer.id)
                        {
                            if let Some(discovery) = &self.discovery {
                                let _ = discovery.decline(&offer.id);
                            }
                        }
                        continue;
                    }
                    self.overlay = None;
                    self.return_from_help = None;
                    self.pending = Some(Pending {
                        id: offer.id,
                        device: offer.device,
                        direction: OfferDirection::Incoming,
                    });
                    self.approved = false;
                    self.notice = None;
                    self.focus(Field::Decline);
                }
                Event::Connected { id, device, config } if self.awaiting(&id) && self.approved => {
                    self.pending = None;
                    self.approved = false;
                    if let Err((field, reason)) = self.start(config, &device) {
                        self.connection_failed(device, reason);
                        self.focus(field);
                    }
                }
                Event::Declined { id, device } if self.awaiting(&id) => {
                    self.connection_failed(device, "Connection request declined.".into());
                }
                Event::Expired { id, device } if self.awaiting(&id) => {
                    self.connection_failed(device, "Connection request expired.".into());
                }
                Event::Failed {
                    id,
                    device,
                    message,
                } if self.awaiting(&id) => {
                    self.connection_failed(device, message);
                }
                _ => continue,
            }
            changed = true;
        }
        changed
    }

    fn awaiting(&self, id: &str) -> bool {
        self.pending
            .as_ref()
            .is_some_and(|pending| pending.id == id)
    }

    fn connection_failed(&mut self, peer: Peer, message: String) {
        self.pending = None;
        self.approved = false;
        self.retry_peer = Some(peer);
        self.retry = true;
        if matches!(self.focus, Field::Accept | Field::Decline | Field::Cancel) {
            self.focus(Field::Retry);
        }
        self.notice = Some(Notice::Error(message));
    }

    pub fn retry_label(&self) -> &'static str {
        match &self.retry_peer {
            Some(peer) if self.peers.iter().any(|nearby| nearby.id == peer.id) => {
                "Retry connection"
            }
            Some(_) => "Choose a device",
            None => "Retry discovery",
        }
    }

    fn offer(&mut self, peer: Peer) {
        if let Err((field, reason)) = self.route() {
            self.focus(field);
            self.notice = Some(Notice::Error(reason));
            return;
        }
        let Some(discovery) = &self.discovery else {
            return;
        };
        match discovery.offer(&peer.id) {
            Ok(id) => {
                self.pending = Some(Pending {
                    id,
                    device: peer,
                    direction: OfferDirection::Outgoing,
                });
                self.approved = true;
                self.notice = None;
                self.focus(Field::Cancel);
            }
            Err(error) => self.connection_failed(
                peer,
                format!("Could not send the connection request. {error}"),
            ),
        }
    }

    fn respond(&mut self, field: Field) {
        if field == Field::Accept {
            if let Err((field, reason)) = self.route() {
                self.focus(field);
                self.notice = Some(Notice::Error(reason));
                return;
            }
        }
        let (Some(discovery), Some(pending)) = (&self.discovery, &self.pending) else {
            return;
        };
        let result = match field {
            Field::Accept => discovery.accept(&pending.id),
            Field::Decline => discovery.decline(&pending.id),
            Field::Cancel => discovery.cancel(&pending.id),
            _ => unreachable!(),
        };
        if let Err(error) = result {
            self.notice = Some(Notice::Error(format!(
                "Could not update the connection request. {error}"
            )));
            return;
        }
        if field == Field::Accept {
            self.approved = true;
            self.notice = Some(Notice::Info("Accepted. Connecting…"));
            self.focus(Field::Cancel);
            return;
        }
        let pending = self.pending.take().unwrap();
        self.approved = false;
        if field == Field::Cancel {
            self.retry = true;
            self.retry_peer = Some(pending.device);
            self.notice = Some(Notice::Info("Connection request canceled."));
            self.focus(Field::Retry);
        } else {
            self.notice = Some(Notice::Info("Connection request declined."));
            self.focus(self.fields()[0]);
        }
    }

    fn refresh(&mut self) {
        if self.scanning() {
            return;
        }
        self.scan_error = None;
        match thread::Builder::new()
            .name("vow-devices".into())
            .spawn(audio::discover)
        {
            Ok(thread) => self.scan = Some(thread),
            Err(error) => {
                self.scan_error = Some(format!("Could not start sound device discovery ({error})"))
            }
        }
    }

    pub fn focus(&mut self, field: Field) {
        self.focus = field;
        self.body_scroll.follow = true;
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

    fn open(&mut self, overlay: Overlay) {
        self.overlay = Some(overlay);
        self.overlay_scroll.reset();
    }

    pub fn close_overlay(&mut self) {
        self.overlay = if matches!(self.overlay, Some(Overlay::Help)) {
            self.return_from_help.take()
        } else {
            None
        };
        self.overlay_scroll.reset();
    }

    pub fn help(&mut self) {
        if matches!(self.overlay, Some(Overlay::Edit(_) | Overlay::Picker(_))) {
            self.return_from_help = self.overlay.take();
        }
        self.open(Overlay::Help);
    }

    pub fn activate(&mut self, field: Field) {
        if !self.fields().contains(&field) {
            return;
        }
        self.focus(field);
        match field {
            Field::Direction | Field::Capture | Field::Output | Field::Jitter => {
                if let Some(picker) = self.picker(field) {
                    self.open(Overlay::Picker(picker));
                }
            }
            Field::Port => self.open(Overlay::Edit(Editor::new(
                field,
                &self.audio_port.to_string(),
            ))),
            Field::Headphones => {
                self.headphones = !self.headphones;
                self.notice = None;
            }
            Field::Refresh => {
                self.notice = None;
                self.refresh();
            }
            Field::Peer(index) => self.offer(self.peers[index].clone()),
            Field::Retry => {
                if let Some(peer) = self.retry_peer.clone() {
                    if self.peers.iter().any(|nearby| nearby.id == peer.id) {
                        self.offer(peer);
                    } else {
                        self.retry = false;
                        self.retry_peer = None;
                        self.focus(self.fields()[0]);
                        self.notice =
                            Some(Notice::Info("Select the device when it appears nearby."));
                    }
                } else {
                    self.start_discovery();
                }
            }
            Field::Accept | Field::Decline | Field::Cancel => self.respond(field),
            Field::Disconnect => self.disconnect(),
        }
    }

    fn picker(&mut self, field: Field) -> Option<Picker> {
        let (title, choices, current) = match field {
            Field::Direction => (
                "Audio direction",
                [
                    (
                        Direction::Send,
                        "Send a desktop mix or audio input to the peer",
                    ),
                    (
                        Direction::Receive,
                        "Play the peer’s audio through a local output",
                    ),
                    (
                        Direction::Duplex,
                        "Use an audio input and output with headphones",
                    ),
                ]
                .into_iter()
                .map(|(direction, detail)| {
                    choice(Value::Direction(direction), direction.title(), detail)
                })
                .collect(),
                Some(Value::Direction(self.direction)),
            ),
            Field::Capture => (
                "Capture source",
                self.devices
                    .captures
                    .iter()
                    .filter(|d| self.direction != Direction::Duplex || d.kind == DeviceKind::Input)
                    .map(|d| choice(Value::Capture(d.name.clone()), d.title(), &d.name))
                    .collect(),
                self.capture.clone().map(Value::Capture),
            ),
            Field::Output => (
                "Playback output",
                self.devices
                    .outputs
                    .iter()
                    .map(|d| choice(Value::Output(d.name.clone()), d.title(), &d.name))
                    .collect(),
                self.output.clone().map(Value::Output),
            ),
            Field::Jitter => (
                "Receive buffer target",
                (1..=8)
                    .into_iter()
                    .map(|packets| choice(Value::Jitter(packets), jitter_label(packets), ""))
                    .collect(),
                Some(Value::Jitter(self.jitter)),
            ),
            _ => return None,
        };
        let choices: Vec<Choice> = choices;
        if choices.is_empty() {
            if !self.scanning() && self.scan_error.is_none() {
                self.notice = Some(Notice::Error(
                    "No eligible devices found. Check your audio server and rescan.".into(),
                ));
            }
            return None;
        }
        let original = choices
            .iter()
            .position(|c| Some(&c.value) == current.as_ref());
        Some(Picker {
            title,
            index: original.unwrap_or(0),
            original,
            choices,
        })
    }

    pub fn choose(&mut self, index: usize) {
        let Some(Overlay::Picker(picker)) = self.overlay.take() else {
            return;
        };
        let Some(choice) = picker.choices.into_iter().nth(index) else {
            return;
        };
        match choice.value {
            Value::Direction(direction) => {
                if direction == Direction::Duplex
                    && !self.capture().is_some_and(|d| d.kind == DeviceKind::Input)
                {
                    self.capture = None;
                }
                if direction == Direction::Send && self.capture.is_none() {
                    self.capture = self
                        .devices
                        .captures
                        .iter()
                        .find(|d| d.kind == DeviceKind::Monitor && d.is_default)
                        .map(|d| d.name.clone());
                }
                self.direction = direction;
                self.headphones = false;
            }
            Value::Capture(source) => {
                self.capture = Some(source);
                self.headphones = false;
            }
            Value::Output(output) => {
                self.output = Some(output);
                self.headphones = false;
            }
            Value::Jitter(jitter) => self.jitter = jitter,
        }
        self.notice = None;
    }

    pub fn paste(&mut self, text: String) {
        if let Some(Overlay::Edit(editor)) = &mut self.overlay {
            editor.insert(text.trim());
            self.overlay_scroll.follow = true;
        }
    }

    pub fn place_cursor(&mut self, index: usize) {
        if let Some(Overlay::Edit(editor)) = &mut self.overlay {
            editor.cursor = index.min(editor.text.len());
            editor.replace = false;
            self.overlay_scroll.follow = true;
        }
    }

    pub fn save_edit(&mut self) {
        let Some(Overlay::Edit(editor)) = &mut self.overlay else {
            return;
        };
        let Ok(port) = editor.text.parse::<u16>() else {
            editor.error = Some("Enter a port from 1 to 65535.");
            return;
        };
        if port == 0 {
            editor.error = Some("Enter a port from 1 to 65535.");
            return;
        }
        if let Some(discovery) = &self.discovery {
            if let Err(error) = discovery.set_audio_port(port) {
                self.notice = Some(Notice::Error(format!(
                    "Could not update the local audio listen port. {error}"
                )));
                self.close_overlay();
                return;
            }
        }
        self.audio_port = port;
        self.close_overlay();
        self.notice = None;
    }

    pub fn key(&mut self, key: KeyEvent) {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            self.quit = true;
            return;
        }
        if key.code == KeyCode::F(1) {
            if matches!(self.overlay, Some(Overlay::Help)) {
                self.close_overlay();
            } else {
                self.help();
            }
            return;
        }
        if let Some(overlay) = &mut self.overlay {
            if key.code == KeyCode::Esc {
                self.close_overlay();
                return;
            }
            match overlay {
                Overlay::Edit(editor) if key.code != KeyCode::Enter => match key.code {
                    KeyCode::PageUp => self.overlay_scroll.shift(-8),
                    KeyCode::PageDown => self.overlay_scroll.shift(8),
                    _ => {
                        editor.key(key);
                        self.overlay_scroll.follow = true;
                    }
                },
                Overlay::Edit(_) => self.save_edit(),
                Overlay::Help => match key.code {
                    KeyCode::Enter | KeyCode::Char('?') | KeyCode::Char('q') => {
                        self.close_overlay()
                    }
                    KeyCode::Up => self.overlay_scroll.shift(-1),
                    KeyCode::Down => self.overlay_scroll.shift(1),
                    KeyCode::PageUp => self.overlay_scroll.shift(-8),
                    KeyCode::PageDown => self.overlay_scroll.shift(8),
                    _ => {}
                },
                Overlay::Picker(picker) => {
                    if matches!(key.code, KeyCode::Enter | KeyCode::Char(' ')) {
                        let index = picker.index;
                        self.choose(index);
                    } else {
                        picker.index = match key.code {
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
            KeyCode::Char('?') => self.help(),
            KeyCode::Char('d') if self.live.is_some() => self.disconnect(),
            KeyCode::Esc if self.fields().contains(&Field::Cancel) => self.activate(Field::Cancel),
            KeyCode::Tab | KeyCode::Down => self.move_focus(1),
            KeyCode::BackTab | KeyCode::Up => self.move_focus(-1),
            KeyCode::PageUp => self.body_scroll.shift(-8),
            KeyCode::PageDown => self.body_scroll.shift(8),
            KeyCode::Enter | KeyCode::Char(' ') => self.activate(self.focus),
            _ => {}
        }
    }

    fn route(&self) -> Result<Route, (Field, String)> {
        let failure = |field, reason: &str| (field, reason.to_owned());
        if self.scanning() {
            return Err(failure(
                Field::Refresh,
                "Sound device discovery is still running.",
            ));
        }
        if let Some(error) = &self.scan_error {
            return Err((Field::Refresh, error.clone()));
        }
        let capture = if self.direction.capture() {
            let device = self
                .capture()
                .ok_or_else(|| failure(Field::Capture, "Select a capture source."))?;
            if self.direction == Direction::Duplex && device.kind != DeviceKind::Input {
                return Err(failure(
                    Field::Capture,
                    "Duplex requires an audio input such as a microphone.",
                ));
            }
            Some(device.clone())
        } else {
            None
        };
        let playback = if self.direction.playback() {
            Some(
                self.output()
                    .ok_or_else(|| failure(Field::Output, "Select a playback output."))?
                    .clone(),
            )
        } else {
            None
        };
        if self.direction == Direction::Duplex && !self.headphones {
            return Err(failure(
                Field::Headphones,
                "Confirm headphones before starting duplex.",
            ));
        }
        Ok(Route { capture, playback })
    }

    fn start(&mut self, mut config: Config, peer: &Peer) -> Result<(), (Field, String)> {
        let route = self.route()?;
        config.jitter_packets = self.jitter;
        let session = Session::start(config).map(Arc::new).map_err(|error| {
            let field = if matches!(
                error.kind(),
                io::ErrorKind::AddrInUse
                    | io::ErrorKind::AddrNotAvailable
                    | io::ErrorKind::PermissionDenied
            ) {
                Field::Port
            } else {
                Field::Retry
            };
            (
                field,
                format!("Could not start the UDP session ({})", error.kind()),
            )
        })?;
        let capture_title = route.capture.as_ref().map(Device::title);
        let output_title = route.playback.as_ref().map(Device::title);
        let worker = Worker::start(Arc::clone(&session), route).map_err(|error| {
            (
                Field::Retry,
                format!("Could not start audio processing ({})", error.kind()),
            )
        })?;
        let stats = session.stats();
        self.live = Some(Live {
            worker,
            session,
            peer_name: peer.name.clone(),
            peer: peer.clone(),
            capture: capture_title,
            output: output_title,
            stats,
            connection_deadline: Instant::now() + AUDIO_START_TIMEOUT,
            first_audio_deadline: None,
            phase: Phase::Waiting,
            dropped_frames: 0,
        });
        self.headphones = false;
        self.retry = false;
        self.retry_peer = None;
        self.notice = None;
        self.focus = Field::Disconnect;
        self.body_scroll.reset();
        Ok(())
    }

    fn disconnect(&mut self) {
        self.close_overlay();
        self.live = None;
        self.focus = self.fields()[0];
        self.body_scroll.reset();
        self.notice = Some(Notice::Info("Disconnected. Local audio streams closed."));
    }
}

fn choice(value: Value, label: impl Into<String>, detail: impl Into<String>) -> Choice {
    Choice {
        value,
        label: label.into(),
        detail: detail.into(),
    }
}

pub fn jitter_label(packets: usize) -> String {
    let ms = packets as f64 * PACKET_FRAMES as f64 * 1_000.0 / f64::from(SAMPLE_RATE);
    format!("{packets} packets · {ms} ms")
}

fn stats_changed(old: &Stats, new: &Stats) -> bool {
    old.peer != new.peer
        || old.sent_packets != new.sent_packets
        || old.received_packets != new.received_packets
        || old.lost_packets != new.lost_packets
        || old.late_packets != new.late_packets
        || old.playback_underruns != new.playback_underruns
        || old.queued_frames != new.queued_frames
        || old.rtt_ms != new.rtt_ms
}
