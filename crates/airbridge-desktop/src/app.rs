use std::{
    io,
    net::{IpAddr, SocketAddr},
    sync::Arc,
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use airbridge_core::{Config, Mode, PairingKey, Session, Stats, PACKET_FRAMES, SAMPLE_RATE};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use zeroize::{Zeroize, Zeroizing};

use crate::audio::{self, Device, DeviceKind, Devices, Phase, Route, Worker};

const HOST_BIND: &str = "0.0.0.0:49760";
const KEY_LENGTH: usize = 64;
const REVEAL_TIME: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Host,
    Join,
}

impl Role {
    pub fn title(self) -> &'static str {
        match self {
            Self::Host => "Host",
            Self::Join => "Join",
        }
    }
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
    Role,
    Direction,
    Bind,
    Remote,
    Key,
    Capture,
    Output,
    Jitter,
    Headphones,
    Refresh,
    Start,
    Reveal,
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
    Role(Role),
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
    Reveal(Instant),
    Picker(Picker),
    Edit(Editor),
}

pub struct Editor {
    pub field: Field,
    pub text: Zeroizing<String>,
    pub cursor: usize,
    pub replace: bool,
    pub error: Option<&'static str>,
}

impl Editor {
    fn new(field: Field, text: &str) -> Self {
        Self {
            field,
            text: Zeroizing::new(text.to_owned()),
            cursor: text.len(),
            replace: true,
            error: None,
        }
    }

    pub fn title(&self) -> &'static str {
        match self.field {
            Field::Bind => "Local bind address",
            Field::Remote => "Host address",
            Field::Key => "Pairing key",
            _ => unreachable!(),
        }
    }

    fn insert(&mut self, input: &str) {
        let valid = |c: char| {
            if self.field == Field::Key {
                c.is_ascii_hexdigit()
            } else {
                c.is_ascii_alphanumeric() || "[]:.%_-".contains(c)
            }
        };
        if input.is_empty() {
            return;
        }
        if !input.chars().all(valid) {
            self.error = Some(if self.field == Field::Key {
                "Use hexadecimal characters only (0–9 and A–F)."
            } else {
                "Use an IP address and port. Enclose IPv6 addresses in brackets."
            });
            return;
        }
        let limit = if self.field == Field::Key {
            KEY_LENGTH
        } else {
            96
        };
        let at_capacity = if self.replace {
            input.len()
        } else {
            self.text.len() + input.len()
        } > limit;
        if at_capacity {
            self.error = Some(if self.field == Field::Key {
                "Pairing keys are 64 characters long."
            } else {
                "Use up to 96 characters for the address and port."
            });
            return;
        }
        if self.replace {
            self.clear();
        }
        let input = Zeroizing::new(input.to_ascii_lowercase());
        self.text.insert_str(self.cursor, &input);
        self.cursor += input.len();
        self.error = None;
    }

    fn clear(&mut self) {
        self.text.zeroize();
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
                bytes.zeroize();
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
    host_key: Option<Zeroizing<String>>,
    pub local: SocketAddr,
    pub lan: Vec<SocketAddr>,
    pub capture: Option<String>,
    pub output: Option<String>,
    pub stats: Stats,
    received_at_pairing: u64,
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
        self.output.is_some()
            && self.phase() == Phase::Running
            && self.stats.received_packets == self.received_at_pairing
    }

    pub fn key(&self) -> Option<&str> {
        self.host_key.as_deref().map(String::as_str)
    }
}

pub struct App {
    pub role: Role,
    pub direction: Direction,
    host_bind: String,
    join_bind: String,
    pub remote: String,
    join_key: Zeroizing<String>,
    capture: Option<String>,
    output: Option<String>,
    pub jitter: usize,
    pub headphones: bool,
    pub focus: Field,
    pub overlay: Option<Overlay>,
    return_from_help: Option<Overlay>,
    pub reveal_seconds: u64,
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
            role: Role::Host,
            direction: Direction::Send,
            host_bind: HOST_BIND.into(),
            join_bind: String::new(),
            remote: String::new(),
            join_key: Zeroizing::default(),
            capture: None,
            output: None,
            jitter: audio::TARGET_PACKETS,
            headphones: false,
            focus: Field::Role,
            overlay: None,
            return_from_help: None,
            reveal_seconds: 0,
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
        app
    }

    pub fn scanning(&self) -> bool {
        self.scan.is_some()
    }

    pub fn bind_text(&self) -> &str {
        match self.role {
            Role::Host => &self.host_bind,
            Role::Join => &self.join_bind,
        }
    }

    pub fn key_len(&self) -> usize {
        self.join_key.len()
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
        if let Some(live) = &self.live {
            return if live.host_key.is_some() {
                vec![Field::Reveal, Field::Disconnect]
            } else {
                vec![Field::Disconnect]
            };
        }
        let mut fields = vec![Field::Role, Field::Direction];
        if self.role == Role::Join {
            fields.extend([Field::Remote, Field::Key]);
        }
        if self.direction.capture() {
            fields.push(Field::Capture);
        }
        if self.direction.playback() {
            fields.extend([Field::Output, Field::Jitter]);
        }
        if self.direction == Direction::Duplex {
            fields.push(Field::Headphones);
        }
        fields.extend([Field::Bind, Field::Start, Field::Refresh]);
        fields
    }

    pub fn tick_interval(&self) -> Option<Duration> {
        if self.scanning() {
            Some(Duration::from_millis(80))
        } else if self.live.is_some() {
            Some(Duration::from_millis(150))
        } else {
            None
        }
    }

    pub fn tick(&mut self, now: Instant) -> bool {
        let mut changed = false;
        if let Some(Overlay::Reveal(end)) = self.overlay {
            let seconds = end
                .saturating_duration_since(now)
                .as_millis()
                .div_ceil(1_000) as u64;
            if seconds == 0 {
                self.close_overlay();
            }
            changed = self.reveal_seconds != seconds;
            self.reveal_seconds = seconds;
        }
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
            let phase = live.worker.phase();
            let dropped_frames = live.worker.dropped_frames();
            changed |= stats_changed(&live.stats, &stats)
                || live.phase != phase
                || live.dropped_frames != dropped_frames;
            if stats.peer.is_none() {
                live.received_at_pairing = stats.received_packets;
            }
            live.stats = stats;
            live.phase = phase;
            live.dropped_frames = dropped_frames;
            if let Some(error) = live.worker.finished_error() {
                self.disconnect();
                self.notice = Some(Notice::Error(format!("Audio disconnected. {error}")));
                changed = true;
            }
        }
        changed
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

    pub fn hide_on_focus_loss(&mut self) {
        if matches!(self.overlay, Some(Overlay::Reveal(_))) {
            self.close_overlay();
        }
    }

    pub fn help(&mut self) {
        if matches!(self.overlay, Some(Overlay::Edit(_) | Overlay::Picker(_))) {
            self.return_from_help = self.overlay.take();
        }
        self.open(Overlay::Help);
    }

    fn reveal(&mut self) {
        if self
            .live
            .as_ref()
            .is_some_and(|live| live.host_key.is_some())
        {
            self.reveal_seconds = REVEAL_TIME.as_secs();
            self.open(Overlay::Reveal(Instant::now() + REVEAL_TIME));
        }
    }

    pub fn activate(&mut self, field: Field) {
        self.focus(field);
        match field {
            Field::Role | Field::Direction | Field::Capture | Field::Output | Field::Jitter => {
                if let Some(picker) = self.picker(field) {
                    self.open(Overlay::Picker(picker));
                }
            }
            Field::Bind => self.open(Overlay::Edit(Editor::new(field, self.bind_text()))),
            Field::Remote => self.open(Overlay::Edit(Editor::new(field, &self.remote))),
            Field::Key => self.open(Overlay::Edit(Editor::new(field, &self.join_key))),
            Field::Headphones => {
                self.headphones = !self.headphones;
                self.notice = None;
            }
            Field::Refresh => {
                self.notice = None;
                self.refresh();
            }
            Field::Start => {
                if let Err((field, reason)) = self.start() {
                    self.focus(field);
                    self.notice = Some(Notice::Error(reason));
                }
            }
            Field::Reveal => self.reveal(),
            Field::Disconnect => self.disconnect(),
        }
    }

    fn picker(&mut self, field: Field) -> Option<Picker> {
        let (title, choices, current) = match field {
            Field::Role => (
                "Connection role",
                [
                    (Role::Host, "Listen and generate a fresh pairing key"),
                    (Role::Join, "Enter a host address and its pairing key"),
                ]
                .into_iter()
                .map(|(role, detail)| choice(Value::Role(role), role.title(), detail))
                .collect(),
                Some(Value::Role(self.role)),
            ),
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
            Value::Role(role) => {
                if self.role != role {
                    self.join_key.zeroize();
                }
                self.role = role;
            }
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
        let input = Zeroizing::new(text);
        if let Some(Overlay::Edit(editor)) = &mut self.overlay {
            editor.insert(input.trim());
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
        let text = editor.text.as_str();
        let validation = match editor.field {
            _ if text.is_empty() => Ok(()),
            Field::Bind => parse_bind(text).map(|_| ()),
            Field::Remote => parse_host(text).map(|_| ()),
            Field::Key if text.len() != KEY_LENGTH => {
                Err("Enter the host’s 64 hexadecimal characters.")
            }
            Field::Key => Ok(()),
            _ => unreachable!(),
        };
        if let Err(error) = validation {
            editor.error = Some(error);
            self.overlay_scroll.follow = true;
            return;
        }
        let Some(Overlay::Edit(mut editor)) = self.overlay.take() else {
            unreachable!();
        };
        match editor.field {
            Field::Bind if self.role == Role::Host => {
                self.host_bind = if editor.text.is_empty() {
                    HOST_BIND.into()
                } else {
                    editor.text.to_string()
                };
            }
            Field::Bind => self.join_bind = editor.text.to_string(),
            Field::Remote => self.remote = editor.text.to_string(),
            Field::Key => std::mem::swap(&mut self.join_key, &mut editor.text),
            _ => unreachable!(),
        }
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
                Overlay::Help | Overlay::Reveal(_) => match key.code {
                    KeyCode::Enter | KeyCode::Char('?') | KeyCode::Char('q') | KeyCode::F(2) => {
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
            KeyCode::F(2) => self.reveal(),
            KeyCode::Tab | KeyCode::Down => self.move_focus(1),
            KeyCode::BackTab | KeyCode::Up => self.move_focus(-1),
            KeyCode::PageUp => self.body_scroll.shift(-8),
            KeyCode::PageDown => self.body_scroll.shift(8),
            KeyCode::Enter | KeyCode::Char(' ') => self.activate(self.focus),
            _ => {}
        }
    }

    fn start(&mut self) -> Result<(), (Field, String)> {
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
        let mode = match self.role {
            Role::Host => Mode::Host,
            Role::Join => Mode::Join(
                parse_host(&self.remote).map_err(|reason| failure(Field::Remote, reason))?,
            ),
        };
        let bind: SocketAddr = if self.bind_text().is_empty() {
            if matches!(mode, Mode::Join(host) if host.is_ipv6()) {
                "[::]:0"
            } else {
                "0.0.0.0:0"
            }
            .parse()
            .unwrap()
        } else {
            parse_bind(self.bind_text()).map_err(|reason| failure(Field::Bind, reason))?
        };
        if matches!(mode, Mode::Join(host) if host.is_ipv4() != bind.is_ipv4()) {
            return Err(failure(
                Field::Bind,
                "The bind address and host must use the same IP family.",
            ));
        }
        let key = match self.role {
            Role::Host => PairingKey::generate()
                .map_err(|_| failure(Field::Start, "Could not generate a pairing key."))?,
            Role::Join => self
                .join_key
                .parse()
                .map_err(|_| failure(Field::Key, "Enter the host’s 64 hexadecimal characters."))?,
        };
        let host_key = (self.role == Role::Host).then(|| Zeroizing::new(key.to_string()));
        let session = Session::start(Config {
            bind,
            mode,
            key,
            jitter_packets: self.jitter,
        })
        .map(Arc::new)
        .map_err(|error| {
            let field = if matches!(
                error.kind(),
                io::ErrorKind::AddrInUse
                    | io::ErrorKind::AddrNotAvailable
                    | io::ErrorKind::PermissionDenied
            ) {
                Field::Bind
            } else {
                Field::Start
            };
            (
                field,
                format!("Could not start the UDP session ({})", error.kind()),
            )
        })?;
        let local = session.local_addr();
        let lan = if self.role == Role::Host {
            lan_addresses(local)
        } else {
            Vec::new()
        };
        let capture_title = capture.as_ref().map(Device::title);
        let output_title = playback.as_ref().map(Device::title);
        let worker =
            Worker::start(Arc::clone(&session), Route { capture, playback }).map_err(|error| {
                (
                    Field::Start,
                    format!("Could not start audio processing ({})", error.kind()),
                )
            })?;
        let stats = session.stats();
        self.live = Some(Live {
            worker,
            session,
            host_key,
            local,
            lan,
            capture: capture_title,
            output: output_title,
            stats,
            received_at_pairing: 0,
            phase: Phase::Waiting,
            dropped_frames: 0,
        });
        self.join_key.zeroize();
        self.headphones = false;
        self.notice = None;
        self.focus = if self.role == Role::Host {
            Field::Reveal
        } else {
            Field::Disconnect
        };
        self.body_scroll.reset();
        Ok(())
    }

    fn disconnect(&mut self) {
        self.close_overlay();
        self.live = None;
        self.focus = Field::Start;
        self.body_scroll.reset();
        self.notice = Some(Notice::Info("Disconnected. Local audio streams closed."));
    }
}

fn parse_host(text: &str) -> Result<SocketAddr, &'static str> {
    let host: SocketAddr = text
        .parse()
        .map_err(|_| "Enter the host IP address and port.")?;
    if host.port() == 0
        || host.ip().is_unspecified()
        || host.ip().is_multicast()
        || host.ip() == IpAddr::from([255; 4])
    {
        return Err("Use a unicast host address with a nonzero port.");
    }
    Ok(host)
}

fn parse_bind(text: &str) -> Result<SocketAddr, &'static str> {
    text.parse()
        .map_err(|_| "Enter a local IP address and port.")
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

fn lan_addresses(local: SocketAddr) -> Vec<SocketAddr> {
    if !local.ip().is_unspecified() {
        return vec![local];
    }
    let mut addresses: Vec<_> = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .map(|interface| interface.ip())
        .filter(|ip| {
            ip.is_ipv4() == local.is_ipv4()
                && !ip.is_loopback()
                && !ip.is_unspecified()
                && !ip.is_multicast()
                && !matches!(ip, IpAddr::V6(ip) if ip.is_unicast_link_local())
        })
        .map(|ip| SocketAddr::new(ip, local.port()))
        .collect();
    addresses.sort_unstable();
    addresses.dedup();
    addresses
}
