mod capture_handoff;
mod input_mix;
#[cfg(test)]
mod monitor_lookup_tests;
mod presentation;

use std::{
    cell::{Cell, RefCell},
    fmt, io,
    rc::Rc,
    sync::{
        atomic::{
            AtomicBool, AtomicU64, AtomicU8,
            Ordering::{Acquire, Relaxed, Release},
        },
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use airbridge_core::{AudioRoute, CaptureTiming, PlaybackOwner, Session, CHANNELS, PACKET_FRAMES, SAMPLE_RATE};
use libpulse_binding::{
    callbacks::ListResult,
    context::{
        self,
        subscribe::{Facility, InterestMaskSet, Operation as DeviceEvent},
        Context,
    },
    def::BufferAttr,
    mainloop::standard::Mainloop,
    operation::{Operation, State as OperationState},
    sample::{Format, Spec},
    stream::{FlagSet, PeekResult, SeekMode, State, Stream},
    time::MicroSeconds,
};
use serde::{Deserialize, Serialize};

use presentation::{BufferStage, CaptureDelivery, Presentation, MAX_SNAPSHOT_AGE_NS};

const OPEN_TIMEOUT: Duration = Duration::from_secs(3);
const ENDPOINT_RETRY: Duration = Duration::from_millis(500);
const CONTEXT_RETRY: Duration = Duration::from_secs(10);
const OPEN_FAILURES_TO_REFRESH: u8 = 2;
const RETIRED_STREAMS_PER_DIRECTION: usize = OPEN_FAILURES_TO_REFRESH as usize;
const FRAME_BYTES: usize = CHANNELS * size_of::<i16>();
const PACKET_SAMPLES: usize = PACKET_FRAMES * CHANNELS;
const PACKET_BYTES: usize = PACKET_FRAMES * FRAME_BYTES;
pub const TARGET_PACKETS: usize = 2;
const CAPTURE_LIMIT: usize = 32 * PACKET_BYTES;
// PipeWire can deliver a whole graph cycle before splitting it into our requested
// capture fragments. Leave room for an 8192-frame cycle plus a partial fragment.
const CAPTURE_MAX_BYTES: usize = 8192 * FRAME_BYTES + TARGET_PACKETS * PACKET_BYTES;
const CAPTURE_STORAGE_TIME: Duration = Duration::from_micros(
    (CAPTURE_MAX_BYTES / FRAME_BYTES) as u64 * 1_000_000 / SAMPLE_RATE as u64,
);
const PLAYBACK_BATCH: usize = 8 * PACKET_BYTES;
// Limit the time peer playback can wait for native application recorders.
const HANDOFF_LIMIT: Duration = Duration::from_millis(15);
const STAGE_SAMPLE_INTERVAL: Duration = Duration::from_millis(50);
#[derive(Clone, Copy, PartialEq, Eq)]
enum InputChange {
    CheckRoute,
    Removed,
    Reopen,
}

type InputEvents = std::collections::BTreeMap<u32, InputChange>;

type DeviceRemovals = Rc<RefCell<Vec<(AudioRoute, u32)>>>;

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DeviceKind {
    Monitor,
    Input,
    Output,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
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

#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Devices {
    pub captures: Vec<Device>,
    pub outputs: Vec<Device>,
    pub vow_monitor_available: bool,
    pub vow_has_playback: bool,
}

#[derive(Clone, Default, PartialEq, Eq)]
pub struct Route {
    pub capture: Option<Device>,
    pub playback: Option<Device>,
}

pub fn audio_endpoint(device: Option<&Device>) -> Option<(&str, DeviceKind)> {
    device.map(|device| (device.name.as_str(), device.kind))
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
    pulse.finish(server, end, "Listing sound devices")?;
    let state = Rc::clone(&devices);
    let sinks = introspector.get_sink_info_list(move |item| {
        let mut state = state.borrow_mut();
        match item {
            ListResult::Item(info) => {
                if let Some(name) = info.name.as_deref() {
                    let label = device_label(info.description.as_deref(), name);
                    // The VOW monitor sends Linux audio to the peer. Incoming audio must
                    // play on a real output, even when VOW is the system default sink.
                    if crate::virtual_audio::is_managed_sink(info) {
                        state.vow_sink = Some(info.index);
                        state.devices.vow_monitor_available = true;
                    } else {
                        state.devices.outputs.push(Device {
                            name: name.to_owned(),
                            label: label.clone(),
                            kind: DeviceKind::Output,
                            is_default: false,
                        });
                    }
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
    pulse.finish(sinks, end, "Listing sound devices")?;
    let vow_sink = devices.borrow().vow_sink;
    if let Some(vow_sink) = vow_sink {
        let state = Rc::clone(&devices);
        let streams = introspector.get_sink_input_info_list(move |item| {
            if matches!(item, ListResult::Item(info)
                if info.sink == vow_sink && !info.corked && !info.mute
                    && (!info.has_volume || !info.volume.is_muted()))
            {
                state.borrow_mut().devices.vow_has_playback = true;
            }
        });
        pulse.finish(streams, end, "Checking playback routed to VOW")?;
    }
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

    pulse.finish(sources, end, "Listing sound devices")?;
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
    vow_sink: Option<u32>,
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

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum Phase {
    Waiting,
    Opening,
    Running,
    Paused,
}

struct Signals {
    stop: AtomicBool,
    phase: AtomicU8,
    dropped_frames: AtomicU64,
    capture_hole_frames: AtomicU64,
    route_changed: AtomicBool,
    control: Mutex<RouteControl>,
    route_wake: Option<crate::wake::Wake>,
}

#[derive(Clone, Default, PartialEq, Eq)]
enum EndpointStatus {
    #[default]
    Disabled,
    Opening,
    Running,
    Failed(String),
}

impl EndpointStatus {
    fn pending(device: Option<&Device>) -> Self {
        if device.is_some() {
            Self::Opening
        } else {
            Self::Disabled
        }
    }

    fn publish(&mut self, next: &Self) -> bool {
        let settled = matches!(next, Self::Running | Self::Failed(_))
            && std::mem::discriminant(self) != std::mem::discriminant(next);
        self.clone_from(next);
        settled
    }
}

struct RouteControl {
    capture_revoked: bool,
    playback_revoked: bool,
    playback_owner: Option<std::sync::Weak<PlaybackOwner>>,
    route: Route,
    capture: EndpointStatus,
    playback: EndpointStatus,
    stages: StageDiagnostics,
}

impl RouteControl {
    fn new(route: Route) -> Self {
        Self {
            capture_revoked: false,
            playback_revoked: false,
            playback_owner: None,
            capture: EndpointStatus::pending(route.capture.as_ref()),
            playback: EndpointStatus::pending(route.playback.as_ref()),
            route,
            stages: StageDiagnostics::default(),
        }
    }

    fn status(&self, route: AudioRoute) -> &EndpointStatus {
        match route {
            AudioRoute::Send => &self.capture,
            AudioRoute::Receive => &self.playback,
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct StageDiagnostics {
    capture: Option<BufferStage>,
    delivery: Option<CaptureDelivery>,
    playback: Option<BufferStage>,
}

impl StageDiagnostics {
    fn fresh(mut self, now_ns: u64) -> Self {
        let current = |measured_ns| {
            now_ns
                .checked_sub(measured_ns)
                .is_some_and(|age| age <= MAX_SNAPSHOT_AGE_NS)
        };
        self.capture = self
            .capture
            .filter(|sample| sample.is_current() && current(sample.measured_ns));
        self.delivery = self
            .delivery
            .filter(|sample| self.capture.is_some() && current(sample.measured_ns));
        self.playback = self
            .playback
            .filter(|sample| sample.is_current() && current(sample.measured_ns));
        self
    }
}

impl fmt::Display for StageDiagnostics {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let number = |value: Option<u64>| value.map_or(-1, i128::from);
        let sink = self.playback.as_ref().and_then(|stage| stage.sink);
        write!(
            f,
            "pulse_capture_fragment_frames={} pulse_capture_queued_frames={} pulse_capture_source_us={} pulse_capture_sink_us={} pulse_capture_delivered_fragment_frames={} pulse_capture_delivery_min_us={} pulse_capture_delivery_max_us={} pulse_playback_target_frames={} pulse_playback_queued_frames={} pulse_playback_sink_us={} pulse_playback_sink_index={} pulse_playback_sink_family={}",
            number(self.capture.as_ref().and_then(|value| value.frames).map(u64::from)),
            number(self.capture.as_ref().map(|value| value.queued_frames)),
            number(self.capture.as_ref().map(|value| value.source_us)),
            number(self.capture.as_ref().map(|value| value.sink_us)),
            number(self.delivery.map(|value| value.fragment_frames as u64)),
            number(self.delivery.map(|value| value.min_us)),
            number(self.delivery.map(|value| value.max_us)),
            number(self.playback.as_ref().and_then(|value| value.frames).map(u64::from)),
            number(self.playback.as_ref().map(|value| value.queued_frames)),
            number(self.playback.as_ref().map(|value| value.sink_us)),
            number(sink.map(|value| u64::from(value.index))),
            sink.map_or("unknown", |value| value.family),
        )
    }
}

impl Signals {
    fn new(route: Route, route_wake: Option<crate::wake::Wake>) -> Self {
        Self {
            stop: AtomicBool::new(false),
            phase: AtomicU8::new(Phase::Waiting as u8),
            dropped_frames: AtomicU64::new(0),
            capture_hole_frames: AtomicU64::new(0),
            route_changed: AtomicBool::new(false),
            control: Mutex::new(RouteControl::new(route)),
            route_wake,
        }
    }

    fn take_route(&self) -> (Route, bool, bool) {
        let mut control = self.control.lock().unwrap();
        self.route_changed.store(false, Release);
        (
            control.route.clone(),
            std::mem::take(&mut control.capture_revoked),
            std::mem::take(&mut control.playback_revoked),
        )
    }

    fn start_playback_owner(&self, session: &Session) -> Option<Arc<PlaybackOwner>> {
        let mut control = self.control.lock().unwrap();
        if self.stop.load(Acquire) || self.route_changed.load(Acquire)
            || control.route.playback.is_none()
        {
            return None;
        }
        let owner = Arc::new(session.prepare_playback_owner()?);
        owner.activate();
        control.playback_owner = Some(Arc::downgrade(&owner));
        Some(owner)
    }

    fn revoke_playback_owner(control: &mut RouteControl) {
        if let Some(owner) = control.playback_owner.take().and_then(|owner| owner.upgrade()) {
            owner.revoke();
        }
    }

    fn publish(&self, capture: &Endpoint, playback: &Endpoint) {
        let mut control = self.control.lock().unwrap();
        // An endpoint can return to the same name before the worker sees an
        // intervening disable. Wait for the worker to consume the latest route.
        if self.route_changed.load(Acquire) {
            return;
        }
        let mut settled = false;
        if audio_endpoint(control.route.capture.as_ref()) == audio_endpoint(capture.device.as_ref())
        {
            settled |= control.capture.publish(&capture.status);
        }
        if audio_endpoint(control.route.playback.as_ref())
            == audio_endpoint(playback.device.as_ref())
        {
            settled |= control.playback.publish(&playback.status);
        }
        drop(control);
        if settled {
            self.notify_route();
        }
    }

    fn fail_selected(&self, error: &io::Error) {
        let mut control = self.control.lock().unwrap();
        let failed = EndpointStatus::Failed(error.to_string());
        if control.route.capture.is_some() {
            control.capture.clone_from(&failed);
        }
        if control.route.playback.is_some() {
            control.playback = failed;
        }
        drop(control);
        self.notify_route();
    }

    fn notify_route(&self) {
        if let Some(wake) = &self.route_wake {
            wake.notify();
        }
    }

    fn reset_status(&self) {
        let mut control = self.control.lock().unwrap();
        control.capture = EndpointStatus::pending(control.route.capture.as_ref());
        control.playback = EndpointStatus::pending(control.route.playback.as_ref());
        control.stages = StageDiagnostics::default();
    }

    fn sample_stages(
        &self,
        capture: &Endpoint,
        playback: &Endpoint,
        programs: Option<&input_mix::ProgramMix>,
    ) {
        // A missed diagnostic sample never needs to delay the audio worker.
        let Ok(mut control) = self.control.try_lock() else {
            return;
        };
        if self.route_changed.load(Acquire) {
            return;
        }
        let now_ns = airbridge_core::monotonic_ns();
        let sample = |selected: Option<&Device>, endpoint: &Endpoint| {
            if endpoint.status != EndpointStatus::Running
                || audio_endpoint(selected) != audio_endpoint(endpoint.device.as_ref())
            {
                return (None, None);
            }
            endpoint.stream.as_ref().map_or((None, None), |stream| {
                stream.presentation.stage_diagnostics(now_ns)
            })
        };
        let (capture, delivery) =
            if let Some(mix) = programs.filter(|_| capture.status == EndpointStatus::Running) {
                mix.stage_diagnostics(now_ns)
            } else {
                sample(control.route.capture.as_ref(), capture)
            };
        let (playback, _) = sample(control.route.playback.as_ref(), playback);
        control.stages = StageDiagnostics {
            capture,
            delivery,
            playback,
        };
    }
}

pub struct Worker {
    signals: Arc<Signals>,
    thread: Option<JoinHandle<io::Result<()>>>,
}

impl Worker {
    pub fn start(session: Arc<Session>, route: Route) -> io::Result<Self> {
        Self::start_with_wake(session, route, None)
    }

    pub(crate) fn start_with_wake(
        session: Arc<Session>,
        route: Route,
        route_wake: Option<crate::wake::Wake>,
    ) -> io::Result<Self> {
        let signals = Arc::new(Signals::new(route, route_wake));
        let shared = Arc::clone(&signals);
        let thread = thread::Builder::new()
            .name("vow-audio".into())
            .spawn(move || run(&session, &shared))?;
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

    pub(crate) fn capture_hole_frames(&self) -> u64 {
        self.signals.capture_hole_frames.load(Relaxed)
    }

    pub(crate) fn stage_diagnostics(&self) -> StageDiagnostics {
        let stages = self.signals.control.lock().unwrap().stages.clone();
        stages.fresh(airbridge_core::monotonic_ns())
    }

    pub fn set_route(&self, route: Route, revoke_capture: impl FnOnce()) {
        let mut control = self.signals.control.lock().unwrap();
        if audio_endpoint(control.route.capture.as_ref()) != audio_endpoint(route.capture.as_ref())
        {
            if control.route.capture.is_some() {
                control.capture_revoked = true;
                revoke_capture();
            }
            control.capture = EndpointStatus::pending(route.capture.as_ref());
        }
        if audio_endpoint(control.route.playback.as_ref())
            != audio_endpoint(route.playback.as_ref())
        {
            if control.route.playback.is_some() {
                control.playback_revoked = true;
                Signals::revoke_playback_owner(&mut control);
            }
            control.playback = EndpointStatus::pending(route.playback.as_ref());
        }
        control.stages = StageDiagnostics::default();
        control.route = route;
        self.signals.route_changed.store(true, Release);
        if let Some(thread) = &self.thread {
            thread.thread().unpark();
        }
    }

    pub fn route_running(&self, route: AudioRoute) -> bool {
        matches!(
            self.signals.control.lock().unwrap().status(route),
            EndpointStatus::Running
        )
    }

    pub fn route_failed(&self, route: AudioRoute) -> bool {
        matches!(
            self.signals.control.lock().unwrap().status(route),
            EndpointStatus::Failed(_)
        )
    }

    pub fn route_error(&self) -> Option<String> {
        let control = self.signals.control.lock().unwrap();
        match (&control.capture, &control.playback) {
            (EndpointStatus::Failed(send), EndpointStatus::Failed(receive)) => Some(format!(
                "Sending audio: {send}. Playing peer audio: {receive}."
            )),
            (EndpointStatus::Failed(error), _) => Some(format!("Sending audio: {error}.")),
            (_, EndpointStatus::Failed(error)) => Some(format!("Playing peer audio: {error}.")),
            _ => None,
        }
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
        self.signals.stop.store(true, Release);
        Signals::revoke_playback_owner(&mut self.signals.control.lock().unwrap());
        if let Some(thread) = self.thread.take() {
            thread.thread().unpark();
            let _ = thread.join();
        }
    }
}

fn run(session: &Session, signals: &Signals) -> io::Result<()> {
    let mut context_retry_at = Instant::now();
    // Device streams belong to this worker and survive address migration.
    let cancelled = || {
        signals.stop.load(Acquire)
            || !session.has_bound_peer()
            || (session.is_outgoing_paused() && !session.is_receive_only())
    };
    run_audio_worker(signals, &cancelled, || {
        signals.phase.store(Phase::Waiting as u8, Relaxed);
        if cancelled() {
            thread::park_timeout(Duration::from_millis(20));
            return Ok(());
        }
        let (route, capture_revoked, _) = signals.take_route();
        if capture_revoked {
            session.retire_capture_source();
        }
        if route.capture.is_none() && route.playback.is_none() {
            signals.phase.store(Phase::Paused as u8, Relaxed);
            while !cancelled() && !signals.route_changed.load(Acquire) {
                discard_playback(session);
                thread::park_timeout(Duration::from_millis(10));
            }
            return Ok(());
        }
        signals.phase.store(Phase::Opening as u8, Relaxed);
        let result = run_paired(session, route, signals, &cancelled, &mut context_retry_at);
        session.notify_output_presentation_change(false);
        session.retire_capture_source();
        signals.reset_status();
        result
    })
}

fn run_audio_worker(
    signals: &Signals,
    cancelled: impl Fn() -> bool,
    mut turn: impl FnMut() -> io::Result<()>,
) -> io::Result<()> {
    while !signals.stop.load(Acquire) {
        if let Err(error) = turn() {
            // The peer may already be rebound when the interrupted open unwinds.
            let opening_cancelled = error
                .get_ref()
                .is_some_and(|cause| cause.is::<PulseOpeningCancelled>());
            if !opening_cancelled && !cancelled() {
                signals.fail_selected(&error);
                return Err(error);
            }
        }
    }
    Ok(())
}

struct ProgramTransfer {
    history: capture_handoff::CaptureHandoff,
    deadline: Instant,
    hold_until: Option<Instant>,
}

impl ProgramTransfer {
    fn resume_monitor(mut self, now: Instant) -> ActiveCapture {
        // No returned audio has reached the sink. The aggregate still owns all
        // admitted frames, even if Receive is enabled again before its next read.
        self.history.reset_isolated();
        ActiveCapture {
            history: Some(self.history),
            last_signal: Some(now),
            audible_frames: 0,
        }
    }

    // A proven overlap may end a few frames behind the last sent sample.
    // Keep that boundary fixed once. Pulse retains the unsent aggregate for
    // fallback; a moving raw tail could keep a healthy recorder chasing it.
    fn holding(&mut self, now: Instant) -> bool {
        let Some(frames) = self.history.pending_direct_frames() else {
            return false;
        };
        if frames == 0 || frames > SAMPLE_RATE as usize / 100 {
            return false;
        }
        let slack = Duration::from_micros(
            ((frames + PACKET_FRAMES) as u64 * 1_000_000).div_ceil(SAMPLE_RATE as u64),
        );
        let until = *self
            .hold_until
            .get_or_insert_with(|| (now + slack).min(self.deadline));
        now < until
    }
}

#[derive(Default)]
struct ActiveCapture {
    history: Option<capture_handoff::CaptureHandoff>,
    last_signal: Option<Instant>,
    audible_frames: usize,
}

impl ActiveCapture {
    fn observe(
        &mut self,
        pcm: &[i16],
        accepted: usize,
        stamp: Option<CaptureTiming>,
        discontinuity: bool,
        now: Instant,
    ) {
        let accepted = accepted.min(pcm.len());
        if pcm[..accepted].iter().any(|s| s.unsigned_abs() > 1) {
            self.last_signal = Some(now);
            self.audible_frames = self.audible_frames.saturating_add(accepted / CHANNELS);
        }
        if discontinuity || accepted != pcm.len() {
            // Unreliable history cannot identify a waveform seam. A prefix the
            // encoder already accepted still needs a cutoff on the same route.
            self.history = None;
        } else if self.last_signal.is_some() {
            self.history
                .get_or_insert_with(Default::default)
                .record_sent(pcm, stamp);
        }
    }

    fn transfer(self, programs: &mut Option<input_mix::ProgramMix>) -> Option<ProgramTransfer> {
        self.last_signal?;
        let mix = programs.get_or_insert_with(input_mix::ProgramMix::default);
        if let Some(history) = self
            .history
            .filter(|_| mix.warmed() || mix.quiet() || mix.handoff_pending())
        {
            return Some(ProgramTransfer {
                history,
                deadline: Instant::now() + HANDOFF_LIMIT,
                hold_until: None,
            });
        }
        // A short sound may have reached the encoder before standby recorders
        // were requested. Date each new program's first native queue separately.
        mix.finish_unaligned_transfer(airbridge_core::monotonic_ns());
        None
    }

    fn wants_recorders(&self) -> bool {
        self.audible_frames >= SAMPLE_RATE as usize / 50
    }

    fn expire(&mut self, now: Instant) -> bool {
        if self
            .last_signal
            .is_some_and(|last| now.duration_since(last) >= CAPTURE_STORAGE_TIME)
        {
            *self = Self::default();
            true
        } else {
            false
        }
    }
}

fn run_paired(
    session: &Session,
    route: Route,
    signals: &Signals,
    cancelled: &impl Fn() -> bool,
    context_retry_at: &mut Instant,
) -> io::Result<()> {
    // Native contexts and streams borrow this event loop. Drop them first on
    // every exit, including an error while a route is still opening.
    let mut pulse = Pulse::connect(cancelled)?;
    let mut capture = Endpoint::new(route.capture);
    let mut playback = Endpoint::new(route.playback);
    let mut playback_owner: Option<Arc<PlaybackOwner>> = None;
    let mut capture_paused = false;
    // Continue isolated capture after the return stream closes; the device may
    // still have its final frames queued.
    let mut isolate_monitors = playback.device.is_some();
    let mut preroll = playback
        .device
        .as_ref()
        .map(|_| session.begin_playback_preroll());
    let mut programs: Option<input_mix::ProgramMix> = None;
    let mut handoff: Option<ProgramTransfer> = None;
    let mut sharing = ActiveCapture::default();
    let mut removals = pulse.watch_device_removals(cancelled)?;
    let mut stage_sample_at = Instant::now();
    let route_superseded = || signals.route_changed.load(Acquire);
    while !cancelled() {
        let mut changed = false;
        if route_superseded() {
            let (route, capture_revoked, playback_revoked) = signals.take_route();
            // Even coalesced edits that end on the existing endpoint must
            // publish its current status for the most recent request.
            changed = true;
            let playback_changed = playback.select(route.playback, &mut pulse.retiring);
            if playback_revoked && !playback_changed {
                playback.invalidate(&mut pulse.retiring);
            }
            if playback_changed || playback_revoked {
                playback_owner = None;
                preroll = playback
                    .device
                    .as_ref()
                    .map(|_| session.begin_playback_preroll());
                if preroll.is_none() {
                    session.reset_playback();
                }
            }
            let capture_changed = capture.select(route.capture, &mut pulse.retiring);
            if capture_revoked && !capture_changed {
                // Off and On can reach the worker together with the same
                // endpoint name. Drop the previous native stream and its PCM.
                capture.invalidate(&mut pulse.retiring);
            }
            let capture_replaced = capture_changed || capture_revoked;
            if capture_replaced {
                sharing = Default::default();
                if handoff.take().is_some() {
                    isolate_monitors = playback.device.is_some();
                }
                programs = None;
                session.retire_capture_source();
            }
            if let Some(transfer) = handoff.take_if(|_| playback.device.is_none()) {
                sharing = transfer.resume_monitor(Instant::now());
                programs = None;
                isolate_monitors = playback.device.is_some();
            }
            if !isolate_monitors && playback.device.is_some() {
                isolate_monitors = true;
                if capture.can_stage_programs() {
                    #[cfg(test)]
                    let lengths = sharing
                        .history
                        .as_ref()
                        .map(|h| h.history_lengths())
                        .unwrap_or_default();
                    handoff = std::mem::take(&mut sharing).transfer(&mut programs);
                    #[cfg(test)]
                    if handoff.is_none() {
                        record_handoff(
                            "unprepared",
                            Instant::now() + HANDOFF_LIMIT,
                            lengths,
                            false,
                        );
                    }
                }
            }
            if isolate_monitors && handoff.is_none() && capture.is_ordinary_monitor() {
                capture.invalidate(&mut pulse.retiring);
                changed = true;
            }
            changed |= capture_replaced;
            if capture.device.is_none() && playback.device.is_none() {
                signals.publish(&capture, &playback);
                return Ok(());
            }
        }
        for (route, index) in removals.borrow_mut().drain(..) {
            let endpoint = match route {
                AudioRoute::Send => &mut capture,
                AudioRoute::Receive => &mut playback,
            };
            let bound = endpoint.bound_index.or_else(|| {
                endpoint
                    .stream
                    .as_ref()
                    .and_then(|stream| stream.stream.get_device_index())
            });
            if bound == Some(index) {
                match route {
                    AudioRoute::Send => session.retire_capture_source(),
                    AudioRoute::Receive => {
                        playback_owner = None;
                        preroll = Some(session.begin_playback_preroll());
                        session.notify_output_presentation_change(false);
                    }
                }
                if route == AudioRoute::Send {
                    sharing = Default::default();
                    programs = None;
                    handoff = None;
                }
                changed |= endpoint.fail(
                    io::Error::other("The selected audio device disconnected"),
                    &mut pulse.retiring,
                );
            }
        }
        let previous_activity = capture.monitor_activity;
        if session.is_outgoing_paused() {
            if !capture_paused || capture.stream.is_some() || programs.is_some() || handoff.is_some() {
                capture.invalidate(&mut pulse.retiring);
                programs = None;
                handoff = None;
                sharing = Default::default();
                session.retire_capture_source();
                changed = true;
            }
            capture_paused = true;
        } else {
            capture_paused = false;
        }
        let capture_was_running = capture.status == EndpointStatus::Running;
        let inputs = std::mem::take(&mut *pulse.input_events.borrow_mut());
        if handoff.is_some() && !capture.can_stage_programs() {
            capture.invalidate(&mut pulse.retiring);
            let mut mix = input_mix::ProgramMix::default();
            mix.renew_after(airbridge_core::monotonic_ns());
            programs = Some(mix);
            handoff = None;
        }
        let ordinary = capture
            .device
            .as_ref()
            .filter(|device| !capture_paused && isolate_monitors && program_monitor(device));
        let was_staging = handoff.is_some();
        if !isolate_monitors && sharing.expire(Instant::now()) {
            programs = None;
        }
        if let Some(device) = ordinary {
            let mix = programs.get_or_insert_with(input_mix::ProgramMix::default);
            let mut result = mix.drive(
                &mut pulse,
                device,
                inputs,
                session,
                signals,
                handoff.as_mut().map(|transfer| &mut transfer.history),
                was_staging,
            );
            if let Some(transfer) = &mut handoff {
                if route_superseded() || cancelled() {
                    continue;
                }
                // A held raw stream may change while it waits for the program tap.
                if capture
                    .stream
                    .as_mut()
                    .is_none_or(|raw| raw.capture_discontinuity())
                {
                    transfer.history.reset_capture();
                }
                let now_ns = airbridge_core::monotonic_ns();
                #[cfg(test)]
                let lengths = transfer.history.history_lengths();
                let warmed = mix.warmed();
                let aligned = warmed && transfer.history.take_suffix(now_ns, |_, _| 0);
                let now = Instant::now();
                let quiet = mix.quiet();
                let expired = now >= transfer.deadline;
                let mut failed = false;
                // A previous waveform estimate can hold raw admissions only
                // while the same set of program recordings is verified.
                if !aligned && !quiet && (expired || !warmed || !transfer.holding(now)) {
                    if let Some(raw) = capture.stream.as_mut() {
                        let history = &mut transfer.history;
                        failed = raw
                            .capture_to(
                                session,
                                signals,
                                CapturePath::Aggregate,
                                |pcm, stamp, discontinuity| {
                                    let accepted = submit_capture(session, signals, pcm, stamp);
                                    if accepted == pcm.len() && !discontinuity {
                                        history.record_sent(pcm, stamp);
                                    } else {
                                        history.reset_capture();
                                    }
                                    accepted
                                },
                            )
                            .is_err();
                        if failed {
                            history.reset_capture();
                        }
                    }
                }
                if aligned || quiet || expired || failed {
                    let mut transfer = handoff.take().unwrap();
                    let now_ns = airbridge_core::monotonic_ns();
                    let retained =
                        aligned || (warmed && transfer.history.timed_suffix(now_ns, |_, _| 0));
                    #[cfg(test)]
                    record_handoff(
                        if aligned {
                            "aligned"
                        } else if retained {
                            "timed"
                        } else if quiet {
                            "empty"
                        } else {
                            "reopen"
                        },
                        transfer.deadline,
                        lengths,
                        transfer.hold_until.is_some(),
                    );
                    capture.invalidate(&mut pulse.retiring);
                    if retained {
                        mix.adopt(transfer.history);
                    } else if mix.finish_unaligned_transfer(now_ns) {
                        result = EndpointStatus::Opening;
                    }
                }
            }
            if handoff.is_none() {
                if !was_staging
                    && capture_was_running
                    && result == EndpointStatus::Opening
                    && !route_superseded()
                    && !cancelled()
                    && mix.continuing_program_capture(capture.bound_index)
                {
                    result = EndpointStatus::Running;
                }
                capture.bound_index = mix.source_index();
                changed |= capture.set_status(result);
                changed |= was_staging;
            }
        } else if !capture_paused {
            let watch = !isolate_monitors && capture.device.as_ref().is_some_and(program_monitor);
            changed |= capture.drive(
                &mut pulse,
                playback.device.is_some(),
                &|| cancelled() || session.is_outgoing_paused(),
                &route_superseded,
                |stream| {
                    if session.is_outgoing_paused() {
                        return Ok(());
                    }
                    if !watch {
                        return stream.capture(session, signals);
                    }
                    let now = Instant::now();
                    stream.capture_to(
                        session,
                        signals,
                        CapturePath::Aggregate,
                        |pcm, stamp, discontinuity| {
                            let accepted = submit_capture(session, signals, pcm, stamp);
                            sharing.observe(pcm, accepted, stamp, discontinuity, now);
                            accepted
                        },
                    )
                },
            );
            if watch && capture.status != EndpointStatus::Running {
                sharing = Default::default();
                programs = None;
            }
            // Keep ordinary sharing authoritative. A brief notification or a
            // silent link need not maintain a second native recording path.
            if watch && sharing.wants_recorders() {
                if let (Some(history), Some(device)) = (&mut sharing.history, &capture.device) {
                    let mix = programs.get_or_insert_with(input_mix::ProgramMix::default);
                    mix.drive(&mut pulse, device, inputs, session, signals, Some(history), false);
                }
            }
        }
        if !was_staging && capture_was_running && capture.status != EndpointStatus::Running {
            session.retire_capture_source();
        }
        let playback_was_running = playback.status == EndpointStatus::Running;
        changed |= playback.poll(&mut pulse, false, cancelled, &route_superseded, |stream| {
            if handoff.is_some() || route_superseded() || cancelled() {
                Ok(EndpointStatus::Opening)
            } else {
                stream.playback(session, &mut preroll, |timing| {
                    !route_superseded() && !cancelled()
                        && playback_owner.as_ref().is_none_or(|owner| owner.allows_timed_handoff(timing))
                })?;
                Ok(EndpointStatus::Running)
            }
        });
        if playback.status == EndpointStatus::Running {
            if playback_owner.is_none() {
                playback_owner = signals.start_playback_owner(session);
            }
        } else {
            playback_owner = None;
            if playback_was_running {
                session.notify_output_presentation_change(false);
            }
            // A failed first write can consume the opening token before Running is published.
            if preroll.is_none() && playback.device.is_some() {
                preroll = Some(session.begin_playback_preroll());
            }
            if let Some(opening) = preroll.as_mut() {
                opening.maintain();
            } else {
                discard_playback(session);
            }
        }
        if changed {
            let running = capture.status == EndpointStatus::Running
                || playback.status == EndpointStatus::Running;
            signals.publish(&capture, &playback);
            signals.phase.store(
                if running {
                    Phase::Running
                } else {
                    Phase::Opening
                } as u8,
                Relaxed,
            );
        }
        if previous_activity != capture.monitor_activity
            && capture.monitor_activity == MonitorActivity::AllowWake
        {
            // Close this capture-only client before an active retry could also wake the
            // pending record request left on the old client.
            programs = None;
            handoff = None;
            sharing = Default::default();
            drop(pulse);
            pulse = Pulse::connect(cancelled)?;
            removals = pulse.watch_device_removals(cancelled)?;
            capture.open_failures = 0;
            *context_retry_at = Instant::now() + CONTEXT_RETRY;
        } else if retry_audio_context(
            [&capture, &playback],
            &pulse.retiring,
            context_retry_at,
            Instant::now(),
        ) {
            // Retry the same routes with a fresh client, keeping the session and server alive.
            return Ok(());
        }
        pulse.pump(2_000)?;
        if programs.is_some() {
            // Playback requests, timing replies and program audio arrive on
            // separate sockets. Consume pending events without an extra sleep.
            for _ in 0..7 {
                if pulse.dispatch(0)? == 0 {
                    break;
                }
            }
        }
        if pulse.context.get_state() != context::State::Ready {
            return Err(pulse.error("The sound server disconnected"));
        }
        let now = Instant::now();
        if changed || now >= stage_sample_at {
            signals.sample_stages(
                &capture,
                &playback,
                if isolate_monitors && handoff.is_none() {
                    programs.as_ref()
                } else {
                    None
                },
            );
            stage_sample_at = now + STAGE_SAMPLE_INTERVAL;
        }
    }
    Ok(())
}

fn retry_audio_context(
    endpoints: [&Endpoint; 2],
    retiring: &RetiringStreams,
    retry_at: &mut Instant,
    now: Instant,
) -> bool {
    if now < *retry_at
        || endpoints
            .iter()
            .any(|endpoint| endpoint.status == EndpointStatus::Running)
        || endpoints.iter().all(|endpoint| {
            endpoint.open_failures < OPEN_FAILURES_TO_REFRESH
                && endpoint
                    .device
                    .as_ref()
                    .is_none_or(|device| retiring.can_open(device.kind))
        })
    {
        return false;
    }
    *retry_at = now + CONTEXT_RETRY;
    true
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MonitorActivity {
    FollowOutput,
    AllowWake,
}

impl MonitorActivity {
    fn after_open_timeout(
        self,
        device: &Device,
        managed_monitor: bool,
        with_playback: bool,
    ) -> Self {
        if device.kind == DeviceKind::Monitor
            && device.name != crate::virtual_audio::MONITOR_NAME
            && !managed_monitor
            && !with_playback
        {
            Self::AllowWake
        } else {
            self
        }
    }
}

#[cfg(test)]
fn record_handoff(decision: &str, deadline: Instant, lengths: (usize, usize), held: bool) {
    use std::io::Write;
    if let Some(dir) = std::env::var_os("VOW_MIXTURE_ARTIFACTS") {
        let path = std::path::PathBuf::from(dir).join("handoff.tsv");
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            let elapsed = Instant::now().saturating_duration_since(deadline - HANDOFF_LIMIT);
            let _ = writeln!(
                file,
                "{decision}\t{}\t{}\t{}\t{held}",
                elapsed.as_micros(),
                lengths.0,
                lengths.1
            );
        }
    }
}

fn program_monitor(device: &Device) -> bool {
    device.kind == DeviceKind::Monitor && device.name != crate::virtual_audio::MONITOR_NAME
}

struct Endpoint {
    device: Option<Device>,
    stream: Option<SoundStream>,
    bound_index: Option<u32>,
    status: EndpointStatus,
    deadline: Instant,
    open_failures: u8,
    monitor_activity: MonitorActivity,
}

impl Endpoint {
    fn new(device: Option<Device>) -> Self {
        Self {
            status: EndpointStatus::pending(device.as_ref()),
            device,
            stream: None,
            bound_index: None,
            deadline: Instant::now(),
            open_failures: 0,
            monitor_activity: MonitorActivity::FollowOutput,
        }
    }

    fn select(&mut self, device: Option<Device>, retiring: &mut RetiringStreams) -> bool {
        if audio_endpoint(self.device.as_ref()) == audio_endpoint(device.as_ref()) {
            self.device = device;
            return false;
        }
        self.device = device;
        self.invalidate(retiring);
        self.open_failures = 0;
        true
    }

    fn can_stage_programs(&self) -> bool {
        self.status == EndpointStatus::Running
            && self.device.as_ref().is_some_and(program_monitor)
            && self.is_ordinary_monitor()
    }

    fn is_ordinary_monitor(&self) -> bool {
        self.stream.as_ref().is_some_and(|stream| {
            stream.device.kind == DeviceKind::Monitor && stream.monitor_index.is_none()
        })
    }

    fn invalidate(&mut self, retiring: &mut RetiringStreams) {
        // A newly selected route must resolve the current monitor's ownership.
        retiring.monitor_lookup.invalidate();
        retiring.record(self.stream.take());
        self.bound_index = None;
        self.status = EndpointStatus::pending(self.device.as_ref());
        self.deadline = Instant::now();
        self.monitor_activity = MonitorActivity::FollowOutput;
    }

    fn drive(
        &mut self,
        pulse: &mut Pulse,
        with_playback: bool,
        cancelled: &impl Fn() -> bool,
        route_superseded: &impl Fn() -> bool,
        run: impl FnOnce(&mut SoundStream) -> Result<(), &'static str>,
    ) -> bool {
        self.poll(
            pulse,
            with_playback,
            cancelled,
            route_superseded,
            |stream| run(stream).map(|()| EndpointStatus::Running),
        )
    }

    fn poll(
        &mut self,
        pulse: &mut Pulse,
        with_playback: bool,
        cancelled: &impl Fn() -> bool,
        route_superseded: &impl Fn() -> bool,
        run: impl FnOnce(&mut SoundStream) -> Result<EndpointStatus, &'static str>,
    ) -> bool {
        if route_superseded() {
            return false;
        }
        if with_playback {
            self.monitor_activity = MonitorActivity::FollowOutput;
        }
        let Some(device) = &self.device else {
            return false;
        };
        let now = Instant::now();
        if self.stream.is_none() {
            if now < self.deadline || !pulse.retiring.can_open(device.kind) {
                return false;
            }
            let monitor_index = if device.kind == DeviceKind::Monitor
                && device.name == crate::virtual_audio::MONITOR_NAME
            {
                let std::task::Poll::Ready(index) =
                    pulse.retiring.monitor_lookup.poll(&pulse.context)
                else {
                    return false;
                };
                index
            } else {
                None
            };
            let opening = pulse.open(
                device,
                with_playback,
                self.monitor_activity,
                monitor_index,
                &|| route_superseded() || cancelled(),
            );
            if route_superseded() {
                pulse.retiring.record(opening.ok());
                return false;
            }
            match opening {
                Ok(stream) => {
                    self.stream = Some(stream);
                    self.deadline = Instant::now() + OPEN_TIMEOUT;
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => return false,
                Err(error) => return self.fail(error, &mut pulse.retiring),
            }
        }
        let stream = self.stream.as_mut().unwrap();
        let stage = stream.stage;
        match pulse.ready(Some(stream)) {
            Ok(true) => {
                self.bound_index = stream.stream.get_device_index();
                self.open_failures = 0;
                match run(stream) {
                    Ok(status) => self.set_status(status),
                    Err(stage) => self.fail(pulse.error(stage), &mut pulse.retiring),
                }
            }
            Ok(false) if now >= self.deadline => {
                let activity = self.monitor_activity.after_open_timeout(
                    device,
                    stream.monitor_index.is_some(),
                    with_playback,
                );
                if activity != self.monitor_activity {
                    // Keep the approved route opening until its eligible retry can run.
                    self.invalidate(&mut pulse.retiring);
                    self.monitor_activity = activity;
                    return true;
                }
                self.fail_open(
                    io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!("{stage} (sound server did not finish opening the stream in time)"),
                    ),
                    &mut pulse.retiring,
                )
            }
            Ok(false) => false,
            Err(error)
                if stream.stream.get_state() == State::Failed
                    && self.status != EndpointStatus::Running =>
            {
                // Context errno is shared. Use the stream's own opening state to decide recovery.
                self.fail_open(error, &mut pulse.retiring)
            }
            Err(error) => self.fail(error, &mut pulse.retiring),
        }
    }

    fn fail_open(&mut self, error: io::Error, retiring: &mut RetiringStreams) -> bool {
        let failures = self.open_failures.saturating_add(1);
        let changed = self.fail(error, retiring);
        self.open_failures = failures;
        changed
    }

    fn fail(&mut self, error: io::Error, retiring: &mut RetiringStreams) -> bool {
        self.open_failures = 0;
        retiring.record(self.stream.take());
        self.bound_index = None;
        self.deadline = Instant::now() + ENDPOINT_RETRY;
        self.set_status(EndpointStatus::Failed(error.to_string()))
    }

    fn set_status(&mut self, status: EndpointStatus) -> bool {
        if self.status == status {
            return false;
        }
        self.status = status;
        true
    }
}

// Keep the bounded core playback queue near its jitter target while output is closed.
fn discard_playback(session: &Session) {
    if session.queued_playback_frames() >= PACKET_FRAMES {
        session.discard_inactive_playback();
    }
}

#[derive(Default)]
struct RetiringStreams {
    capture: Vec<SoundStream>,
    playback: Vec<SoundStream>,
    monitor_lookup: crate::virtual_audio::MonitorLookup,
}

impl RetiringStreams {
    fn can_open(&self, kind: DeviceKind) -> bool {
        let existing = if kind == DeviceKind::Output {
            &self.playback
        } else {
            &self.capture
        };
        existing.len() < RETIRED_STREAMS_PER_DIRECTION
    }

    fn record(&mut self, mut stream: Option<SoundStream>) {
        if let Some(startup) = stream
            .as_mut()
            .and_then(|sound| sound.playback_startup.as_mut())
        {
            startup.retire();
        }
        let Some(mut sound) = stream.filter(is_creating) else {
            return;
        };
        // Pulse cannot disconnect a stream until its native channel exists. Keep this handle
        // until the reply arrives, with all observers disarmed and no audio work attached.
        sound.presentation.detach(&mut sound.stream);
        let existing = if sound.device.kind == DeviceKind::Output {
            &mut self.playback
        } else {
            &mut self.capture
        };
        debug_assert!(existing.len() < RETIRED_STREAMS_PER_DIRECTION);
        existing.push(sound);
    }

    fn reap(&mut self) {
        self.capture.retain(is_creating);
        self.playback.retain(is_creating);
    }
}

fn is_creating(sound: &SoundStream) -> bool {
    sound.stream.get_state() == State::Creating
}

pub(super) struct Pulse {
    input_events: Rc<RefCell<InputEvents>>,
    gain_events: Rc<RefCell<std::rc::Weak<input_mix::GainEvents>>>,
    retiring: RetiringStreams,
    pub(super) context: Context,
    mainloop: Mainloop,
}

#[derive(Debug)]
struct PulseOpeningCancelled;

impl fmt::Display for PulseOpeningCancelled {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Audio opening interrupted")
    }
}

impl std::error::Error for PulseOpeningCancelled {}

fn wait_for_pulse_open(
    end: Instant,
    cancelled: &impl Fn() -> bool,
    timeout: &str,
    pump: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    if cancelled() {
        return Err(io::Error::new(io::ErrorKind::Interrupted, PulseOpeningCancelled));
    }
    if Instant::now() >= end {
        return Err(io::Error::new(io::ErrorKind::TimedOut, timeout));
    }
    pump()
}

impl Pulse {
    pub(super) fn connect(cancelled: &impl Fn() -> bool) -> io::Result<Self> {
        let mainloop = Mainloop::new()
            .ok_or_else(|| io::Error::other("Could not create the sound event loop"))?;
        let context = Context::new(&mainloop, crate::APP_NAME)
            .ok_or_else(|| io::Error::other("Could not create the sound client"))?;
        let mut pulse = Self {
            input_events: Rc::default(),
            gain_events: Rc::default(),
            retiring: RetiringStreams::default(),
            context,
            mainloop,
        };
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

    fn watch_device_removals(
        &mut self,
        cancelled: &impl Fn() -> bool,
    ) -> io::Result<DeviceRemovals> {
        let removals = Rc::new(RefCell::new(Vec::new()));
        let pending = Rc::clone(&removals);
        let inputs = Rc::clone(&self.input_events);
        let gain_events = Rc::clone(&self.gain_events);
        self.context
            .set_subscribe_callback(Some(Box::new(move |facility, event, index| {
                if matches!(facility, Some(Facility::Sink | Facility::Source)) {
                    if let Some(watch) = gain_events.borrow().upgrade() {
                        watch.observe(facility, index);
                    }
                }
                if facility == Some(Facility::SinkInput) {
                    let change = match event {
                        Some(DeviceEvent::Changed) => InputChange::CheckRoute,
                        Some(DeviceEvent::Removed) => InputChange::Removed,
                        _ => InputChange::Reopen,
                    };
                    // Two changes can be a rapid switch away and back.
                    // Queued native PCM no longer has a known sink association.
                    inputs
                        .borrow_mut()
                        .entry(index)
                        .and_modify(|seen| *seen = InputChange::Reopen)
                        .or_insert(change);
                }
                if event == Some(DeviceEvent::Removed) {
                    let route = match facility {
                        Some(Facility::Sink) => AudioRoute::Receive,
                        Some(Facility::Source) => AudioRoute::Send,
                        _ => return,
                    };
                    pending.borrow_mut().push((route, index));
                }
            })));
        let subscribed = Rc::new(Cell::new(false));
        let result = Rc::clone(&subscribed);
        let operation = self.context.subscribe(
            InterestMaskSet::SINK | InterestMaskSet::SOURCE | InterestMaskSet::SINK_INPUT,
            move |ok| result.set(ok),
        );
        self.finish_cancellable(
            operation,
            Instant::now() + OPEN_TIMEOUT,
            "Watching sound devices",
            cancelled,
        )?;
        if subscribed.get() {
            Ok(removals)
        } else {
            Err(self.error("Could not watch sound devices"))
        }
    }

    /// The mixer has its own Pulse connection; it does not replace the audio
    /// engine's device subscriptions.
    pub(super) fn watch_mixer_inputs(
        &mut self,
        mut callback: impl FnMut(Option<DeviceEvent>, u32) + 'static,
    ) -> io::Result<()> {
        self.context.set_subscribe_callback(Some(Box::new(move |facility, event, index| {
            if facility == Some(Facility::SinkInput) {
                callback(event, index);
            }
        })));
        let accepted = Rc::new(Cell::new(false));
        let result = Rc::clone(&accepted);
        let operation = self.context.subscribe(InterestMaskSet::SINK_INPUT, move |ok| {
            result.set(ok);
        });
        self.finish(operation, Instant::now() + OPEN_TIMEOUT, "Watching playback streams")?;
        if accepted.get() {
            Ok(())
        } else {
            Err(self.error("Could not watch playback streams"))
        }
    }

    pub(super) fn watch_mixer_wake(
        &mut self,
        fd: i32,
        mut callback: impl FnMut() + 'static,
    ) -> io::Result<libpulse_binding::mainloop::events::io::IoEvent<
        <Mainloop as libpulse_binding::mainloop::api::Mainloop>::MI,
    >> {
        use libpulse_binding::mainloop::{api::Mainloop as _, events::io::FlagSet};
        self.mainloop.new_io_event(
            fd,
            FlagSet::INPUT | FlagSet::HANGUP | FlagSet::ERROR,
            Box::new(move |_, _, _| callback()),
        ).ok_or_else(|| self.error("Could not watch mixer wake"))
    }

    pub(super) fn wait_mixer_event(&mut self) -> io::Result<()> {
        self.mainloop
            .prepare(None)
            .and_then(|()| self.mainloop.poll())
            .and_then(|_| self.mainloop.dispatch())
            .map_err(|_| self.error("Sound event loop failed"))?;
        if self.context.get_state() == context::State::Ready {
            Ok(())
        } else {
            Err(self.error("Playback stream monitor disconnected"))
        }
    }

    pub(super) fn finish<C: ?Sized>(
        &mut self,
        operation: Operation<C>,
        end: Instant,
        stage: &str,
    ) -> io::Result<()> {
        self.finish_cancellable(operation, end, stage, &|| false)
    }

    pub(super) fn finish_cancellable<C: ?Sized>(
        &mut self,
        mut operation: Operation<C>,
        end: Instant,
        stage: &str,
        cancelled: &impl Fn() -> bool,
    ) -> io::Result<()> {
        let timeout = format!("{stage} timed out");
        while operation.get_state() == OperationState::Running {
            if let Err(error) = self.wait(end, cancelled, &timeout) {
                operation.cancel();
                return Err(error);
            }
            if self.context.get_state() != context::State::Ready {
                operation.cancel();
                return Err(self.error(&format!(
                    "{stage} failed because the sound server disconnected"
                )));
            }
        }
        if operation.get_state() == OperationState::Done {
            Ok(())
        } else {
            Err(self.error(&format!("{stage} was cancelled")))
        }
    }

    fn wait(
        &mut self,
        end: Instant,
        cancelled: &impl Fn() -> bool,
        timeout: &str,
    ) -> io::Result<()> {
        wait_for_pulse_open(end, cancelled, timeout, || self.pump(10_000))
    }

    fn pump(&mut self, wait_us: u64) -> io::Result<()> {
        self.dispatch(wait_us)?;
        self.retiring.reap();
        Ok(())
    }

    fn dispatch(&mut self, wait_us: u64) -> io::Result<u32> {
        self.mainloop
            .prepare(Some(MicroSeconds(wait_us)))
            .and_then(|()| self.mainloop.poll())
            .and_then(|_| self.mainloop.dispatch())
            .map_err(|_| self.error("Sound event loop failed"))
    }

    pub(super) fn error(&self, stage: &str) -> io::Error {
        context_error(&self.context, stage)
    }

    fn open(
        &mut self,
        device: &Device,
        with_playback: bool,
        monitor_activity: MonitorActivity,
        monitor_index: Option<u32>,
        cancelled: &impl Fn() -> bool,
    ) -> io::Result<SoundStream> {
        Self::open_stream(
            &mut self.context,
            device,
            with_playback,
            monitor_activity,
            monitor_index,
            None,
            cancelled,
        )
    }

    fn open_stream(
        context: &mut Context,
        device: &Device,
        with_playback: bool,
        monitor_activity: MonitorActivity,
        monitor_index: Option<u32>,
        input: Option<u32>,
        cancelled: &impl Fn() -> bool,
    ) -> io::Result<SoundStream> {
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
        let managed_monitor = monitor_index.is_some();
        if cancelled() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "Audio opening interrupted",
            ));
        }
        // A shared monitor is forbidden during peer playback. A direct tap must
        // bind its individual sink input before connecting to that monitor.
        validate_route_endpoint(device, with_playback && input.is_none(), managed_monitor)?;
        let mut stream = if playback {
            let mut props = libpulse_binding::proplist::Proplist::new().ok_or_else(|| {
                context_error(context, "Could not identify the VOW playback stream")
            })?;
            props
                .set_str("vow.managed", "voiceover-wifi")
                .map_err(|_| {
                    context_error(context, "Could not identify the VOW playback stream")
                })?;
            Stream::new_with_proplist(context, title, &spec, None, &mut props)
        } else {
            Stream::new(context, title, &spec, None)
        }
        .ok_or_else(|| context_error(context, "Could not create the audio stream"))?;
        if let Some(input) = input {
            stream.set_monitor_stream(input).map_err(|_| {
                context_error(context, "Could not isolate the local playback stream")
            })?;
        }
        let flags = stream_flags(device.kind, managed_monitor, monitor_activity);
        // Request packet-aligned periods. Pulse may negotiate larger values.
        let attributes = BufferAttr {
            maxlength: if playback {
                (16 * PACKET_BYTES) as u32
            } else {
                CAPTURE_MAX_BYTES as u32
            },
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
        connected.map_err(|_| context_error(context, stage))?;
        let presentation = Presentation::new(&mut stream, playback);
        Ok(SoundStream {
            stream,
            device: device.clone(),
            stage,
            monitor_index,
            presentation,
            capture_wait: CaptureWait::Ready,
            capture_last_poll: None,
            capture_fragment_offset: 0,
            capture_cursor: CaptureCursor::default(),
            playback_started: false,
            playback_startup: None,
        })
    }

    fn ready(&self, sound: Option<&SoundStream>) -> io::Result<bool> {
        let Some(sound) = sound else { return Ok(true) };
        match sound.stream.get_state() {
            State::Ready => {
                if sound.stream.get_device_name().as_deref() == Some(sound.device.name.as_str())
                    && sound
                        .monitor_index
                        .is_none_or(|id| sound.stream.get_device_index() == Some(id))
                {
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

fn context_error(context: &Context, stage: &str) -> io::Error {
    let errno = context.errno();
    match errno.to_string().filter(|_| errno.0 != 0) {
        Some(detail) => io::Error::other(format!("{stage} ({detail})")),
        None => io::Error::other(stage.to_owned()),
    }
}

pub(crate) const PEER_OUTPUT_GUIDANCE: &str = "Choose a different output for peer audio.";
pub(crate) const DESKTOP_AUDIO_GUIDANCE: &str =
    "Route local apps to VOW to capture desktop audio while playing peer audio.";

fn validate_route_endpoint(
    device: &Device,
    with_playback: bool,
    managed_monitor: bool,
) -> io::Result<()> {
    // The VOW sink carries local program audio only. Keep peer playback on a
    // different sink and never record a mixed output when playing peer audio.
    if device.kind == DeviceKind::Output && device.name == crate::virtual_audio::SINK_NAME {
        return Err(io::Error::other(PEER_OUTPUT_GUIDANCE));
    }
    if with_playback && device.kind == DeviceKind::Monitor && !managed_monitor {
        return Err(io::Error::other(DESKTOP_AUDIO_GUIDANCE));
    }
    Ok(())
}

fn stream_flags(
    kind: DeviceKind,
    managed_monitor: bool,
    monitor_activity: MonitorActivity,
) -> FlagSet {
    let mut flags = FlagSet::DONT_MOVE;
    if kind == DeviceKind::Monitor {
        if managed_monitor {
            // Only VOW's private sink may follow the latency of its capture client.
            flags |= FlagSet::ADJUST_LATENCY;
        } else if monitor_activity == MonitorActivity::FollowOutput {
            // Follow existing playback without keeping its physical sink awake.
            flags |= FlagSet::DONT_INHIBIT_AUTO_SUSPEND;
        }
    }
    flags
}

struct SoundStream {
    stream: Stream,
    device: Device,
    stage: &'static str,
    monitor_index: Option<u32>,
    presentation: Presentation,
    capture_wait: CaptureWait,
    capture_last_poll: Option<Instant>,
    // Bytes already delivered from the current Pulse read index.
    capture_fragment_offset: usize,
    capture_cursor: CaptureCursor,
    playback_started: bool,
    playback_startup: Option<airbridge_core::PlaybackStartup>,
}

// The native cursor can expose a loss or rewind. Some providers also drop PCM
// before advancing that cursor, so agreement supplies no proof of continuity.
#[derive(Default)]
struct CaptureCursor {
    epoch: u64,
    peek_base: Option<i64>,
    previously_anchored: bool,
    interrupted: bool,
}

impl CaptureCursor {
    fn observe(&mut self, epoch: u64, peek_base: Option<i64>) {
        if self.epoch != epoch || self.peek_base.is_some() && self.peek_base != peek_base {
            self.interrupted = true;
        }
        self.epoch = epoch;
        self.previously_anchored |= peek_base.is_some();
        self.peek_base = peek_base;
    }

    fn before_block(&mut self, unreliable: bool) -> bool {
        let unreliable = unreliable || self.previously_anchored && self.peek_base.is_none();
        let interrupted = self.interrupted || unreliable;
        self.interrupted = unreliable;
        interrupted
    }

    fn discarded(&mut self, bytes: usize) {
        // PA advances the pinned base only after the entire peek is discarded.
        self.peek_base = self
            .peek_base
            .and_then(|base| base.checked_add(i64::try_from(bytes).ok()?));
    }
}

const CAPTURE_RETRY_COOLDOWN: Duration = Duration::from_millis(250);

enum CaptureWait {
    Ready,
    WaitingUntil(Instant),
    BypassUntil(Instant),
}

impl CaptureWait {
    fn defer(&mut self, now: Instant, needs_drain: bool) -> bool {
        match *self {
            Self::BypassUntil(until) if now < until => false,
            _ if !needs_drain => {
                *self = Self::Ready;
                false
            }
            Self::WaitingUntil(deadline) if now < deadline => true,
            Self::WaitingUntil(_) => {
                // The pending fragment still cannot fit after one worker poll.
                // Give sustained encoder pressure no further buffering credit.
                *self = Self::BypassUntil(now + CAPTURE_RETRY_COOLDOWN);
                false
            }
            _ => {
                *self = Self::WaitingUntil(now + Duration::from_millis(2));
                true
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CapturePath {
    Aggregate,
    Program,
    ResumedProgram,
    Standby,
}

fn submit_capture(
    session: &Session,
    signals: &Signals,
    samples: &[i16],
    stamp: Option<CaptureTiming>,
) -> usize {
    if signals.stop.load(Acquire) || signals.route_changed.load(Acquire) {
        return 0;
    }
    match stamp {
        Some(stamp) => session.push_capture_timed(samples, stamp),
        None => session.push_capture(samples),
    }
}

impl SoundStream {
    // A handoff can hold raw admissions while another stream catches up. Observe
    // any newly reported break even when that next fragment will never be sent.
    fn capture_discontinuity(&mut self) -> bool {
        self.observe_capture_cursor();
        self.capture_cursor.interrupted |= self
            .capture_last_poll
            .is_some_and(|last| last.elapsed() >= CAPTURE_STORAGE_TIME)
            || match self.stream.peek() {
                Ok(PeekResult::Empty) => false,
                Ok(PeekResult::Data(bytes)) => bytes.len() % FRAME_BYTES != 0,
                Ok(PeekResult::Hole(_)) | Err(_) => true,
            };
        self.capture_cursor.interrupted
    }

    fn observe_capture_cursor(&mut self) -> Option<i64> {
        let base = Presentation::capture_read_index(&mut self.stream);
        self.capture_cursor
            .observe(self.presentation.capture_epoch(), base);
        base
    }

    fn capture(&mut self, session: &Session, signals: &Signals) -> Result<(), &'static str> {
        self.capture_to(
            session,
            signals,
            CapturePath::Aggregate,
            |samples, stamp, _| submit_capture(session, signals, samples, stamp),
        )
    }

    fn capture_to(
        &mut self,
        session: &Session,
        signals: &Signals,
        path: CapturePath,
        mut push: impl FnMut(&mut [i16], Option<airbridge_core::CaptureTiming>, bool) -> usize,
    ) -> Result<(), &'static str> {
        // This method is polled even when the provider has no audio ready. A gap
        // longer than its recording window means a stalled worker, not a big graph
        // period. Drain the existing backlog without adding another grace period.
        let now = Instant::now();
        let stalled = self
            .capture_last_poll
            .replace(now)
            .is_some_and(|previous| now.duration_since(previous) >= CAPTURE_STORAGE_TIME);
        if stalled {
            self.capture_cursor.interrupted = true;
            self.capture_wait = CaptureWait::BypassUntil(now + CAPTURE_RETRY_COOLDOWN);
        }
        self.presentation
            .poll_scoped(&mut self.stream, session, path == CapturePath::Aggregate);
        let mut budget = CAPTURE_LIMIT;
        // A pre-opened recorder may already own a complete short cue when its
        // uncork is verified. Pulse can expose it as many small fragments.
        let peeks = if path == CapturePath::ResumedProgram { 64 } else { 8 };
        for _ in 0..peeks {
            let base = self.observe_capture_cursor();
            let fragment = self.stream.peek().map_err(|_| {
                self.capture_cursor.interrupted = true;
                "Reading the selected capture source failed"
            })?;
            let (data, len) = match fragment {
                PeekResult::Empty => {
                    if matches!(self.capture_wait, CaptureWait::WaitingUntil(_)) {
                        self.capture_wait = CaptureWait::Ready;
                    }
                    break;
                }
                PeekResult::Hole(len) => (None, len),
                PeekResult::Data(bytes) => (Some(bytes), bytes.len()),
            };
            let aligned = len - len % FRAME_BYTES;
            // Data stays pinned until discard. A hole can be split by a later Pulse
            // write, so an already-delivered prefix can span more than one peek.
            let carried = self.capture_fragment_offset.saturating_sub(aligned);
            let previous = self.capture_fragment_offset.min(aligned);
            let start = if !stalled {
                previous
            } else if previous != 0 {
                // A partially read fragment predates the worker stall.
                aligned
            } else {
                // On resuming, favor the recent end of an oversized backlog.
                aligned.saturating_sub(budget)
            };
            let unreliable = data.is_none() || aligned != len;
            self.capture_cursor.interrupted |= unreliable || start != previous;
            let mut consumed = start;
            let mut dropped = (start - previous) / FRAME_BYTES;
            let limit = aligned.min(start + budget);
            let fragment_timing = data
                .and(base)
                .and_then(|index| self.presentation.capture_fragment(index));
            let mut measured = false;
            let mut samples = [0i16; PACKET_SAMPLES];
            for offset in (start..limit).step_by(PACKET_BYTES) {
                // A provider can offer several ordinary fragments in a single peek.
                // Give the encoder the same bounded drain opportunity in either shape.
                let next = (limit - offset).min(TARGET_PACKETS * PACKET_BYTES);
                if path == CapturePath::Aggregate
                    && self.capture_wait.defer(
                        now,
                        session.capture_fragment_needs_drain(next / size_of::<i16>()),
                    )
                {
                    break;
                }
                let end = (offset + PACKET_BYTES).min(limit);
                let count = (end - offset) / size_of::<i16>();
                if let Some(bytes) = data {
                    let (pairs, _) = bytes[offset..end].as_chunks::<2>();
                    for (sample, pair) in samples.iter_mut().zip(pairs) {
                        *sample = i16::from_le_bytes(*pair);
                    }
                }
                let interrupted = self.capture_cursor.before_block(unreliable);
                let accepted = if let Some((fragment, stamp)) = fragment_timing
                    .as_ref()
                    .and_then(|fragment| fragment.stamp(offset).map(|stamp| (fragment, stamp)))
                {
                    let accepted = push(&mut samples[..count], Some(stamp), interrupted);
                    if !measured && accepted > 0 {
                        self.presentation.record_capture_delivery(
                            fragment,
                            stamp,
                            aligned / FRAME_BYTES,
                        );
                        measured = true;
                    }
                    accepted
                } else {
                    push(&mut samples[..count], None, interrupted)
                };
                self.capture_cursor.interrupted |= accepted != count;
                dropped += count.saturating_sub(accepted) / CHANNELS;
                consumed = end;
            }
            if data.is_none() && path != CapturePath::Standby {
                signals
                    .capture_hole_frames
                    .fetch_add(((consumed - previous) / FRAME_BYTES) as u64, Relaxed);
            }
            if dropped != 0 && path != CapturePath::Standby {
                signals.dropped_frames.fetch_add(dropped as u64, Relaxed);
            }
            if consumed < aligned {
                self.capture_fragment_offset = consumed;
                break;
            }
            self.capture_fragment_offset = carried;
            self.stream.discard().map_err(|_| {
                self.capture_cursor.interrupted = true;
                "Releasing a capture buffer failed"
            })?;
            self.capture_cursor.discarded(len);
            budget -= consumed - start;
            if budget == 0 {
                break;
            }
        }
        Ok(())
    }

    fn playback(
        &mut self,
        session: &Session,
        preroll: &mut Option<airbridge_core::PlaybackPreroll>,
        current: impl Fn(airbridge_core::PlaybackTiming) -> bool,
    ) -> Result<(), &'static str> {
        self.playback_startup
            .get_or_insert_with(|| session.begin_playback_startup());
        self.presentation.poll(&mut self.stream, session);
        let writable = self
            .stream
            .writable_size()
            .ok_or("Reading the output buffer size failed")?
            .min(PLAYBACK_BATCH);
        let aligned = writable - writable % FRAME_BYTES;
        if let Some(opening) = preroll.as_mut() {
            if aligned == 0 {
                if !self.playback_started {
                    opening.maintain();
                } else if let Some(startup) = self.playback_startup.as_mut() {
                    // Silent native priming is not source-backed playback.
                    startup.maintain(opening);
                }
                return Ok(());
            }
            // Keep a short sound through normal priming, and recheck its age after a stall.
            if !opening.prepare_callback(aligned / FRAME_BYTES) {
                return Ok(());
            }
        }
        let mut samples = [0i16; PACKET_SAMPLES];
        let mut bytes = [0u8; PACKET_BYTES];
        let mut remaining = aligned / FRAME_BYTES;
        while remaining != 0 {
            let frames = session.playback_write_frames(remaining.min(PACKET_FRAMES));
            let len = frames * FRAME_BYTES;
            let timing = session.pull_playback_timed(&mut samples[..len / size_of::<i16>()]);
            let has_source_audio = timing.samples > 0;
            let (pairs, _) = bytes[..len].as_chunks_mut::<2>();
            for (target, sample) in pairs.iter_mut().zip(&samples) {
                *target = sample.to_le_bytes();
            }
            let startup = &mut self.playback_startup;
            let (submitted, marker) = submit_native_write(
                timing.samples,
                || {
                    if let Some(startup) = startup.as_mut() {
                        startup.retire();
                    }
                },
                || {
                    let marker = self
                        .presentation
                        .write_marker(&mut self.stream, timing, len);
                    if !current(timing) {
                        return Ok((false, None));
                    }
                    self.stream
                        .write_copy(&bytes[..len], 0, SeekMode::Relative)
                        .map_err(|_| "Writing to the selected output failed")?;
                    Ok::<_, &'static str>((true, marker))
                },
            )?;
            if !submitted {
                return Ok(());
            }
            remaining -= frames;
            self.playback_started = true;
            if has_source_audio {
                *preroll = None;
            } else if let (Some(startup), Some(opening)) =
                (self.playback_startup.as_mut(), preroll.as_mut())
            {
                // Retry after contention or peer reset only with another
                // successful silent write from this actual native stream.
                startup.arm(opening, timing);
            }
            if let Some(marker) = marker {
                self.presentation.submitted(marker);
            }
        }
        Ok(())
    }
}

// Source-backed samples can be silent or partial. Close only the new native
// maintenance authority before a fallible write; preserve preroll error handling.
fn submit_native_write<R, E>(
    source_samples: usize,
    retire: impl FnOnce(),
    write: impl FnOnce() -> Result<R, E>,
) -> Result<R, E> {
    if source_samples != 0 {
        retire();
    }
    write()
}

impl Drop for SoundStream {
    fn drop(&mut self) {
        if let Some(startup) = self.playback_startup.as_mut() {
            startup.retire();
        }
        // Stream's own disconnect can be asynchronous, and an opening stream can still be
        // owned by the native client. Clear our callbacks before releasing their Rust storage.
        self.presentation.detach(&mut self.stream);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn selected_playback() -> Signals {
        Signals::new(
            Route {
                capture: None,
                playback: Some(Device {
                    name: "test-speaker".into(),
                    label: "Test speaker".into(),
                    kind: DeviceKind::Output,
                    is_default: false,
                }),
            },
            None,
        )
    }

    #[test]
    fn pulse_open_cancelled_before_rebind_retries_same_worker_route() {
        let signals = selected_playback();
        let bound = Cell::new(true);
        let cancelled = || !bound.get() || signals.stop.load(Acquire);
        let mut attempts = 0;
        run_audio_worker(&signals, &cancelled, || {
            attempts += 1;
            assert_eq!(signals.take_route().0.playback.unwrap().name, "test-speaker");
            assert!(matches!(signals.control.lock().unwrap().playback, EndpointStatus::Opening));
            if attempts == 1 {
                bound.set(false);
                let result = wait_for_pulse_open(Instant::now(), &cancelled, "test", || {
                    panic!("cancelled opening must skip the Pulse pump")
                });
                assert_eq!(result.as_ref().unwrap_err().kind(), io::ErrorKind::Interrupted);
                bound.set(true);
                assert!(!cancelled());
                result
            } else {
                signals.stop.store(true, Release);
                Ok(())
            }
        })
        .unwrap();
        assert_eq!(attempts, 2);
    }

    #[test]
    fn pulse_open_cancelled_by_stop_exits_worker_without_retry() {
        let signals = selected_playback();
        let cancelled = || signals.stop.load(Acquire);
        let mut attempts = 0;
        run_audio_worker(&signals, &cancelled, || {
            attempts += 1;
            signals.stop.store(true, Release);
            wait_for_pulse_open(Instant::now(), &cancelled, "test", || {
                panic!("stopped worker must skip the Pulse pump")
            })
        })
        .unwrap();
        assert_eq!(attempts, 1);
        assert!(matches!(signals.control.lock().unwrap().playback, EndpointStatus::Opening));
    }

    #[test]
    fn pulse_worker_reports_native_errors_even_with_interrupted_kind() {
        for kind in [io::ErrorKind::Other, io::ErrorKind::Interrupted] {
            let signals = selected_playback();
            let mut attempts = 0;
            let error = run_audio_worker(&signals, || false, || {
                attempts += 1;
                assert_eq!(attempts, 1, "native failure must not retry");
                wait_for_pulse_open(Instant::now() + OPEN_TIMEOUT, &|| false, "test", || {
                    Err(io::Error::new(kind, "native audio failed"))
                })
            })
            .unwrap_err();
            assert_eq!(error.kind(), kind);
            let control = signals.control.lock().unwrap();
            assert!(matches!(&control.playback, EndpointStatus::Failed(message)
                if message == "native audio failed"));
        }
    }

    #[test]
    fn source_backed_write_closes_native_startup_before_submission_can_fail() {
        // A partial stereo source frame also owns the timeline when PCM is silent.
        for succeeds in [false, true] {
            let retired = Cell::new(false);
            let result = submit_native_write(
                CHANNELS,
                || retired.set(true),
                || {
                    assert!(retired.get(), "retire before native submission");
                    if succeeds {
                        Ok(())
                    } else {
                        Err("native write failed")
                    }
                },
            );
            assert_eq!(result.is_ok(), succeeds);
            assert!(retired.get());
        }
    }

    #[test]
    fn zero_source_native_write_preserves_startup_and_propagates_failure() {
        for succeeds in [false, true] {
            let retired = Cell::new(false);
            let result = submit_native_write(
                0,
                || retired.set(true),
                || {
                    assert!(!retired.get());
                    if succeeds {
                        Ok(())
                    } else {
                        Err("native write failed")
                    }
                },
            );
            assert_eq!(result.is_ok(), succeeds);
            assert!(!retired.get());
            // Production returns on Err before a successful-silence arm.
        }
    }

    #[test]
    fn capture_route_revocation_survives_a_coalesced_disable_and_enable() {
        let input = Device {
            name: "microphone".into(),
            label: "Microphone".into(),
            kind: DeviceKind::Input,
            is_default: true,
        };
        let send = Route { capture: Some(input), playback: None };
        let signals = Arc::new(Signals::new(Route::default(), None));
        let worker = Worker { signals: Arc::clone(&signals), thread: None };
        worker.set_route(send.clone(), || panic!("idle capture has no incumbent"));
        assert!(signals.take_route() == (send.clone(), false, false));
        let mut revoked = false;
        worker.set_route(Route::default(), || revoked = true);
        worker.set_route(send.clone(), || panic!("there is only one incumbent"));
        assert!(revoked);
        assert!(signals.take_route() == (send, true, false));
        assert!(!signals.take_route().1);
    }

    #[test]
    fn coalesced_output_off_and_on_cannot_reactivate_the_revoked_native_owner() {
        let session = Session::start(airbridge_core::Config {
            bind: "127.0.0.1:0".parse().unwrap(),
            mode: airbridge_core::Mode::Host,
            key: airbridge_core::PairingKey::generate().unwrap(),
        }).unwrap();
        session.enable_same_socket_continuation();
        let route = Route {
            capture: None,
            playback: Some(Device {
                name: "speaker".into(), label: "Speaker".into(),
                kind: DeviceKind::Output, is_default: false,
            }),
        };
        let signals = Arc::new(Signals::new(route.clone(), None));
        let worker = Worker { signals: Arc::clone(&signals), thread: None };
        let old = signals.start_playback_owner(&session).unwrap();
        assert!(old.allows_handoff());
        worker.set_route(Route::default(), || unreachable!());
        worker.set_route(route.clone(), || unreachable!());
        assert!(signals.start_playback_owner(&session).is_none());
        old.activate();
        assert!(!old.allows_handoff());
        assert!(signals.take_route() == (route, false, true));
        let successor = signals.start_playback_owner(&session).unwrap();
        old.revoke();
        assert!(successor.allows_handoff());
        drop(worker);
        assert!(!successor.allows_handoff());
    }

    #[test]
    fn endpoint_wake_follows_only_current_settled_route_edges() {
        use std::io::Read;

        let output = Device {
            name: "speaker".into(),
            label: "Speaker".into(),
            kind: DeviceKind::Output,
            is_default: true,
        };
        let route = Route {
            capture: None,
            playback: Some(output.clone()),
        };
        let (wake, mut events) = crate::wake::Wake::pair().unwrap();
        let mut expect_wake = |expected| {
            let mut bytes = [0; 8];
            if expected {
                assert_eq!(events.read(&mut bytes).unwrap(), 1);
            } else {
                assert_eq!(
                    events.read(&mut bytes).unwrap_err().kind(),
                    io::ErrorKind::WouldBlock
                );
            }
        };
        let signals = Arc::new(Signals::new(route.clone(), Some(wake)));
        let worker = Worker {
            signals: Arc::clone(&signals),
            thread: None,
        };
        let capture = Endpoint::new(None);
        let mut playback = Endpoint::new(Some(output));
        signals.publish(&capture, &playback);
        expect_wake(false);

        playback.status = EndpointStatus::Running;
        signals.publish(&capture, &playback);
        assert!(worker.route_running(AudioRoute::Receive));
        expect_wake(true);
        signals.publish(&capture, &playback);
        expect_wake(false);

        // The device has the original name again; an observation made before
        // the worker consumed the edit cannot settle the latest request.
        worker.set_route(Route::default(), || {});
        worker.set_route(route.clone(), || {});
        signals.publish(&capture, &playback);
        assert!(!worker.route_running(AudioRoute::Receive));
        expect_wake(false);
        // Removing playback must retire the old endpoint even when the same
        // device is requested again before the worker consumes either change.
        assert!(signals.take_route() == (route.clone(), false, true));
        assert!(signals.take_route() == (route, false, false));
        signals.publish(&capture, &playback);
        assert!(worker.route_running(AudioRoute::Receive));
        expect_wake(true);

        playback.status = EndpointStatus::Failed("unavailable".into());
        signals.publish(&capture, &playback);
        assert!(worker.route_failed(AudioRoute::Receive));
        expect_wake(true);
        playback.status = EndpointStatus::Failed("still unavailable".into());
        signals.publish(&capture, &playback);
        expect_wake(false);
        signals.reset_status();
        signals.fail_selected(&io::Error::other("audio worker stopped"));
        assert!(worker.route_failed(AudioRoute::Receive));
        assert!(!worker.route_failed(AudioRoute::Send));
        expect_wake(true);
    }

    #[test]
    fn a_split_peek_advances_the_native_cursor_only_on_discard() {
        let mut cursor = CaptureCursor::default();
        cursor.observe(0, Some(1024));
        assert!(!cursor.before_block(false));
        cursor.observe(0, Some(1024));
        assert!(!cursor.before_block(false));
        cursor.discarded(512);
        cursor.observe(0, Some(1536));
        assert!(!cursor.before_block(false));
        cursor.discarded(64);
        cursor.observe(0, Some(1536));
        assert!(cursor.before_block(false), "provider rewound by 64 bytes");
        cursor.discarded(64);
        cursor.observe(0, Some(1604));
        assert!(cursor.before_block(false), "provider skipped one frame");
        cursor.observe(1, Some(1604));
        assert!(cursor.before_block(false), "native route epoch changed");
        assert!(!cursor.before_block(false));
    }

    #[test]
    fn capture_holes_and_lost_cursor_observations_break_handoff_history() {
        let mut cursor = CaptureCursor::default();
        cursor.observe(0, None);
        assert!(!cursor.before_block(false), "untimed startup");
        cursor.observe(0, Some(12));
        assert!(!cursor.before_block(false));
        assert!(cursor.before_block(true), "first hole packet");
        assert!(cursor.before_block(true), "another synthetic packet");
        assert!(cursor.before_block(false), "first real packet after hole");
        assert!(!cursor.before_block(false));
        cursor.observe(0, None);
        assert!(cursor.interrupted, "live check before any additional read");
        assert!(cursor.before_block(false));
        assert!(cursor.before_block(false));
        cursor.observe(0, Some(1000));
        assert!(
            cursor.before_block(false),
            "fresh cursor after unknown data"
        );
        assert!(!cursor.before_block(false));
    }

    #[test]
    fn a_short_sound_needs_no_standby_recorders_and_quiet_releases_history() {
        let mut share = ActiveCapture::default();
        let now = Instant::now();
        let silence = [0; PACKET_SAMPLES];
        let note = [301; PACKET_SAMPLES];
        share.observe(&silence, silence.len(), None, false, now);
        assert!(share.history.is_none());
        share.observe(&note, note.len(), None, false, now);
        assert!(!share.wants_recorders());
        for _ in 1..8 {
            share.observe(&note, note.len(), None, false, now);
        }
        assert!(share.wants_recorders());
        assert!(!share.expire(now + CAPTURE_STORAGE_TIME / 2));
        assert!(share.expire(now + CAPTURE_STORAGE_TIME));
        assert!(!share.wants_recorders());
        assert!(share.history.is_none());
    }

    #[test]
    fn cancelled_receive_keeps_the_same_monitors_raw_cut_without_another_read() {
        let now = Instant::now();
        let mut history = capture_handoff::CaptureHandoff::default();
        history.record_sent(&[43, -43], None);
        history.record_isolated(&[45, -45], None);
        let transfer = ProgramTransfer {
            history,
            deadline: now + HANDOFF_LIMIT,
            hold_until: None,
        };
        let sharing = transfer.resume_monitor(now);
        assert_eq!(sharing.history.as_ref().unwrap().history_lengths(), (1, 0));
        assert_eq!(sharing.last_signal, Some(now));
        let mut programs = None;
        assert!(sharing.transfer(&mut programs).is_none());
        assert!(programs.is_some());
    }

    #[test]
    fn reserved_output_cannot_enter_an_ordinary_program_handoff() {
        let mut device = Device {
            name: crate::virtual_audio::MONITOR_NAME.to_owned(),
            label: "Desktop".to_owned(),
            kind: DeviceKind::Monitor,
            is_default: true,
        };
        assert!(!program_monitor(&device));
        device.name = "vow_test.monitor".to_owned();
        assert!(program_monitor(&device));
        device.kind = DeviceKind::Input;
        assert!(!program_monitor(&device));
    }

    #[test]
    fn a_missing_playback_sample_omits_the_previous_sink() {
        let row = StageDiagnostics::default().to_string();
        assert!(row.contains("pulse_playback_sink_index=-1 pulse_playback_sink_family=unknown"));
    }

    #[test]
    fn a_slow_encoder_exhausts_the_retry_budget_across_short_fragments() {
        let start = Instant::now();
        let mut wait = CaptureWait::Ready;
        assert!(wait.defer(start, true));
        assert!(wait.defer(start + Duration::from_millis(1), true));
        assert!(!wait.defer(start + Duration::from_millis(2), true));
        assert!(!wait.defer(start + Duration::from_millis(10), false));
        assert!(!wait.defer(start + Duration::from_millis(140), true));
        assert!(wait.defer(start + Duration::from_millis(252), true));
        assert!(!wait.defer(start + Duration::from_millis(253), false));
        assert!(wait.defer(start + Duration::from_millis(254), true));
    }

    #[test]
    fn only_the_managed_monitor_can_adjust_device_latency() {
        let normal = MonitorActivity::FollowOutput;
        let wake = MonitorActivity::AllowWake;
        let shared = stream_flags(DeviceKind::Monitor, false, normal);
        assert!(shared.contains(FlagSet::DONT_INHIBIT_AUTO_SUSPEND));
        assert!(!shared.contains(FlagSet::ADJUST_LATENCY));
        let active = stream_flags(DeviceKind::Monitor, false, wake);
        assert_eq!(active, shared - FlagSet::DONT_INHIBIT_AUTO_SUSPEND);
        assert_eq!(active, FlagSet::DONT_MOVE);
        for activity in [normal, wake] {
            assert_eq!(
                stream_flags(DeviceKind::Monitor, true, activity),
                FlagSet::DONT_MOVE | FlagSet::ADJUST_LATENCY
            );
            for kind in [DeviceKind::Input, DeviceKind::Output] {
                assert_eq!(stream_flags(kind, false, activity), FlagSet::DONT_MOVE);
            }
        }
    }

    #[test]
    fn only_a_selected_send_only_output_monitor_can_wake_after_a_timeout() {
        let follow = MonitorActivity::FollowOutput;
        let monitor = Device {
            name: "test.monitor".into(),
            label: "Test output".into(),
            kind: DeviceKind::Monitor,
            is_default: true,
        };
        assert_eq!(
            follow.after_open_timeout(&monitor, false, false),
            MonitorActivity::AllowWake
        );
        assert_eq!(follow.after_open_timeout(&monitor, true, false), follow);
        assert_eq!(follow.after_open_timeout(&monitor, false, true), follow);
        let mut alternate = monitor.clone();
        alternate.name = crate::virtual_audio::MONITOR_NAME.into();
        assert_eq!(follow.after_open_timeout(&alternate, false, false), follow);
        alternate.name = "other.monitor".into();
        for kind in [DeviceKind::Input, DeviceKind::Output] {
            alternate.kind = kind;
            assert_eq!(follow.after_open_timeout(&alternate, false, false), follow);
        }

        let mut endpoint = Endpoint::new(Some(monitor.clone()));
        let mut retiring = RetiringStreams::default();
        endpoint.monitor_activity = MonitorActivity::AllowWake;
        assert!(!endpoint.select(Some(monitor), &mut retiring));
        assert_eq!(endpoint.monitor_activity, MonitorActivity::AllowWake);
        assert!(endpoint.select(Some(alternate), &mut retiring));
        assert_eq!(endpoint.monitor_activity, follow);
    }

    #[test]
    fn duplex_only_records_the_managed_monitor_and_never_plays_into_vow() {
        let mut endpoint = Device {
            name: crate::virtual_audio::MONITOR_NAME.into(),
            label: "VOW".into(),
            kind: DeviceKind::Monitor,
            is_default: false,
        };
        assert!(validate_route_endpoint(&endpoint, true, true).is_ok());
        assert!(validate_route_endpoint(&endpoint, true, false).is_err());
        assert!(validate_route_endpoint(&endpoint, false, false).is_ok());
        endpoint.kind = DeviceKind::Input;
        assert!(validate_route_endpoint(&endpoint, true, false).is_ok());
        endpoint.kind = DeviceKind::Output;
        endpoint.name = crate::virtual_audio::SINK_NAME.into();
        assert!(validate_route_endpoint(&endpoint, false, false).is_err());
    }

    #[test]
    #[ignore = "requires an isolated PulseAudio or PipeWire Pulse server with a vow_test null sink"]
    fn opening_audio_cancels_pending_sound_device_queries() {
        assert!(discover()
            .unwrap()
            .outputs
            .iter()
            .any(|device| device.is_default && device.name == "vow_test"));
        let mut pulse = Pulse::connect(&|| false).unwrap();

        let error = pulse.watch_device_removals(&|| true).err().unwrap();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);

        let monitor = Device {
            name: crate::virtual_audio::MONITOR_NAME.to_owned(),
            label: "VOW".to_owned(),
            kind: DeviceKind::Monitor,
            is_default: false,
        };
        let restoring_peer = Cell::new(true);
        let error = pulse
            .open(&monitor, true, MonitorActivity::FollowOutput, None, &|| {
                restoring_peer.replace(false)
            })
            .err()
            .unwrap();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        assert!(pulse.watch_device_removals(&|| false).is_ok());
    }

    #[test]
    #[ignore = "requires an isolated PulseAudio or PipeWire Pulse server with a vow_test null sink"]
    fn repeated_opening_deadlines_allow_a_fresh_sound_client() {
        let devices = discover().unwrap();
        let monitor = devices
            .captures
            .into_iter()
            .find(|device| device.is_default && device.name == "vow_test.monitor")
            .expect("run this only with the isolated vow_test sink as default");
        let output = devices
            .outputs
            .into_iter()
            .find(|device| device.is_default)
            .unwrap();
        let mut capture = Endpoint::new(Some(monitor.clone()));
        let mut playback = Endpoint::new(Some(output.clone()));
        let started = Instant::now();
        let mut retry_at = started;
        {
            let mut pulse = Pulse::connect(&|| false).unwrap();
            for missed in 1..=OPEN_FAILURES_TO_REFRESH {
                let stream = pulse
                    .open(&output, false, MonitorActivity::FollowOutput, None, &|| {
                        false
                    })
                    .unwrap();
                assert_eq!(stream.stream.get_state(), State::Creating);
                // Wait for no client-side reply, representing an exhausted opening deadline.
                playback.stream = Some(stream);
                playback.deadline = Instant::now();
                playback.drive(&mut pulse, false, &|| false, &|| false, |_| unreachable!());
                assert_eq!(playback.open_failures, missed);
                assert!(matches!(
                    &playback.status,
                    EndpointStatus::Failed(error) if error.contains("finish opening the stream")
                ));
                if missed == 1 {
                    assert!(!retry_audio_context(
                        [&capture, &playback],
                        &pulse.retiring,
                        &mut retry_at,
                        started
                    ));
                }
            }
            capture.set_status(EndpointStatus::Running);
            assert!(!retry_audio_context(
                [&capture, &playback],
                &pulse.retiring,
                &mut retry_at,
                started
            ));
            capture.set_status(EndpointStatus::Opening);
            assert!(retry_audio_context(
                [&capture, &playback],
                &pulse.retiring,
                &mut retry_at,
                started
            ));
            assert!(!retry_audio_context(
                [&capture, &playback],
                &pulse.retiring,
                &mut retry_at,
                started
            ));
        }

        let mut pulse = Pulse::connect(&|| false).unwrap();
        let mut capture = Endpoint::new(Some(monitor));
        let until = Instant::now() + OPEN_TIMEOUT;
        while capture.status != EndpointStatus::Running {
            capture.drive(&mut pulse, false, &|| false, &|| false, |_| Ok(()));
            assert!(
                Instant::now() < until,
                "the fresh client did not open capture"
            );
            pulse.pump(2_000).unwrap();
        }
        assert_eq!(capture.open_failures, 0);
    }

    #[test]
    #[ignore = "requires an isolated PulseAudio or PipeWire Pulse server with a vow_test null sink"]
    fn stalled_capture_can_wake_the_same_monitor_on_a_fresh_client() {
        let monitor = discover()
            .unwrap()
            .captures
            .into_iter()
            .find(|device| device.is_default && device.name == "vow_test.monitor")
            .expect("run this only with the isolated vow_test sink as default");
        let mut capture = Endpoint::new(Some(monitor.clone()));
        {
            let mut pulse = Pulse::connect(&|| false).unwrap();
            let stream = pulse
                .open(&monitor, false, capture.monitor_activity, None, &|| false)
                .unwrap();
            assert_eq!(stream.stream.get_state(), State::Creating);
            capture.stream = Some(stream);
            capture.deadline = Instant::now();
            assert!(capture.drive(&mut pulse, false, &|| false, &|| false, |_| unreachable!()));
            assert_eq!(capture.monitor_activity, MonitorActivity::AllowWake);
            assert!(capture.status == EndpointStatus::Opening);
            assert!(capture.stream.is_none());
        }

        let mut pulse = Pulse::connect(&|| false).unwrap();
        let until = Instant::now() + OPEN_TIMEOUT;
        while capture.status != EndpointStatus::Running {
            capture.drive(&mut pulse, false, &|| false, &|| false, |sound| {
                assert_eq!(
                    sound.stream.get_device_name().as_deref(),
                    Some(monitor.name.as_str())
                );
                Ok(())
            });
            assert!(
                Instant::now() < until,
                "fallback did not open the exact monitor"
            );
            pulse.pump(2_000).unwrap();
        }
        assert_eq!(capture.open_failures, 0);

        assert!(!capture.drive(&mut pulse, false, &|| false, &|| true, |_| {
            panic!("a superseded capture route must not read from the monitor");
        }));
        assert!(capture.status == EndpointStatus::Running);

        assert_eq!(native_capture_count(&mut pulse, until), 1);

        capture.invalidate(&mut pulse.retiring);
        assert_eq!(capture.monitor_activity, MonitorActivity::FollowOutput);
    }

    fn native_capture_count(pulse: &mut Pulse, deadline: Instant) -> u32 {
        let outputs = Rc::new(Cell::new(0));
        let observed = Rc::clone(&outputs);
        let operation = pulse
            .context
            .introspect()
            .get_source_output_info_list(move |entry| {
                if let ListResult::Item(info) = entry {
                    if info.name.as_deref() == Some("VOW Desktop Capture") {
                        observed.set(observed.get() + 1);
                    }
                }
            });
        pulse
            .finish(
                operation,
                deadline,
                "Checking the number of open capture streams",
            )
            .unwrap();
        outputs.get()
    }

    #[test]
    #[ignore = "requires an isolated PulseAudio or PipeWire Pulse server with a vow_test null sink"]
    fn retiring_pending_capture_releases_the_native_stream_without_reopening_playback() {
        let devices = discover().unwrap();
        let monitor = devices
            .captures
            .into_iter()
            .find(|device| device.is_default && device.name == "vow_test.monitor")
            .expect("run this only with the isolated vow_test sink as default");
        let output = devices.outputs.into_iter().find(|device| device.is_default);
        let mut playback = Endpoint::new(output);
        let mut capture = Endpoint::new(Some(monitor.clone()));
        let mut pulse = Pulse::connect(&|| false).unwrap();
        let until = Instant::now() + OPEN_TIMEOUT;
        while playback.status != EndpointStatus::Running {
            assert!(Instant::now() < until, "fixture playback did not open");
            playback.drive(&mut pulse, false, &|| false, &|| false, |_| Ok(()));
            pulse.pump(2_000).unwrap();
        }
        let playback_index = playback
            .stream
            .as_ref()
            .unwrap()
            .stream
            .get_index()
            .unwrap();

        // Supersede the route as the native open starts, before processing its reply.
        let pending = Cell::new(false);
        assert!(!capture.drive(
            &mut pulse,
            false,
            &|| {
                pending.set(true);
                false
            },
            &|| pending.get(),
            |_| unreachable!(),
        ));
        assert!(capture.stream.is_none());
        assert_eq!(pulse.retiring.capture.len(), 1);

        // A second rapid route change fills the bounded retirement slots before the server replies.
        capture.drive(&mut pulse, false, &|| false, &|| false, |_| unreachable!());
        assert!(is_creating(capture.stream.as_ref().unwrap()));
        capture.select(None, &mut pulse.retiring);
        capture.select(Some(monitor), &mut pulse.retiring);
        assert_eq!(pulse.retiring.capture.len(), RETIRED_STREAMS_PER_DIRECTION);
        assert!(!capture.drive(&mut pulse, false, &|| false, &|| false, |_| unreachable!()));
        assert!(capture.stream.is_none());
        let mut retry_at = Instant::now();
        assert!(!retry_audio_context(
            [&capture, &playback],
            &pulse.retiring,
            &mut retry_at,
            Instant::now(),
        ));

        let until = Instant::now() + OPEN_TIMEOUT;
        while !pulse.retiring.capture.is_empty() {
            assert!(
                Instant::now() < until,
                "pending native capture did not retire"
            );
            pulse.pump(2_000).unwrap();
        }
        // The native disconnect reply and the provider's graph removal are asynchronous.
        while native_capture_count(&mut pulse, until) != 0 {
            assert!(
                Instant::now() < until,
                "retired capture still appears in the graph"
            );
            pulse.pump(2_000).unwrap();
        }
        while capture.status != EndpointStatus::Running {
            assert!(Instant::now() < until, "fresh capture did not open");
            capture.drive(&mut pulse, false, &|| false, &|| false, |_| Ok(()));
            pulse.pump(2_000).unwrap();
        }
        assert_eq!(native_capture_count(&mut pulse, until), 1);
        let playback = playback.stream.as_ref().unwrap();
        assert!(pulse.ready(Some(playback)).unwrap());
        assert_eq!(playback.stream.get_index(), Some(playback_index));
    }

    #[test]
    #[ignore = "requires an isolated PulseAudio or PipeWire Pulse server with a vow_test null sink"]
    fn async_opening_failures_can_refresh_without_switching_the_capture_source() {
        assert!(discover()
            .unwrap()
            .outputs
            .iter()
            .any(|device| device.is_default && device.name == "vow_test"));
        let monitor = Device {
            name: "vow_test_absent.monitor".to_owned(),
            label: "Unavailable fixture monitor".to_owned(),
            kind: DeviceKind::Monitor,
            is_default: false,
        };
        let mut pulse = Pulse::connect(&|| false).unwrap();
        let mut capture = Endpoint::new(Some(monitor.clone()));
        let playback = Endpoint::new(None);
        let mut retry_at = Instant::now();
        for failed in 1..=OPEN_FAILURES_TO_REFRESH {
            let stream = pulse
                .open(
                    &monitor,
                    false,
                    MonitorActivity::FollowOutput,
                    None,
                    &|| false,
                )
                .unwrap();
            assert_eq!(stream.stream.get_state(), State::Creating);
            let until = Instant::now() + OPEN_TIMEOUT;
            while stream.stream.get_state() == State::Creating {
                assert!(
                    Instant::now() < until,
                    "opening must fail before the deadline"
                );
                pulse.pump(2_000).unwrap();
            }
            let state = stream.stream.get_state();
            assert!(matches!(state, State::Failed | State::Ready));
            if state == State::Ready {
                // PipeWire may answer the open with its default for an unavailable target.
                assert_ne!(
                    stream.stream.get_device_name().as_deref(),
                    Some(monitor.name.as_str())
                );
            }
            capture.stream = Some(stream);
            capture.deadline = until;
            capture.drive(&mut pulse, false, &|| false, &|| false, |_| unreachable!());
            assert_eq!(capture.monitor_activity, MonitorActivity::FollowOutput);
            assert_eq!(
                capture.device.as_ref().map(|device| &device.name),
                Some(&monitor.name)
            );
            if state == State::Ready {
                assert_eq!(capture.open_failures, 0);
                assert!(matches!(
                    &capture.status,
                    EndpointStatus::Failed(error)
                        if error == "The sound server changed the selected audio route"
                ));
                assert!(!retry_audio_context(
                    [&capture, &playback],
                    &pulse.retiring,
                    &mut retry_at,
                    Instant::now()
                ));
                continue;
            }
            assert_eq!(capture.open_failures, failed);
            assert!(matches!(
                &capture.status,
                EndpointStatus::Failed(error)
                    if error.starts_with("Could not open the selected capture source")
                        && !error.contains("finish opening the stream")
            ));
            assert_eq!(
                retry_audio_context(
                    [&capture, &playback],
                    &pulse.retiring,
                    &mut retry_at,
                    Instant::now(),
                ),
                failed == OPEN_FAILURES_TO_REFRESH
            );
        }
    }

    #[test]
    #[ignore = "requires an isolated PulseAudio or PipeWire Pulse server with a vow_test null sink"]
    fn duplex_plays_only_the_peer_tone_and_sends_only_the_local_tone() {
        verify_synthetic_duplex(false);
    }

    #[test]
    #[ignore = "requires an isolated PulseAudio or PipeWire Pulse server with a vow_test null sink"]
    fn publishes_audio_capture_and_playout_times_for_the_synthetic_sink() {
        verify_synthetic_duplex(true);
    }

    #[test]
    #[ignore = "requires an isolated PipeWire Pulse server with a vow_test null sink and a large graph quantum"]
    fn captures_every_numbered_frame_across_large_graph_periods() {
        let monitor = discover()
            .unwrap()
            .captures
            .into_iter()
            .find(|device| device.is_default && device.name == "vow_test.monitor")
            .expect("run this only with the isolated vow_test sink as default");
        let mut pulse = Pulse::connect(&|| false).unwrap();
        let mut capture = pulse
            .open(
                &monitor,
                false,
                MonitorActivity::FollowOutput,
                None,
                &|| false,
            )
            .unwrap();
        let spec = Spec {
            format: Format::S16le,
            channels: CHANNELS as u8,
            rate: SAMPLE_RATE,
        };
        let mut player = Stream::new(&mut pulse.context, "Numbered frames", &spec, None).unwrap();
        // Queue the whole fixture before playback so writer starvation cannot make a false gap.
        let attr = BufferAttr {
            maxlength: SAMPLE_RATE * FRAME_BYTES as u32,
            tlength: SAMPLE_RATE * FRAME_BYTES as u32,
            prebuf: SAMPLE_RATE * FRAME_BYTES as u32 / 8,
            minreq: (4 * PACKET_BYTES) as u32,
            fragsize: u32::MAX,
        };
        player
            .connect_playback(
                Some("vow_test"),
                Some(&attr),
                FlagSet::DONT_MOVE,
                None,
                None,
            )
            .unwrap();
        let deadline = Instant::now() + OPEN_TIMEOUT;
        while !pulse.ready(Some(&capture)).unwrap() || player.get_state() != State::Ready {
            pulse
                .wait(deadline, &|| false, "opening the numbered fixture")
                .unwrap();
        }
        let expected: Vec<i16> = (1..=24_000).collect();
        // A provider may render silence for the last incomplete playback period.
        // Put numbered samples strictly inside the writer's queued sound.
        let mut bytes = vec![0; 8192 * FRAME_BYTES];
        bytes.extend(
            expected
                .iter()
                .flat_map(|id| [*id; CHANNELS])
                .flat_map(i16::to_le_bytes),
        );
        bytes.resize(bytes.len() + 8192 * FRAME_BYTES, 0);
        assert!(player.writable_size().unwrap() >= bytes.len());
        player.write_copy(&bytes, 0, SeekMode::Relative).unwrap();
        let mut received = Vec::new();
        let mut holes = 0;
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            pulse.pump(2_000).unwrap();
            loop {
                match capture.stream.peek().unwrap() {
                    PeekResult::Empty => break,
                    PeekResult::Hole(bytes) => {
                        holes += bytes / FRAME_BYTES;
                        received.resize(received.len() + bytes / FRAME_BYTES, 0);
                    }
                    PeekResult::Data(data) => received.extend(
                        data.as_chunks::<FRAME_BYTES>()
                            .0
                            .iter()
                            .map(|frame| i16::from_le_bytes([frame[0], frame[1]])),
                    ),
                }
                capture.stream.discard().unwrap();
            }
        }
        let first = received.iter().position(|&sample| sample != 0).unwrap();
        let last = received.iter().rposition(|&sample| sample != 0).unwrap();
        let actual = &received[first..=last];
        let discontinuities = actual
            .windows(2)
            .filter(|pair| pair[1] != pair[0] + 1)
            .count();
        eprintln!(
            "numbered capture: expected={} actual={} first={} last={} discontinuities={} holes={}",
            expected.len(),
            actual.len(),
            actual[0],
            actual[actual.len() - 1],
            discontinuities,
            holes
        );
        assert!(
            actual == expected,
            "the capture stream lost or modified generated frames"
        );
    }

    fn verify_synthetic_duplex(check_timing: bool) {
        use airbridge_core::{
            monotonic_ns, CaptureTiming, Config, DeviceFrameTime, Mode, PairingKey,
        };
        use std::{f32::consts::TAU, net::SocketAddr};

        const LOCAL_HZ: f32 = 550.0;
        const PEER_HZ: f32 = 1_150.0;
        let tone = |offset: usize, frequency: f32| -> [i16; PACKET_SAMPLES] {
            std::array::from_fn(|index| {
                let frame = (offset + index / CHANNELS) as f32;
                (9_000.0 * (TAU * frame * frequency / SAMPLE_RATE as f32).sin()) as i16
            })
        };
        let output = discover()
            .unwrap()
            .outputs
            .into_iter()
            .find(|device| device.is_default && device.name == "vow_test")
            .expect("run this only with the isolated vow_test sink as default");
        let _virtual_output = crate::virtual_audio::VirtualOutput::start();
        let until = Instant::now() + OPEN_TIMEOUT;
        let (capture, monitor) = loop {
            let devices = discover().unwrap();
            if devices.vow_monitor_available {
                let capture = devices.captures.iter().find(|d| d.name == "vow.monitor");
                let monitor = devices
                    .captures
                    .iter()
                    .find(|d| d.name == "vow_test.monitor");
                break (capture.unwrap().clone(), monitor.unwrap().clone());
            }
            assert!(Instant::now() < until, "VOW monitor did not appear");
            thread::sleep(Duration::from_millis(20));
        };

        let key = PairingKey::generate().unwrap();
        let duplicate: PairingKey = key.to_string().parse().unwrap();
        let bind: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let host = Arc::new(
            Session::start(Config {
                bind,
                mode: Mode::Host,
                key,
            })
            .unwrap(),
        );
        let peer = Session::start(Config {
            bind,
            mode: Mode::Join(host.local_addr()),
            key: duplicate,
        })
        .unwrap();
        let mut worker = Worker::start(
            Arc::clone(&host),
            Route {
                capture: Some(capture),
                playback: Some(output.clone()),
            },
        )
        .unwrap();
        let mut fixture = Pulse::connect(&|| false).unwrap();
        let mut heard = fixture
            .open(
                &monitor,
                false,
                MonitorActivity::FollowOutput,
                None,
                &|| false,
            )
            .unwrap();
        let until = Instant::now() + OPEN_TIMEOUT;
        while !fixture.ready(Some(&heard)).unwrap() || worker.phase() != Phase::Running {
            assert!(worker.finished_error().is_none());
            fixture
                .wait(
                    until,
                    &|| false,
                    "duplex did not start on the idle VOW sink",
                )
                .unwrap();
        }
        let spec = Spec {
            format: Format::S16le,
            channels: CHANNELS as u8,
            rate: SAMPLE_RATE,
        };
        let mut local = Stream::new(&mut fixture.context, "Program tone", &spec, None).unwrap();
        let attr = BufferAttr {
            maxlength: (160 * PACKET_BYTES) as u32,
            tlength: (40 * PACKET_BYTES) as u32,
            prebuf: (4 * PACKET_BYTES) as u32,
            minreq: (4 * PACKET_BYTES) as u32,
            fragsize: u32::MAX,
        };
        local
            .connect_playback(
                Some(crate::virtual_audio::SINK_NAME),
                Some(&attr),
                FlagSet::DONT_MOVE,
                None,
                None,
            )
            .unwrap();
        let until = Instant::now() + OPEN_TIMEOUT;
        while local.get_state() != State::Ready {
            assert!(worker.finished_error().is_none());
            fixture
                .wait(until, &|| false, "fixture streams did not start")
                .unwrap();
        }

        let start = Instant::now();
        let mut local_frame = 0;
        let mut peer_frame = 0;
        let mut remote_samples = Vec::new();
        let mut local_samples = Vec::new();
        let mut outgoing = [0; PACKET_SAMPLES];
        let mut played_by_linux = None;
        let mut captured_by_linux = None;
        let mut delivery_samples = Vec::new();
        let mut capture_buffer_frames = Vec::new();
        let mut playback_buffer_frames = None;
        // The stand-alone PulseAudio null sink can retain a long startup period before
        // its short negotiated playback windows stabilize.
        let duration = Duration::from_secs(if check_timing { 6 } else { 3 });
        while start.elapsed() < duration {
            fixture.pump(2_000).unwrap();
            assert!(worker.finished_error().is_none());
            if check_timing && start.elapsed() >= Duration::from_secs(1) {
                let stages = worker.stage_diagnostics();
                if let Some(delivery) = stages.delivery {
                    if delivery_samples
                        .last()
                        .is_none_or(|previous: &CaptureDelivery| {
                            previous.measured_ns != delivery.measured_ns
                        })
                    {
                        delivery_samples.push(delivery);
                        capture_buffer_frames
                            .extend(stages.capture.and_then(|sample| sample.frames));
                    }
                }
                playback_buffer_frames = stages
                    .playback
                    .and_then(|sample| sample.frames)
                    .or(playback_buffer_frames);
            }
            let writable = local.writable_size().unwrap_or(0).min(PLAYBACK_BATCH);
            let writable = writable - writable % FRAME_BYTES;
            for offset in (0..writable).step_by(PACKET_BYTES) {
                let len = (writable - offset).min(PACKET_BYTES);
                let pcm = tone(local_frame, LOCAL_HZ);
                let bytes: Vec<_> = pcm[..len / size_of::<i16>()]
                    .iter()
                    .flat_map(|sample| sample.to_le_bytes())
                    .collect();
                local.write_copy(&bytes, 0, SeekMode::Relative).unwrap();
                local_frame += len / FRAME_BYTES;
            }
            let due = (start.elapsed().as_secs_f64() * f64::from(SAMPLE_RATE)) as usize;
            while peer_frame + PACKET_FRAMES <= due {
                let pcm = tone(peer_frame, PEER_HZ);
                if check_timing {
                    peer.push_capture_timed(
                        &pcm,
                        CaptureTiming {
                            time_ns: monotonic_ns(),
                            uncertainty_ns: 0,
                        },
                    );
                    let timing = peer.pull_playback_timed(&mut outgoing);
                    if let Some(frame_offset) = timing.marker_frame() {
                        let stamp = DeviceFrameTime {
                            frame_offset,
                            time_ns: monotonic_ns(),
                            before_ns: 0,
                            after_ns: 0,
                        };
                        captured_by_linux = peer
                            .presentation_latency(timing, stamp)
                            .or(captured_by_linux);
                    }
                } else {
                    peer.push_capture(&pcm);
                    peer.pull_playback(&mut outgoing);
                }
                remote_samples.extend_from_slice(&outgoing);
                peer_frame += PACKET_FRAMES;
            }
            played_by_linux = host.latest_presentation_latency().or(played_by_linux);
            match heard.stream.peek().unwrap() {
                PeekResult::Empty => continue,
                PeekResult::Hole(_) => {}
                PeekResult::Data(data) => local_samples.extend(
                    data.as_chunks::<2>()
                        .0
                        .iter()
                        .copied()
                        .map(i16::from_le_bytes),
                ),
            }
            heard.stream.discard().unwrap();
        }
        assert!(discover().unwrap().outputs.contains(&output));

        if check_timing {
            eprintln!("Synthetic Linux output interval {played_by_linux:?}; capture interval {captured_by_linux:?}");
            for (endpoint, bounds) in [("output", played_by_linux), ("capture", captured_by_linux)]
            {
                let bounds =
                    bounds.unwrap_or_else(|| panic!("No timing evidence for Linux {endpoint}"));
                assert!(bounds.lower_ns <= bounds.upper_ns);
                assert!(bounds.upper_ns < 500_000_000);
            }
            assert!(host.latest_peer_presentation_latency().is_some());
            assert!(
                !delivery_samples.is_empty(),
                "No Pulse capture stage evidence"
            );
            assert!(
                !capture_buffer_frames.is_empty(),
                "No negotiated Pulse capture fragment size"
            );
            assert!(
                playback_buffer_frames.is_some(),
                "No Pulse playback stage evidence"
            );
            let percentiles = |mut values: Vec<u64>| {
                values.sort_unstable();
                [50usize, 95, 100].map(|p| values[(values.len() * p).div_ceil(100) - 1])
            };
            let fragments = percentiles(
                delivery_samples
                    .iter()
                    .map(|s| s.fragment_frames as u64)
                    .collect(),
            );
            let delivery_min = percentiles(delivery_samples.iter().map(|s| s.min_us).collect());
            let delivery_max = percentiles(delivery_samples.iter().map(|s| s.max_us).collect());
            let delivery_modeled =
                percentiles(delivery_samples.iter().map(|s| s.modeled_us).collect());
            let negotiated =
                percentiles(capture_buffer_frames.into_iter().map(u64::from).collect());
            let peer_stats = peer.stats();
            let host_stats = host.stats();
            eprintln!("Pulse stages count={} negotiated_frames={negotiated:?} delivered_frames={fragments:?} delivery_min_us={delivery_min:?} delivery_modeled_us={delivery_modeled:?} delivery_max_us={delivery_max:?} playback_target_frames={:?} capture_holes={} capture_drops={} tx_signal={} rx_signal={} peer_loss={} peer_late={} peer_underruns={} host_underruns={}", delivery_samples.len(), playback_buffer_frames, worker.capture_hole_frames(), worker.dropped_frames(), host_stats.sent_signal_packets, peer_stats.received_signal_packets, peer_stats.lost_packets, peer_stats.late_packets, peer_stats.playback_underruns, host_stats.playback_underruns);
            worker.set_route(Route {
                capture: None,
                playback: Some(output),
            }, || host.revoke_capture_handoff());
            let cutoff = Instant::now() + Duration::from_millis(350);
            while host.latest_peer_presentation_latency().is_some() {
                assert!(
                    Instant::now() < cutoff,
                    "The closed capture route kept its timing"
                );
                thread::sleep(Duration::from_millis(2));
            }
            assert!(worker.stage_diagnostics().capture.is_none());
            assert!(worker.stage_diagnostics().delivery.is_none());
            return;
        }

        let power = |samples: &[i16], frequency: f32| -> f32 {
            let window = SAMPLE_RATE as usize / 50;
            samples
                .chunks_exact(window * CHANNELS)
                .map(|frame| {
                    let (sin, cos) = frame.iter().step_by(CHANNELS).enumerate().fold(
                        (0.0, 0.0),
                        |(sin, cos), (index, &sample)| {
                            let phase = TAU * index as f32 * frequency / SAMPLE_RATE as f32;
                            (
                                sin + f32::from(sample) * phase.sin(),
                                cos + f32::from(sample) * phase.cos(),
                            )
                        },
                    );
                    sin.hypot(cos) / window as f32
                })
                .fold(0.0, f32::max)
        };
        let outbound = power(&remote_samples, LOCAL_HZ);
        let outbound_echo = power(&remote_samples, PEER_HZ);
        let inbound = power(&local_samples, PEER_HZ);
        let inbound_leak = power(&local_samples, LOCAL_HZ);
        eprintln!("peer received {outbound:.1} local / {outbound_echo:.1} own, Linux played {inbound:.1} peer / {inbound_leak:.1} local");
        eprintln!("local source frames {local_frame}, host sent {} signal packets, peer received {} signal packets", host.stats().sent_signal_packets, peer.stats().received_signal_packets);
        assert!(outbound > 1_000.0 && inbound > 1_000.0);
        assert!(outbound_echo < outbound * 0.06 && inbound_leak < inbound * 0.06);

        let index = Rc::new(std::cell::Cell::new(None));
        let reply = Rc::clone(&index);
        let mut introspector = fixture.context.introspect();
        let find = introspector.get_sink_input_info_list(move |item| {
            if let ListResult::Item(info) = item {
                if info.name.as_deref() == Some("VOW Playback") {
                    reply.set(Some(info.index));
                }
            }
        });
        let until = Instant::now() + OPEN_TIMEOUT;
        fixture
            .finish(find, until, "Finding VOW playback in the fixture")
            .unwrap();
        let moved = Rc::new(std::cell::Cell::new(None));
        let reply = Rc::clone(&moved);
        let check = introspector.move_sink_input_by_name(
            index.get().unwrap(),
            crate::virtual_audio::SINK_NAME,
            Some(Box::new(move |ok| reply.set(Some(ok)))),
        );
        fixture
            .finish(
                check,
                until,
                "Checking whether peer playback can be moved into VOW",
            )
            .unwrap();
        assert_eq!(moved.get(), Some(false));
    }
}
