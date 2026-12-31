use std::{
    cell::Cell,
    io,
    rc::Rc,
    sync::{
        atomic::{AtomicBool, Ordering::Relaxed},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use libpulse_binding::{
    callbacks::ListResult,
    context::{introspect::SinkInfo, Context},
    def::INVALID_INDEX,
    operation::{Operation, State as OperationState},
};
use serde::{Deserialize, Serialize};

use crate::{audio::Pulse, wake::Wake};

pub(super) const SINK_NAME: &str = "vow";
pub(super) const MONITOR_NAME: &str = "vow.monitor";
const MODULE_NAME: &str = "module-null-sink";
const MANAGED_PROPERTY: &str = "vow.managed";
const MANAGED_VALUE: &str = "voiceover-wifi";
const MODULE_ARGS: &str = concat!(
    "sink_name=vow format=s16le rate=48000 channels=2 ",
    "sink_properties=\"device.description=VOW vow.managed=voiceover-wifi\"",
);
// PulseAudio's default null-sink block clocks up to two seconds of silence
// before a capture client can request its shorter period. The no-rewind
// clock starts at 50 ms and still honors our monitor's active latency request.
const CLOCK_OPTION: &str = " norewinds=1";
const CHECK_INTERVAL: Duration = Duration::from_secs(5);
const CONTROL_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub enum VirtualOutputStatus {
    Starting,
    Ready,
    Unavailable(String),
}

pub struct VirtualOutput {
    state: Arc<State>,
    worker: Option<JoinHandle<()>>,
}

struct State {
    stop: AtomicBool,
    status: Mutex<VirtualOutputStatus>,
    wake: Option<Wake>,
}

impl VirtualOutput {
    #[cfg(test)]
    pub fn start() -> Self {
        Self::start_with_wake(None)
    }

    pub(crate) fn start_with_wake(wake: Option<Wake>) -> Self {
        let state = Arc::new(State {
            stop: AtomicBool::new(false),
            status: Mutex::new(VirtualOutputStatus::Starting),
            wake,
        });
        let worker_state = Arc::clone(&state);
        let worker = thread::Builder::new()
            .name("vow-virtual-output".into())
            .spawn(move || worker_state.run());
        let worker = match worker {
            Ok(worker) => Some(worker),
            Err(error) => {
                state.unavailable(error);
                None
            }
        };
        Self { state, worker }
    }

    pub fn status(&self) -> VirtualOutputStatus {
        self.state.status.lock().unwrap().clone()
    }
}

impl Drop for VirtualOutput {
    fn drop(&mut self) {
        self.state.stop.store(true, Relaxed);
        if let Some(worker) = self.worker.take() {
            worker.thread().unpark();
            let _ = worker.join();
        }
    }
}

impl State {
    fn run(&self) {
        while !self.stop.load(Relaxed) {
            match Pulse::connect(&|| self.stop.load(Relaxed)) {
                Ok(mut pulse) => match register(&mut pulse) {
                    Ok(module) => self.maintain(&mut pulse, module),
                    Err(error) => self.unavailable(error),
                },
                Err(error) => self.unavailable(error),
            }
            if !self.stop.load(Relaxed) {
                thread::park_timeout(CHECK_INTERVAL);
            }
        }
    }

    fn maintain(&self, pulse: &mut Pulse, module: u32) {
        self.set_status(VirtualOutputStatus::Ready);
        while !self.stop.load(Relaxed) {
            thread::park_timeout(CHECK_INTERVAL);
            if self.stop.load(Relaxed) {
                break;
            }
            match inspect_sink(pulse, Instant::now() + CONTROL_TIMEOUT, &|| false) {
                Ok(sink) if sink.belongs_to(module) => continue,
                Ok(_) => self.unavailable("The VOW output disappeared from the sound server."),
                Err(error) => self.unavailable(error),
            }
            break;
        }
        release(pulse, module);
    }

    fn unavailable(&self, error: impl std::fmt::Display) {
        self.set_status(VirtualOutputStatus::Unavailable(format!(
            "VOW system output is unavailable. Choose another capture source or check PulseAudio: {error}"
        )));
    }

    fn set_status(&self, status: VirtualOutputStatus) {
        {
            let mut current = self.status.lock().unwrap();
            if *current == status {
                return;
            }
            *current = status;
        }
        if let Some(wake) = &self.wake { wake.notify(); }
    }
}

#[derive(Clone, Copy)]
enum Sink {
    Absent,
    Managed(Option<u32>),
    Unrelated,
}

impl Sink {
    fn belongs_to(self, module: u32) -> bool {
        matches!(self, Self::Managed(owner) if owner.is_none_or(|index| index == module))
    }
}

pub(super) fn is_managed_sink(sink: &SinkInfo<'_>) -> bool {
    sink.name.as_deref() == Some(SINK_NAME)
        && sink.monitor_source_name.as_deref() == Some(MONITOR_NAME)
        && sink.proplist.get_str(MANAGED_PROPERTY).as_deref() == Some(MANAGED_VALUE)
}

/// A single asynchronous check of the VOW sink and its current monitor source.
/// The sound worker services playback between polls, even if the server stalls.
/// A pending query holds no stream or endpoint and cannot start capture on its own.
#[derive(Default)]
pub(super) struct MonitorLookup {
    pending: Option<MonitorQuery>,
}

struct MonitorQuery {
    operation: Operation<dyn FnMut(ListResult<&SinkInfo>)>,
    source: Rc<Cell<Option<u32>>>,
    expires: Instant,
    retired: bool,
}

impl MonitorLookup {
    pub(super) fn invalidate(&mut self) {
        if let Some(query) = &mut self.pending {
            query.retired = true;
        }
    }

    // Pending replies from an old selection may finish normally. Only one
    // server query is ever in flight and a retired result is never reused.
    pub(super) fn poll(&mut self, context: &Context) -> std::task::Poll<Option<u32>> {
        use std::task::Poll::{Pending, Ready};
        let now = Instant::now();
        if self.pending.as_ref().is_some_and(|query| {
            query.retired && query.operation.get_state() != OperationState::Running
        }) {
            self.pending = None;
        }
        let query = self.pending.get_or_insert_with(|| {
            let source = Rc::new(Cell::new(None));
            let observed = Rc::clone(&source);
            let operation = context
                .introspect()
                .get_sink_info_by_name(SINK_NAME, move |entry| match entry {
                    ListResult::Item(info) => observed.set(
                        (is_managed_sink(info) && info.monitor_source != INVALID_INDEX)
                            .then_some(info.monitor_source),
                    ),
                    ListResult::Error => observed.set(None),
                    ListResult::End => {}
                });
            MonitorQuery {
                operation,
                source,
                expires: now + CONTROL_TIMEOUT,
                retired: false,
            }
        });
        match query.operation.get_state() {
            OperationState::Running if now < query.expires => Pending,
            OperationState::Running => {
                query.retired = true;
                Ready(None)
            }
            state => {
                let source = (state == OperationState::Done)
                    .then(|| query.source.get())
                    .flatten();
                self.pending = None;
                Ready(source)
            }
        }
    }
}

fn inspect_sink(
    pulse: &mut Pulse,
    deadline: Instant,
    cancelled: &impl Fn() -> bool,
) -> io::Result<Sink> {
    let sink = Rc::new(Cell::new(Some(Sink::Absent)));
    let query = Rc::clone(&sink);
    let operation = pulse
        .context
        .introspect()
        .get_sink_info_list(move |item| match item {
            ListResult::Item(info) if info.name.as_deref() == Some(SINK_NAME) => {
                query.set(Some(if is_managed_sink(info) {
                    Sink::Managed(info.owner_module)
                } else {
                    Sink::Unrelated
                }));
            }
            ListResult::Error => query.set(None),
            _ => {}
        });
    pulse.finish_cancellable(operation, deadline, "Checking the VOW output", cancelled)?;
    sink.get()
        .ok_or_else(|| pulse.error("Could not inspect the VOW output"))
}

fn has_managed_arguments(arguments: &str) -> bool {
    // Module arguments outlive a crashed client. Tuning the clock must not
    // orphan our existing output or broaden ownership to other null sinks.
    arguments.strip_suffix(CLOCK_OPTION).unwrap_or(arguments) == MODULE_ARGS
}

// PulseAudio's standard idle timeout is five seconds. If the operator chose
// a longer or unrecognized policy, keep the low-frequency idle clock.
fn suspends_promptly(arguments: Option<&str>) -> bool {
    match arguments.unwrap_or_default().trim() {
        "" => true,
        value => value
            .strip_prefix("timeout=")
            .and_then(|seconds| seconds.parse::<u32>().ok())
            .is_some_and(|seconds| seconds <= 5),
    }
}

#[derive(Clone, Copy, Default)]
struct ModuleInventory {
    managed: Option<u32>,
    suspends_idle: bool,
}

fn inspect_modules(
    pulse: &mut Pulse,
    expected: Option<u32>,
    deadline: Instant,
) -> io::Result<ModuleInventory> {
    let inventory = Rc::new(Cell::new(Ok(ModuleInventory::default())));
    let query = Rc::clone(&inventory);
    let operation = pulse
        .context
        .introspect()
        .get_module_info_list(move |item| {
            query.set(query.get().and_then(|mut found| {
                match item {
                    ListResult::Item(info)
                        if info.name.as_deref() == Some("module-suspend-on-idle") =>
                    {
                        found.suspends_idle = suspends_promptly(info.argument.as_deref());
                    }
                    ListResult::Item(info)
                        if expected.is_none_or(|index| index == info.index)
                            && info.name.as_deref() == Some(MODULE_NAME)
                            && info.argument.as_deref().is_some_and(has_managed_arguments) =>
                    {
                        if found.managed.replace(info.index).is_some() {
                            return Err(
                                "The sound server reported more than one matching VOW module",
                            );
                        }
                    }
                    ListResult::Error => return Err("Could not inspect the VOW output's module"),
                    _ => {}
                }
                Ok(found)
            }));
        });
    pulse.finish(operation, deadline, "Checking ownership of the VOW output")?;
    inventory.get().map_err(|error| pulse.error(error))
}

fn register(pulse: &mut Pulse) -> io::Result<u32> {
    let deadline = Instant::now() + CONTROL_TIMEOUT;
    match inspect_sink(pulse, deadline, &|| false)? {
        Sink::Managed(owner) => {
            return inspect_modules(pulse, owner, deadline)?
                .managed
                .ok_or_else(|| {
                    io::Error::other("The existing VOW output has no matching managed module.")
                });
        }
        Sink::Unrelated => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "An unrelated sound device already uses the name vow.",
            ));
        }
        Sink::Absent => {}
    }

    let modules = inspect_modules(pulse, None, deadline)?;
    let module = match modules.managed {
        Some(module) => module,
        None => {
            let index = Rc::new(Cell::new(INVALID_INDEX));
            let result = Rc::clone(&index);
            let mut arguments = MODULE_ARGS.to_owned();
            // A short clock otherwise wakes even an unused desktop sink 20 times
            // per second. Let the server keep its quiet idle policy in that case.
            if modules.suspends_idle {
                arguments.push_str(CLOCK_OPTION);
            }
            let operation =
                pulse
                    .context
                    .introspect()
                    .load_module(MODULE_NAME, &arguments, move |module| result.set(module));
            pulse.finish(operation, deadline, "Creating the VOW output")?;
            let module = index.get();
            if module == INVALID_INDEX {
                return Err(pulse.error("The sound server refused the VOW virtual output"));
            }
            module
        }
    };

    // PipeWire may publish the sink after acknowledging the module load.
    let deadline = Instant::now() + CONTROL_TIMEOUT;
    while let Ok(sink) = inspect_sink(pulse, deadline, &|| false) {
        if sink.belongs_to(module) {
            return Ok(module);
        }
        if !matches!(sink, Sink::Absent) || Instant::now() >= deadline {
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }
    release(pulse, module);
    Err(io::Error::other(
        "The VOW sink or its monitor did not appear.",
    ))
}

fn release(pulse: &mut Pulse, module: u32) {
    let deadline = Instant::now() + CONTROL_TIMEOUT;
    // On a sound server restart the numeric ID can be assigned to a different module.
    if pulse.context.get_state() == libpulse_binding::context::State::Ready
        && inspect_modules(pulse, Some(module), deadline)
            .is_ok_and(|modules| modules.managed == Some(module))
    {
        let operation = pulse.context.introspect().unload_module(module, |_| {});
        let _ = pulse.finish(operation, deadline, "Removing the VOW output");
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn virtual_status_wakes_only_on_actual_state_transition() {
        use std::io::Read;
        let (wake, mut input) = crate::wake::Wake::pair().unwrap();
        let state = State {
            stop: AtomicBool::new(false),
            status: Mutex::new(VirtualOutputStatus::Starting),
            wake: Some(wake),
        };
        let quiet = |r: &mut std::os::unix::net::UnixStream| {
            assert_eq!(r.read(&mut [0; 1]).unwrap_err().kind(), io::ErrorKind::WouldBlock);
        };
        state.set_status(VirtualOutputStatus::Starting);
        quiet(&mut input);
        state.set_status(VirtualOutputStatus::Ready);
        assert_eq!(input.read(&mut [0; 1]).unwrap(), 1);
        state.set_status(VirtualOutputStatus::Ready);
        quiet(&mut input);
        state.unavailable("synthetic");
        assert_eq!(input.read(&mut [0; 1]).unwrap(), 1);
        state.unavailable("synthetic");
        quiet(&mut input);
    }

    use super::*;

    #[test]
    fn clock_option_preserves_the_exact_managed_sink_identity() {
        assert!(has_managed_arguments(MODULE_ARGS));
        assert!(has_managed_arguments(&format!(
            "{MODULE_ARGS}{CLOCK_OPTION}"
        )));
        for other in [
            MODULE_ARGS.replace("sink_name=vow", "sink_name=other"),
            MODULE_ARGS.replace(MANAGED_PROPERTY, "other.managed"),
            format!("{MODULE_ARGS} unknown=1"),
            format!("{MODULE_ARGS}{CLOCK_OPTION}{CLOCK_OPTION}"),
        ] {
            assert!(!has_managed_arguments(&other));
        }
    }

    #[test]
    fn short_clock_follows_the_servers_ordinary_idle_policy() {
        for policy in [None, Some(""), Some("timeout=0"), Some("timeout=5")] {
            assert!(suspends_promptly(policy));
        }
        for policy in ["timeout=6", "timeout=3600", "timeout=-1", "unknown=1"] {
            assert!(!suspends_promptly(Some(policy)));
        }
    }

    fn wait_for_sink(pulse: &mut Pulse, present: bool) {
        let deadline = Instant::now() + Duration::from_secs(7);
        loop {
            let sink = inspect_sink(pulse, Instant::now() + CONTROL_TIMEOUT, &|| false).unwrap();
            if matches!(sink, Sink::Managed(_)) == present {
                return;
            }
            assert!(Instant::now() < deadline, "VOW sink state did not change");
            thread::sleep(Duration::from_millis(40));
        }
    }

    #[test]
    #[ignore = "requires an isolated PulseAudio or PipeWire Pulse server"]
    fn creates_a_capture_monitor_and_unloads_only_its_module() {
        let mut probe = Pulse::connect(&|| false).unwrap();
        let original_outputs = crate::audio::discover().unwrap().outputs;
        let output = VirtualOutput::start();
        let deadline = Instant::now() + Duration::from_secs(3);
        while output.status() != VirtualOutputStatus::Ready {
            assert!(Instant::now() < deadline, "{:?}", output.status());
            thread::sleep(Duration::from_millis(40));
        }
        let module =
            register(&mut probe).expect("re-adopt the managed module without duplicating it");
        assert_eq!(
            inspect_modules(&mut probe, None, deadline).unwrap().managed,
            Some(module)
        );
        let devices = crate::audio::discover().unwrap();
        assert!(devices
            .captures
            .iter()
            .any(|device| device.name == MONITOR_NAME));
        assert!(!devices
            .outputs
            .iter()
            .any(|device| device.name == SINK_NAME));
        assert!(devices.outputs == original_outputs);
        drop(output);
        wait_for_sink(&mut probe, false);
        assert!(crate::audio::discover().unwrap().outputs == original_outputs);
    }
}
