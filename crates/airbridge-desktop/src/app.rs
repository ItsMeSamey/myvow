use std::{
    io,
    net::UdpSocket,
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
    Paused,
}

impl Direction {
    pub fn title(self) -> &'static str {
        match self {
            Self::Send => "Send",
            Self::Receive => "Receive",
            Self::Duplex => "Duplex",
            Self::Paused => "Paused",
        }
    }

    pub fn capture(self) -> bool {
        matches!(self, Self::Send | Self::Duplex)
    }
    pub fn playback(self) -> bool {
        matches!(self, Self::Receive | Self::Duplex)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Field {
    Peer(usize),
    Connect,
    Accept,
    Decline,
    Cancel,
    Retry,
    Direction,
    Capture,
    Output,
    Jitter,
    Headphones,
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
}

pub enum Notice {
    Info(&'static str),
    Error(String),
}

pub struct Live {
    worker: Option<Worker>,
    route: Route,
    session: Arc<Session>,
    pub peer_name: String,
    peer: Peer,
    pub stats: Stats,
    connection_deadline: Instant,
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
}

pub struct App {
    pub direction: Direction,
    pub peers: Vec<Peer>,
    pub pending: Option<Pending>,
    pub retry: bool,
    pub discovery_error: Option<String>,
    discovery: Option<Discovery>,
    selected_peer_id: Option<String>,
    approved: bool,
    capture: Option<String>,
    duplex_capture: Option<String>,
    output: Option<String>,
    pub jitter: usize,
    pub headphones: bool,
    pub focus: Field,
    pub overlay: Option<Overlay>,
    help_return: Option<Overlay>,
    pub body_scroll: Scroll,
    pub overlay_scroll: Scroll,
    pub live: Option<Live>,
    pub notice: Option<Notice>,
    pub scan_error: Option<String>,
    pub devices: Devices,
    scan: Option<JoinHandle<io::Result<Devices>>>,
    pub quit: bool,
}

impl Default for App {
    fn default() -> Self {
        Self {
            direction: Direction::Send,
            peers: Vec::new(),
            pending: None,
            retry: false,
            discovery_error: None,
            discovery: None,
            selected_peer_id: None,
            approved: false,
            capture: None,
            duplex_capture: None,
            output: None,
            jitter: audio::TARGET_PACKETS,
            headphones: false,
            focus: Field::Direction,
            overlay: None,
            help_return: None,
            body_scroll: Scroll::default(),
            overlay_scroll: Scroll::default(),
            live: None,
            notice: None,
            scan_error: None,
            devices: Devices::default(),
            scan: None,
            quit: false,
        }
    }
}

impl App {
    pub fn new() -> Self {
        let mut app = Self::default();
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
            .find(|d| self.selected_capture().as_ref() == Some(&d.name))
    }

    fn selected_capture(&self) -> &Option<String> {
        if self.direction == Direction::Duplex {
            &self.duplex_capture
        } else {
            &self.capture
        }
    }

    pub fn output(&self) -> Option<&Device> {
        self.devices
            .outputs
            .iter()
            .find(|d| self.output.as_ref() == Some(&d.name))
    }

    pub fn fields(&self) -> Vec<Field> {
        let mut fields = if self.live.is_some() {
            vec![Field::Disconnect]
        } else {
            match &self.pending {
                Some(pending) if self.approved || pending.direction == OfferDirection::Outgoing => {
                    vec![Field::Cancel]
                }
                Some(_) => vec![Field::Decline, Field::Accept],
                None => {
                    let mut fields: Vec<_> = (0..self.peers.len()).map(Field::Peer).collect();
                    if self.selected_peer().is_some() {
                        fields.push(Field::Connect);
                    } else if self.retry && self.discovery.is_none() {
                        fields.push(Field::Retry);
                    }
                    fields
                }
            }
        };
        fields.push(Field::Direction);
        if self.direction.capture() {
            fields.push(Field::Capture);
        }
        if self.direction.playback() {
            fields.push(Field::Output);
            if self.live.is_none() {
                fields.push(Field::Jitter);
            }
        }
        if self.direction == Direction::Duplex {
            fields.push(Field::Headphones);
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
                    if self.capture.is_none() {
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
                    self.apply_audio_route();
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
            let audio_error = live.worker.as_mut().and_then(Worker::finished_error);
            if let Some(error) = audio_error {
                live.worker = None;
                self.notice = Some(Notice::Error(error));
                changed = true;
            }
            let phase = live.worker.as_ref().map_or(Phase::Paused, Worker::phase);
            let dropped_frames = live.worker.as_ref().map_or(0, Worker::dropped_frames);
            changed |= stats_changed(&live.stats, &stats)
                || live.phase != phase
                || live.dropped_frames != dropped_frames;
            let failure = if stats.peer.is_none() && live.stats.peer.is_some() {
                Some("Peer disconnected.".to_owned())
            } else if stats.peer.is_none() && now >= live.connection_deadline {
                Some("Connection timed out.".to_owned())
            } else {
                None
            };
            live.stats = stats;
            live.phase = phase;
            live.dropped_frames = dropped_frames;
            if let Some(message) = failure {
                let peer = live.peer.clone();
                self.disconnect();
                self.connection_failed(peer, message);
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
            audio_port: DEFAULT_AUDIO_PORT,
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

    pub fn selected_peer(&self) -> Option<&Peer> {
        let id = self.selected_peer_id.as_deref()?;
        self.peers.iter().find(|peer| peer.id == id)
    }

    fn update_peers(&mut self, mut peers: Vec<Peer>) -> bool {
        peers.sort_by(|left, right| (&left.name, &left.id).cmp(&(&right.name, &right.id)));
        if self.peers == peers {
            return false;
        }
        if let Field::Peer(index) = self.focus {
            self.focus = self
                .peers
                .get(index)
                .and_then(|peer| peers.iter().position(|candidate| candidate.id == peer.id))
                .map_or(Field::Direction, Field::Peer);
        }
        self.peers = peers;
        if self.selected_peer().is_none() {
            self.selected_peer_id = None;
            if self.focus == Field::Connect {
                self.focus(self.fields()[0]);
            }
        }
        true
    }

    fn poll_discovery(&mut self) -> bool {
        let Some(discovery) = &self.discovery else {
            return false;
        };
        let peers = discovery.devices();
        let events = discovery.poll();
        let mut changed = self.update_peers(peers);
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
                    self.help_return = None;
                    self.pending = Some(Pending {
                        id: offer.id,
                        device: offer.device,
                        direction: OfferDirection::Incoming,
                    });
                    self.approved = false;
                    self.notice = None;
                    self.focus(Field::Decline);
                }
                Event::Connected {
                    id,
                    device,
                    config,
                    socket,
                } if self.awaiting(&id) && self.approved => {
                    self.pending = None;
                    self.approved = false;
                    if let Err(error) = self.start(config, socket, &device) {
                        self.connection_failed(
                            device,
                            format!("Could not start UDP session: {error}"),
                        );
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
        self.retry = true;
        if self.peers.iter().any(|nearby| nearby.id == peer.id) {
            self.selected_peer_id = Some(peer.id);
        }
        let focus = if self.selected_peer().is_some() {
            Field::Connect
        } else {
            self.fields()[0]
        };
        self.focus(focus);
        self.notice = Some(Notice::Error(message));
    }

    fn offer(&mut self, peer: Peer) {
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
            self.notice = None;
            self.focus(Field::Cancel);
            return;
        }
        self.pending = None;
        self.approved = false;
        if field == Field::Cancel {
            self.notice = Some(Notice::Info("Connection request canceled."));
            if self.selected_peer().is_some() {
                self.focus(Field::Connect);
            } else {
                self.focus(self.fields()[0]);
            }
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
            self.help_return.take()
        } else {
            None
        };
        self.overlay_scroll.reset();
    }

    pub fn help(&mut self) {
        if matches!(self.overlay, Some(Overlay::Help)) {
            self.close_overlay();
        } else {
            self.help_return = self.overlay.take();
            self.open(Overlay::Help);
        }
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
            Field::Headphones => {
                self.headphones = !self.headphones;
                self.apply_audio_route();
            }
            Field::Refresh => {
                self.notice = None;
                self.refresh();
            }
            Field::Peer(index) => {
                self.selected_peer_id = Some(self.peers[index].id.clone());
                self.notice = None;
                self.focus(Field::Connect);
            }
            Field::Connect => {
                if let Some(peer) = self.selected_peer().cloned() {
                    self.offer(peer);
                }
            }
            Field::Retry => self.start_discovery(),
            Field::Accept | Field::Decline | Field::Cancel => self.respond(field),
            Field::Disconnect => self.disconnect(),
        }
    }

    fn picker(&mut self, field: Field) -> Option<Picker> {
        let (title, choices, current) = match field {
            Field::Direction => (
                "Audio direction",
                [
                    Direction::Send,
                    Direction::Receive,
                    Direction::Duplex,
                    Direction::Paused,
                ]
                .into_iter()
                .map(|direction| choice(Value::Direction(direction), direction.title(), ""))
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
                self.selected_capture().clone().map(Value::Capture),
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
                self.notice = Some(Notice::Error("No eligible sound devices.".into()));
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
        if !matches!(self.overlay, Some(Overlay::Picker(_))) {
            return;
        }
        let Some(Overlay::Picker(picker)) = self.overlay.take() else {
            return;
        };
        let Some(choice) = picker.choices.into_iter().nth(index) else {
            return;
        };
        match choice.value {
            Value::Direction(direction) => {
                if self.direction != direction {
                    self.headphones = false;
                }
                self.direction = direction;
            }
            Value::Capture(source) => {
                if self.direction == Direction::Duplex {
                    if self.duplex_capture.as_ref() != Some(&source) {
                        self.headphones = false;
                    }
                    self.duplex_capture = Some(source);
                } else {
                    self.capture = Some(source);
                }
            }
            Value::Output(output) => {
                if self.output.as_ref() != Some(&output) {
                    self.headphones = false;
                }
                self.output = Some(output);
            }
            Value::Jitter(jitter) => self.jitter = jitter,
        }
        self.notice = None;
        self.apply_audio_route();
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

    fn route(&self) -> Result<Route, &'static str> {
        let capture = if self.direction.capture() {
            let device = self.capture().ok_or("Select a capture source.")?;
            if self.direction == Direction::Duplex && device.kind != DeviceKind::Input {
                return Err("Duplex requires an input source.");
            }
            Some(device.clone())
        } else {
            None
        };
        let playback = if self.direction.playback() {
            Some(self.output().ok_or("Select a playback output.")?.clone())
        } else {
            None
        };
        if self.direction == Direction::Duplex && !self.headphones {
            return Err("Confirm headphones for duplex.");
        }
        Ok(Route { capture, playback })
    }

    fn apply_audio_route(&mut self) {
        if self.live.is_none() {
            return;
        }
        let route = self.route();
        let live = self.live.as_mut().unwrap();
        let route = match route {
            Ok(route) => {
                self.notice = None;
                route
            }
            Err(reason) => {
                self.notice = Some(Notice::Error(reason.into()));
                Route::default()
            }
        };
        if live.worker.is_some() && live.route == route {
            return;
        }
        // Close both old streams before opening either new one. In particular,
        // an output must never overlap capture from a desktop monitor.
        live.worker = None;
        live.route = route;
        live.phase = Phase::Waiting;
        match Worker::start(Arc::clone(&live.session), live.route.clone()) {
            Ok(worker) => live.worker = Some(worker),
            Err(error) => {
                self.notice = Some(Notice::Error(format!("Could not start audio: {error}")))
            }
        }
    }

    fn start(&mut self, mut config: Config, socket: UdpSocket, peer: &Peer) -> io::Result<()> {
        config.jitter_packets = self.jitter;
        let session = Arc::new(Session::start_with_socket(config, socket)?);
        self.overlay = None;
        self.help_return = None;
        let stats = session.stats();
        self.live = Some(Live {
            worker: None,
            route: Route::default(),
            session,
            peer_name: peer.name.clone(),
            peer: peer.clone(),
            stats,
            connection_deadline: Instant::now() + AUDIO_START_TIMEOUT,
            phase: Phase::Waiting,
            dropped_frames: 0,
        });
        self.retry = false;
        self.focus = Field::Disconnect;
        self.body_scroll.reset();
        self.apply_audio_route();
        Ok(())
    }

    fn disconnect(&mut self) {
        self.overlay = None;
        self.help_return = None;
        self.live = None;
        self.headphones = false;
        self.focus = self.fields()[0];
        self.body_scroll.reset();
        self.notice = Some(Notice::Info("Disconnected."));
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

#[cfg(test)]
mod tests {
    use super::*;
    use airbridge_core::{Mode, PairingKey};
    use std::net::SocketAddr;

    const LOOPBACK: SocketAddr =
        SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 0);

    fn start_host(app: &mut App, key: PairingKey) -> SocketAddr {
        let socket = UdpSocket::bind(LOOPBACK).unwrap();
        let bind = socket.local_addr().unwrap();
        app.start(
            Config {
                bind,
                mode: Mode::Host,
                key,
                jitter_packets: 1,
            },
            socket,
            &Peer {
                id: "test".into(),
                name: "Loopback".into(),
            },
        )
        .unwrap();
        bind
    }

    #[test]
    fn selecting_a_peer_focuses_connect_and_tracks_its_id() {
        let mut app = App::default();
        let mut target = Peer {
            id: "target".into(),
            name: "Alpha".into(),
        };
        let other = Peer {
            id: "other".into(),
            name: "Beta".into(),
        };
        app.update_peers(vec![target.clone(), other.clone()]);
        app.focus(Field::Peer(0));
        app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.focus == Field::Connect);
        assert_eq!(app.selected_peer(), Some(&target));
        assert!(app.pending.is_none());

        target.name = "Zulu".into();
        app.update_peers(vec![target.clone(), other.clone()]);
        assert_eq!(app.peers[0], other);
        assert_eq!(app.selected_peer(), Some(&target));
        assert!(app.focus == Field::Connect);

        let replacement = Peer {
            id: "replacement".into(),
            name: target.name,
        };
        app.update_peers(vec![other, replacement]);
        assert!(app.selected_peer().is_none());
        assert!(!app.fields().contains(&Field::Connect));
        app.activate(Field::Connect);
        assert!(app.pending.is_none());
    }

    #[test]
    fn handshake_timeout_applies_with_audio_paused() {
        let mut app = App {
            direction: Direction::Paused,
            ..App::default()
        };
        start_host(&mut app, PairingKey::generate().unwrap());
        app.live.as_mut().unwrap().connection_deadline = Instant::now();
        app.tick();
        assert!(app.live.is_none());
        assert!(app.retry);
    }

    #[test]
    #[ignore = "requires an isolated Pulse server with a default null sink and null source"]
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
        let mut app = App {
            duplex_capture: Some(input.name.clone()),
            capture: Some(capture.name.clone()),
            output: Some(output.name.clone()),
            devices,
            direction: Direction::Paused,
            ..App::default()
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
            jitter_packets: 1,
        })
        .unwrap();
        let session = Arc::clone(&app.live.as_ref().unwrap().session);
        let wait = |app: &mut App, phase| {
            let end = Instant::now() + Duration::from_secs(4);
            loop {
                app.tick();
                let live = app.live.as_ref().unwrap();
                assert!(Arc::ptr_eq(&live.session, &session));
                if live.phase() == phase {
                    assert_eq!(live.stats.peer, Some(join.local_addr()));
                    break;
                }
                assert!(Instant::now() < end, "audio phase timed out");
                thread::sleep(Duration::from_millis(10));
            }
        };
        wait(&mut app, Phase::Paused);

        let select_direction = |app: &mut App, index| {
            app.activate(Field::Direction);
            app.choose(index);
        };
        select_direction(&mut app, 0); // Send
        wait(&mut app, Phase::Running);
        let end = Instant::now() + Duration::from_secs(3);
        while join.stats().received_packets == 0 {
            assert!(Instant::now() < end, "no Pulse capture packets received");
            thread::sleep(Duration::from_millis(10));
        }

        select_direction(&mut app, 2); // Duplex
        wait(&mut app, Phase::Paused);
        app.activate(Field::Headphones);
        wait(&mut app, Phase::Running);
        app.activate(Field::Headphones);
        wait(&mut app, Phase::Paused);

        select_direction(&mut app, 3); // Pause
        wait(&mut app, Phase::Paused);
        select_direction(&mut app, 1); // Resume receive
        wait(&mut app, Phase::Running);
        assert_eq!(session.local_addr(), bind);
        // A silent peer can remain connected beyond the original receive timeout.
        let end = Instant::now() + AUDIO_START_TIMEOUT + Duration::from_millis(100);
        while Instant::now() < end {
            wait(&mut app, Phase::Running);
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
