use std::{
    cell::RefCell,
    io,
    rc::Rc,
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering::Relaxed},
        Arc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use airbridge_core::{Session, CHANNELS, PACKET_FRAMES, SAMPLE_RATE};
use libpulse_binding::{
    callbacks::ListResult,
    context::{self, Context},
    def::BufferAttr,
    mainloop::standard::Mainloop,
    operation::{Operation, State as OperationState},
    sample::{Format, Spec},
    stream::{FlagSet, PeekResult, SeekMode, State, Stream},
    time::MicroSeconds,
};

const OPEN_TIMEOUT: Duration = Duration::from_secs(3);
const FRAME_BYTES: usize = CHANNELS * size_of::<i16>();
const PACKET_SAMPLES: usize = PACKET_FRAMES * CHANNELS;
const PACKET_BYTES: usize = PACKET_FRAMES * FRAME_BYTES;
pub const TARGET_PACKETS: usize = 2;
const CAPTURE_LIMIT: usize = 32 * PACKET_BYTES;
const PLAYBACK_BATCH: usize = 8 * PACKET_BYTES;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum DeviceKind {
    Monitor,
    Input,
    Output,
}

#[derive(Clone, PartialEq, Eq)]
pub struct Device {
    pub name: String,
    pub label: String,
    pub kind: DeviceKind,
    pub is_default: bool,
}

impl Device {
    pub fn title(&self) -> String {
        let kind = match self.kind {
            DeviceKind::Monitor => "Desktop",
            DeviceKind::Input => "Input",
            DeviceKind::Output => "",
        };
        let prefix = if kind.is_empty() { "" } else { " · " };
        let default = if self.is_default { " (default)" } else { "" };
        format!("{kind}{prefix}{}{default}", self.label)
    }
}

#[derive(Default)]
pub struct Devices {
    pub captures: Vec<Device>,
    pub outputs: Vec<Device>,
}

#[derive(Clone, Default, PartialEq, Eq)]
pub struct Route {
    pub capture: Option<Device>,
    pub playback: Option<Device>,
}

pub fn discover() -> io::Result<Devices> {
    let mut pulse = Pulse::connect(&|| false)?;
    let introspector = pulse.context.introspect();
    let devices = Rc::new(RefCell::new(Discovery::default()));
    let end = Instant::now() + OPEN_TIMEOUT;
    let state = Rc::clone(&devices);
    let server = introspector.get_server_info(move |info| {
        let mut state = state.borrow_mut();
        state.sink = info.default_sink_name.as_deref().map(str::to_owned);
        state.source = info.default_source_name.as_deref().map(str::to_owned);
        state.server_seen = true;
    });
    pulse.finish(server, end)?;
    let state = Rc::clone(&devices);
    let sinks = introspector.get_sink_info_list(move |item| {
        let mut state = state.borrow_mut();
        match item {
            ListResult::Item(info) => {
                if let Some(name) = info.name.as_deref() {
                    let label = device_label(info.description.as_deref(), name);
                    state.devices.outputs.push(Device {
                        name: name.to_owned(),
                        label: label.clone(),
                        kind: DeviceKind::Output,
                        is_default: false,
                    });
                    if let Some(monitor) = info.monitor_source_name.as_deref() {
                        state
                            .monitors
                            .push((name.to_owned(), monitor.to_owned(), label));
                    }
                }
            }
            ListResult::Error => state.failed = true,
            ListResult::End => {}
        }
    });
    pulse.finish(sinks, end)?;
    let state = Rc::clone(&devices);
    let sources = introspector.get_source_info_list(move |item| {
        let mut state = state.borrow_mut();
        match item {
            ListResult::Item(info) if info.monitor_of_sink.is_none() => {
                if let Some(name) = info.name.as_deref() {
                    state.devices.captures.push(Device {
                        name: name.to_owned(),
                        label: device_label(info.description.as_deref(), name),
                        kind: DeviceKind::Input,
                        is_default: false,
                    });
                }
            }
            ListResult::Error => state.failed = true,
            _ => {}
        }
    });

    pulse.finish(sources, end)?;
    let mut state = devices.borrow_mut();
    if state.failed || !state.server_seen {
        return Err(pulse.error("Could not list sound devices"));
    }
    let mut found = std::mem::take(&mut state.devices);
    for output in &mut found.outputs {
        output.is_default = state.sink.as_deref() == Some(&output.name);
    }
    for input in &mut found.captures {
        input.is_default = state.source.as_deref() == Some(&input.name);
    }
    found
        .captures
        .extend(state.monitors.iter().map(|(sink, name, label)| Device {
            name: name.clone(),
            label: label.clone(),
            kind: DeviceKind::Monitor,
            is_default: state.sink.as_ref() == Some(sink),
        }));
    found
        .outputs
        .sort_by_key(|d| (!d.is_default, d.label.to_lowercase()));
    found.captures.sort_by_key(|d| {
        (
            d.kind != DeviceKind::Monitor,
            !d.is_default,
            d.label.to_lowercase(),
        )
    });
    Ok(found)
}

#[derive(Default)]
struct Discovery {
    devices: Devices,
    monitors: Vec<(String, String, String)>,
    sink: Option<String>,
    source: Option<String>,
    server_seen: bool,
    failed: bool,
}

fn device_label(description: Option<&str>, name: &str) -> String {
    let label: String = description
        .unwrap_or(name)
        .chars()
        .filter(|c| !c.is_control())
        .collect();
    if label.trim().is_empty() {
        name.chars().filter(|c| !c.is_control()).collect()
    } else {
        label
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Phase {
    Waiting,
    Opening,
    Running,
    Paused,
}

#[derive(Default)]
struct Signals {
    stop: AtomicBool,
    phase: AtomicU8,
    dropped_frames: AtomicU64,
}

pub struct Worker {
    signals: Arc<Signals>,
    thread: Option<JoinHandle<io::Result<()>>>,
}

impl Worker {
    pub fn start(session: Arc<Session>, route: Route) -> io::Result<Self> {
        let signals = Arc::new(Signals::default());
        let shared = Arc::clone(&signals);
        let thread = thread::Builder::new()
            .name("vow-audio".into())
            .spawn(move || run(&session, &route, &shared))?;
        Ok(Self {
            signals,
            thread: Some(thread),
        })
    }

    pub fn phase(&self) -> Phase {
        match self.signals.phase.load(Relaxed) {
            1 => Phase::Opening,
            2 => Phase::Running,
            3 => Phase::Paused,
            _ => Phase::Waiting,
        }
    }

    pub fn dropped_frames(&self) -> u64 {
        self.signals.dropped_frames.load(Relaxed)
    }

    pub fn finished_error(&mut self) -> Option<String> {
        if !self.thread.as_ref().is_some_and(JoinHandle::is_finished) {
            return None;
        }
        Some(match self.thread.take().unwrap().join() {
            Ok(Err(error)) => error.to_string(),
            Ok(Ok(())) => "The audio worker stopped.".into(),
            Err(_) => "The audio worker failed.".into(),
        })
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.signals.stop.store(true, Relaxed);
        if let Some(thread) = self.thread.take() {
            thread.thread().unpark();
            let _ = thread.join();
        }
    }
}

fn run(session: &Session, route: &Route, signals: &Signals) -> io::Result<()> {
    while !signals.stop.load(Relaxed) {
        signals.phase.store(Phase::Waiting as u8, Relaxed);
        let Some(peer) = session.stats().peer else {
            thread::park_timeout(Duration::from_millis(20));
            continue;
        };
        let cancelled = || signals.stop.load(Relaxed) || session.stats().peer != Some(peer);
        if route.capture.is_none() && route.playback.is_none() {
            signals.phase.store(Phase::Paused as u8, Relaxed);
            while !cancelled() {
                discard_playback(session);
                thread::park_timeout(Duration::from_millis(10));
            }
            continue;
        }
        signals.phase.store(Phase::Opening as u8, Relaxed);
        let result = run_paired(session, route, signals, &cancelled);
        if let Err(error) = result {
            if !cancelled() {
                return Err(error);
            }
        }
    }
    Ok(())
}

fn run_paired(
    session: &Session,
    route: &Route,
    signals: &Signals,
    cancelled: &impl Fn() -> bool,
) -> io::Result<()> {
    let mut pulse = Pulse::connect(cancelled)?;
    let mut capture = route.capture.as_ref().map(|d| pulse.open(d)).transpose()?;
    let mut playback = route.playback.as_ref().map(|d| pulse.open(d)).transpose()?;
    let end = Instant::now() + OPEN_TIMEOUT;
    loop {
        let capture_ready = pulse.ready(capture.as_ref())?;
        let playback_ready = pulse.ready(playback.as_ref())?;
        if capture_ready && playback_ready {
            break;
        }
        pulse.wait(end, cancelled, "Opening sound streams timed out")?;
    }
    signals.phase.store(Phase::Running as u8, Relaxed);
    while !cancelled() {
        pulse.ready(capture.as_ref())?;
        pulse.ready(playback.as_ref())?;
        if let Some(stream) = &mut capture {
            stream
                .capture(session, signals)
                .map_err(|stage| pulse.error(stage))?;
        }
        if let Some(stream) = &mut playback {
            stream
                .playback(session)
                .map_err(|stage| pulse.error(stage))?;
        } else {
            discard_playback(session);
        }
        pulse.pump(2_000)?;
    }
    Ok(())
}

// Keep the bounded core playback queue near its jitter target while output is closed.
fn discard_playback(session: &Session) {
    if session.stats().queued_frames >= PACKET_FRAMES {
        session.pull_playback(&mut [0; PACKET_SAMPLES]);
    }
}

struct Pulse {
    context: Context,
    mainloop: Mainloop,
}

impl Pulse {
    fn connect(cancelled: &impl Fn() -> bool) -> io::Result<Self> {
        let mainloop = Mainloop::new()
            .ok_or_else(|| io::Error::other("Could not create the sound event loop"))?;
        let context = Context::new(&mainloop, crate::APP_NAME)
            .ok_or_else(|| io::Error::other("Could not create the sound client"))?;
        let mut pulse = Self { context, mainloop };
        if pulse
            .context
            .connect(None, context::FlagSet::NOAUTOSPAWN, None)
            .is_err()
        {
            return Err(pulse.error("Could not connect to PulseAudio or pipewire-pulse"));
        }
        let end = Instant::now() + OPEN_TIMEOUT;
        loop {
            match pulse.context.get_state() {
                context::State::Ready => return Ok(pulse),
                context::State::Failed | context::State::Terminated => {
                    return Err(pulse.error("Could not connect to PulseAudio or pipewire-pulse"));
                }
                _ => pulse.wait(end, cancelled, "Connecting to the sound server timed out")?,
            }
        }
    }

    fn finish<C: ?Sized>(&mut self, mut operation: Operation<C>, end: Instant) -> io::Result<()> {
        while operation.get_state() == OperationState::Running {
            if let Err(error) = self.wait(end, &|| false, "Listing sound devices timed out") {
                operation.cancel();
                return Err(error);
            }
            if self.context.get_state() != context::State::Ready {
                operation.cancel();
                return Err(self.error("Lost the sound server while listing devices"));
            }
        }
        if operation.get_state() == OperationState::Done {
            Ok(())
        } else {
            Err(self.error("The sound server cancelled device discovery"))
        }
    }

    fn wait(
        &mut self,
        end: Instant,
        cancelled: &impl Fn() -> bool,
        timeout: &str,
    ) -> io::Result<()> {
        if cancelled() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "Audio opening interrupted",
            ));
        }
        if Instant::now() >= end {
            return Err(io::Error::new(io::ErrorKind::TimedOut, timeout));
        }
        self.pump(10_000)
    }

    fn pump(&mut self, wait_us: u64) -> io::Result<()> {
        self.mainloop
            .prepare(Some(MicroSeconds(wait_us)))
            .and_then(|()| self.mainloop.poll())
            .and_then(|_| self.mainloop.dispatch())
            .map(|_| ())
            .map_err(|_| self.error("Sound event loop failed"))
    }

    fn error(&self, stage: &str) -> io::Error {
        let errno = self.context.errno();
        match errno.to_string().filter(|_| errno.0 != 0) {
            Some(detail) => io::Error::other(format!("{stage} ({detail})")),
            None => io::Error::other(stage.to_owned()),
        }
    }

    fn open(&mut self, device: &Device) -> io::Result<SoundStream> {
        let spec = Spec {
            format: Format::S16le,
            channels: CHANNELS as u8,
            rate: SAMPLE_RATE,
        };
        let playback = device.kind == DeviceKind::Output;
        let title = match device.kind {
            DeviceKind::Monitor => "VOW Desktop Capture",
            DeviceKind::Input => "VOW Audio Input",
            DeviceKind::Output => "VOW Playback",
        };
        let mut stream = Stream::new(&mut self.context, title, &spec, None)
            .ok_or_else(|| self.error("Could not create the audio stream"))?;
        let flags = FlagSet::ADJUST_LATENCY | FlagSet::DONT_MOVE;
        // Request packet-aligned periods. Pulse may negotiate larger values.
        let attributes = BufferAttr {
            maxlength: (16 * PACKET_BYTES) as u32,
            tlength: (TARGET_PACKETS * PACKET_BYTES) as u32,
            prebuf: PACKET_BYTES as u32,
            minreq: PACKET_BYTES as u32,
            fragsize: (TARGET_PACKETS * PACKET_BYTES) as u32,
        };
        let connected = if playback {
            stream.connect_playback(Some(&device.name), Some(&attributes), flags, None, None)
        } else {
            stream.connect_record(Some(&device.name), Some(&attributes), flags)
        };
        let stage = if playback {
            "Could not open the selected output"
        } else {
            "Could not open the selected capture source"
        };
        connected.map_err(|_| self.error(stage))?;
        Ok(SoundStream {
            stream,
            device: device.clone(),
            stage,
        })
    }

    fn ready(&self, sound: Option<&SoundStream>) -> io::Result<bool> {
        let Some(sound) = sound else { return Ok(true) };
        match sound.stream.get_state() {
            State::Ready => {
                if sound.stream.get_device_name().as_deref() == Some(sound.device.name.as_str()) {
                    Ok(true)
                } else {
                    Err(io::Error::other(
                        "The sound server changed the selected audio route",
                    ))
                }
            }
            State::Creating => Ok(false),
            _ => Err(self.error(sound.stage)),
        }
    }
}

struct SoundStream {
    stream: Stream,
    device: Device,
    stage: &'static str,
}

impl SoundStream {
    fn capture(&mut self, session: &Session, signals: &Signals) -> Result<(), &'static str> {
        let mut budget = CAPTURE_LIMIT;
        for _ in 0..8 {
            let fragment = self
                .stream
                .peek()
                .map_err(|_| "Reading the selected capture source failed")?;
            let (data, len) = match fragment {
                PeekResult::Empty => break,
                PeekResult::Hole(len) => (None, len),
                PeekResult::Data(bytes) => (Some(bytes), bytes.len()),
            };
            let aligned = len - len % FRAME_BYTES;
            let taken = aligned.min(budget);
            let mut dropped = (aligned - taken) / FRAME_BYTES;
            let mut samples = [0i16; PACKET_SAMPLES];
            for offset in (aligned - taken..aligned).step_by(PACKET_BYTES) {
                let end = (offset + PACKET_BYTES).min(aligned);
                let count = (end - offset) / size_of::<i16>();
                if let Some(bytes) = data {
                    let (pairs, _) = bytes[offset..end].as_chunks::<2>();
                    for (sample, pair) in samples.iter_mut().zip(pairs) {
                        *sample = i16::from_le_bytes(*pair);
                    }
                }
                let accepted = session.push_capture(&samples[..count]);
                dropped += count.saturating_sub(accepted) / CHANNELS;
            }
            if dropped != 0 {
                signals.dropped_frames.fetch_add(dropped as u64, Relaxed);
            }
            self.stream
                .discard()
                .map_err(|_| "Releasing a capture buffer failed")?;
            budget -= taken;
            if budget == 0 {
                break;
            }
        }
        Ok(())
    }

    fn playback(&mut self, session: &Session) -> Result<(), &'static str> {
        let writable = self
            .stream
            .writable_size()
            .ok_or("Reading the output buffer size failed")?
            .min(PLAYBACK_BATCH);
        let aligned = writable - writable % FRAME_BYTES;
        let mut samples = [0i16; PACKET_SAMPLES];
        let mut bytes = [0u8; PACKET_BYTES];
        for offset in (0..aligned).step_by(PACKET_BYTES) {
            let len = (aligned - offset).min(PACKET_BYTES);
            session.pull_playback(&mut samples[..len / size_of::<i16>()]);
            let (pairs, _) = bytes[..len].as_chunks_mut::<2>();
            for (target, sample) in pairs.iter_mut().zip(&samples) {
                *target = sample.to_le_bytes();
            }
            self.stream
                .write_copy(&bytes[..len], 0, SeekMode::Relative)
                .map_err(|_| "Writing to the selected output failed")?;
        }
        Ok(())
    }
}

impl Drop for SoundStream {
    fn drop(&mut self) {
        let _ = self.stream.disconnect();
    }
}
