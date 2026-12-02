use std::collections::VecDeque;
use std::ffi::c_void;
use std::io;
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock, Weak};
use std::thread::{self, JoinHandle, Thread};
use std::time::{Duration, Instant};

use airbridge_core::{
    monotonic_ns, CaptureProducer, DeviceFrameTime, PlaybackOwner, PlaybackPreroll, PlaybackTiming,
    SendGrant, Session, CHANNELS, SAMPLE_RATE,
};

use crate::aaudio_device::{
    DeviceConfig, DeviceCounters, DeviceSampleCache, DeviceSampler, OutputBufferTuner,
    OutputShortfallWindow,
};
use crate::aaudio_diagnostics::{Event as TimingEvent, TimingDiagnosticCache, TimingDiagnostics};
use crate::aaudio_timing::{
    confirmed_frames, DeviceTimestamp, DeviceXrunCache, MarkerSlot, OutputFrame, PresentationClock,
    Presented, TimestampAccess, TimestampPoll, MAX_QUEUED_MARKER_WAIT_NS,
};

const AAUDIO_OK: i32 = 0;
const AAUDIO_ERROR_DISCONNECTED: i32 = -899;
const AAUDIO_ERROR_INTERNAL: i32 = -896;
const AAUDIO_ERROR_INVALID_STATE: i32 = -895;
const AAUDIO_ERROR_UNIMPLEMENTED: i32 = -890;
const AAUDIO_ERROR_UNAVAILABLE: i32 = -889;
const AAUDIO_ERROR_TIMEOUT: i32 = -885;
const AAUDIO_ERROR_NO_SERVICE: i32 = -881;
const AAUDIO_FORMAT_PCM_I16: i32 = 1;
const AAUDIO_DIRECTION_INPUT: i32 = 1;
const AAUDIO_STREAM_STATE_STARTING: i32 = 3;
const AAUDIO_STREAM_STATE_STARTED: i32 = 4;
const AAUDIO_STREAM_STATE_DISCONNECTED: i32 = 13;
const AAUDIO_PERFORMANCE_MODE_LOW_LATENCY: i32 = 12;
const AAUDIO_USAGE_MEDIA: i32 = 1;
const AAUDIO_ALLOW_CAPTURE_BY_SYSTEM: i32 = 2;
const AAUDIO_CALLBACK_RESULT_CONTINUE: i32 = 0;
const AAUDIO_CALLBACK_RESULT_STOP: i32 = 1;
const START_TIMEOUT_NS: i64 = 250_000_000;
const REOPEN_DELAYS: [Duration; 3] = [
    Duration::ZERO,
    Duration::from_millis(75),
    Duration::from_millis(200),
];
const STABLE_ROUTE_TIME: Duration = Duration::from_secs(2);
const TIMESTAMP_POLL_INTERVAL: Duration = Duration::from_millis(25);
const DEVICE_SAMPLE_INTERVAL: Duration = Duration::from_millis(125);
// While qualifying a smaller device buffer, offset the usual eighth-second
// sampling grid so recurrent scheduler stalls do not all fall between polls.
const BUFFER_TRIAL_SAMPLE_INTERVAL: Duration = Duration::from_millis(124);
const CLOCK_MONOTONIC: i32 = 1; // Android's POSIX clock identifier.
static NEXT_DEVICE_ROUTE: AtomicU64 = AtomicU64::new(1);

#[repr(C)]
struct AAudioStreamBuilder {
    _opaque: [u8; 0],
}

#[repr(C)]
struct AAudioStream {
    _opaque: [u8; 0],
}

type DataCallback = unsafe extern "C" fn(*mut AAudioStream, *mut c_void, *mut c_void, i32) -> i32;
type ErrorCallback = unsafe extern "C" fn(*mut AAudioStream, *mut c_void, i32);

#[link(name = "aaudio")]
extern "C" {
    fn AAudio_createStreamBuilder(builder: *mut *mut AAudioStreamBuilder) -> i32;
    fn AAudioStreamBuilder_delete(builder: *mut AAudioStreamBuilder) -> i32;
    fn AAudioStreamBuilder_setSampleRate(builder: *mut AAudioStreamBuilder, sample_rate: i32);
    fn AAudioStreamBuilder_setChannelCount(builder: *mut AAudioStreamBuilder, channels: i32);
    fn AAudioStreamBuilder_setFormat(builder: *mut AAudioStreamBuilder, format: i32);
    fn AAudioStreamBuilder_setDirection(builder: *mut AAudioStreamBuilder, direction: i32);
    fn AAudioStreamBuilder_setPerformanceMode(builder: *mut AAudioStreamBuilder, mode: i32);
    fn AAudioStreamBuilder_setUsage(builder: *mut AAudioStreamBuilder, usage: i32);
    fn AAudioStreamBuilder_setAllowedCapturePolicy(builder: *mut AAudioStreamBuilder, policy: i32);
    fn AAudioStreamBuilder_setDataCallback(
        builder: *mut AAudioStreamBuilder,
        callback: DataCallback,
        user_data: *mut c_void,
    );
    fn AAudioStreamBuilder_setErrorCallback(
        builder: *mut AAudioStreamBuilder,
        callback: ErrorCallback,
        user_data: *mut c_void,
    );
    fn AAudioStreamBuilder_openStream(
        builder: *mut AAudioStreamBuilder,
        stream: *mut *mut AAudioStream,
    ) -> i32;
    fn AAudioStream_getSampleRate(stream: *mut AAudioStream) -> i32;
    fn AAudioStream_getChannelCount(stream: *mut AAudioStream) -> i32;
    fn AAudioStream_getFormat(stream: *mut AAudioStream) -> i32;
    fn AAudioStream_getState(stream: *mut AAudioStream) -> i32;
    fn AAudioStream_getFramesPerBurst(stream: *mut AAudioStream) -> i32;
    fn AAudioStream_getFramesPerDataCallback(stream: *mut AAudioStream) -> i32;
    fn AAudioStream_getFramesRead(stream: *mut AAudioStream) -> i64;
    fn AAudioStream_getFramesWritten(stream: *mut AAudioStream) -> i64;
    fn AAudioStream_getXRunCount(stream: *mut AAudioStream) -> i32;
    fn AAudioStream_getTimestamp(
        stream: *mut AAudioStream,
        clock_id: i32,
        frame_position: *mut i64,
        time_ns: *mut i64,
    ) -> i32;
    fn AAudioStream_getBufferSizeInFrames(stream: *mut AAudioStream) -> i32;
    fn AAudioStream_getBufferCapacityInFrames(stream: *mut AAudioStream) -> i32;
    fn AAudioStream_getPerformanceMode(stream: *mut AAudioStream) -> i32;
    fn AAudioStream_getSharingMode(stream: *mut AAudioStream) -> i32;
    fn AAudioStream_setBufferSizeInFrames(stream: *mut AAudioStream, frames: i32) -> i32;
    fn AAudioStream_requestStart(stream: *mut AAudioStream) -> i32;
    fn AAudioStream_waitForStateChange(
        stream: *mut AAudioStream,
        input_state: i32,
        next_state: *mut i32,
        timeout_ns: i64,
    ) -> i32;
    fn AAudioStream_requestStop(stream: *mut AAudioStream) -> i32;
    fn AAudioStream_close(stream: *mut AAudioStream) -> i32;
}

#[derive(Default)]
struct StreamState {
    stopping: AtomicBool,
    started: AtomicBool,
    failure: OnceLock<io::Error>,
    buffer_frames: AtomicI32,
    playback_owner: Mutex<Option<Arc<PlaybackOwner>>>,
    device_xruns: DeviceXrunCache,
    device_sample: DeviceSampleCache,
    timing_diagnostics: TimingDiagnosticCache,
}

pub(crate) struct AudioStream {
    state: Arc<StreamState>,
    worker: Option<JoinHandle<()>>,
}

#[derive(Clone, Copy)]
enum Route {
    Output,
    StereoMicrophone,
    MonoMicrophone,
}

impl AudioStream {
    pub(crate) fn playback(session: Arc<Session>) -> io::Result<Self> {
        Self::start(session, Route::Output)
    }

    pub(crate) fn microphone(session: Arc<Session>) -> io::Result<Self> {
        Self::start(session, Route::StereoMicrophone)
    }

    fn start(session: Arc<Session>, route: Route) -> io::Result<Self> {
        let state = Arc::new(StreamState::default());
        let worker_state = Arc::clone(&state);
        let output = matches!(route, Route::Output);
        let (notify_input, input_started) = (!output).then(|| mpsc::sync_channel(1)).unzip();
        // Open, start, stop, and close exclusively on this thread.
        let worker = thread::Builder::new()
            .name("airbridge-aaudio".into())
            .spawn(move || {
                let mut attempts = 0;
                let mut notify_input = notify_input;
                let (stream, active_route) = if output {
                    let stream = match Stream::open_and_start(&session, &worker_state, route, 1) {
                        Ok(stream) => stream,
                        Err(error) if retryable(&error) => {
                            attempts = 1;
                            let Some(stream) = reopen(&session, &worker_state, route, &mut attempts, error) else {
                                return;
                            };
                            stream
                        }
                        Err(error) => {
                            let _ = worker_state.failure.set(error);
                            return;
                        }
                    };
                    (stream, route)
                } else {
                    let opened = crate::activate_pending_capture(
                        || worker_state.stopping.load(Ordering::Acquire) || session.is_outgoing_paused(),
                        || session.capture_activation_grant().is_some(),
                        || {
                            // Return a cancelable owner while authentication is pending.
                            // No native backend has started or retained capture PCM.
                            if let Some(ready) = notify_input.take() {
                                if ready.send(Ok(())).is_err() {
                                    worker_state.stopping.store(true, Ordering::Release);
                                }
                            }
                            thread::park_timeout(Duration::from_millis(10));
                        },
                        |mono| Stream::open_and_start(&session, &worker_state,
                            if mono { Route::MonoMicrophone } else { Route::StereoMicrophone }, 1),
                    );
                    match opened {
                        Ok((stream, mono)) => (stream,
                            if mono { Route::MonoMicrophone } else { Route::StereoMicrophone }),
                        Err(error) => {
                            session.revoke_capture_handoff();
                            if let Some(ready) = notify_input.take() {
                                let _ = ready.send(Err(error));
                            } else if !worker_state.stopping.load(Ordering::Acquire) {
                                let _ = worker_state.failure.set(error);
                            }
                            return;
                        }
                    }
                };
                if worker_state.stopping.load(Ordering::Acquire) {
                    if !output { session.revoke_capture_handoff(); }
                    drop(stream);
                    return;
                }
                worker_state.started.store(true, Ordering::Release);
                if notify_input.as_ref().is_some_and(|ready| ready.send(Ok(())).is_err()) {
                    if !output { session.revoke_capture_handoff(); }
                    return;
                }
                drop(notify_input);
                supervise(stream, &session, &worker_state, active_route, attempts);
            })?;
        // The caller can cancel an output while its first device is still
        // opening. Input reports completed startup, or a cancelable pending
        // owner if it must wait for the first committed destination.
        if let Some(started) = input_started {
            let startup = started
                .recv()
                .unwrap_or_else(|_| Err(io::Error::other("AAudio worker exited during startup")));
            if let Err(error) = startup {
                let _ = worker.join();
                return Err(error);
            }
        }
        Ok(Self {
            state,
            worker: Some(worker),
        })
    }

    pub(crate) fn started(&self) -> bool {
        self.state.started.load(Ordering::Acquire)
            && !self.state.stopping.load(Ordering::Acquire)
            && self.state.failure.get().is_none()
    }

    pub(crate) fn request_stop(&self) {
        self.state.stopping.store(true, Ordering::Release);
        if let Some(owner) = self.state.playback_owner.lock().unwrap().take() {
            owner.revoke();
        }
        if let Some(worker) = &self.worker {
            worker.thread().unpark();
        }
    }

    pub(crate) fn check(&self, failure: &str) -> io::Result<()> {
        match self.state.failure.get() {
            Some(cause) => Err(io::Error::new(cause.kind(), format!("{failure}: {cause}"))),
            None => Ok(()),
        }
    }

    pub(crate) fn buffer_frames(&self) -> i32 {
        self.state.buffer_frames.load(Ordering::Relaxed)
    }

    pub(crate) fn output_device_xruns(&self, now_ns: u64) -> Option<(u64, u32)> {
        let sample = self.state.device_xruns.snapshot(now_ns)?;
        (!self.state.stopping.load(Ordering::Acquire)).then_some(sample)
    }

    pub(crate) fn append_timing_diagnostics(
        &self,
        session: &Session,
        now_ns: u64,
        row: &mut String,
    ) {
        let scope = session.output_shortfall_scope();
        let start = row.len();
        self.state.timing_diagnostics.append(scope, now_ns, row);
        if session.output_shortfall_scope() != scope {
            row.truncate(start);
            row.push_str(" aaudio_timing_state=scope_changed");
        }
    }

    pub(crate) fn append_device_diagnostics(
        &self,
        prefix: &str,
        now_ns: u64,
        shortfall_context: Option<(&Session, (u64, u64))>,
        row: &mut String,
    ) {
        if let Some((sample, age)) = self.state.device_sample.snapshot(now_ns) {
            if !self.state.stopping.load(Ordering::Acquire) {
                sample.append(prefix, age, row);
                if let Some((session, scope)) = shortfall_context
                    .filter(|(session, scope)| session.output_shortfall_scope() == Some(*scope))
                {
                    let before = row.len();
                    sample.append_shortfall(scope, now_ns, row);
                    if session.output_shortfall_scope() != Some(scope)
                        || self.state.stopping.load(Ordering::Acquire)
                        || !self.state.device_sample.route_live(sample)
                    {
                        row.truncate(before);
                    }
                }
            }
        }
    }
}

impl Drop for AudioStream {
    fn drop(&mut self) {
        self.request_stop();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

struct Builder(NonNull<AAudioStreamBuilder>);

impl Drop for Builder {
    fn drop(&mut self) {
        // SAFETY: This builder was created successfully and has one owner.
        unsafe { AAudioStreamBuilder_delete(self.0.as_ptr()) };
    }
}

struct CallbackState {
    session: Weak<Session>,
    capture_producer: CaptureProducer,
    capture_grant: OnceLock<SendGrant>,
    state: Arc<StreamState>,
    closing: AtomicBool,
    error: AtomicI32,
    worker: Thread,
    route_id: u64,
    playback_owner: Option<Arc<PlaybackOwner>>,
    opening_pcm: OnceLock<PlaybackPreroll>,
    opening_pcm_checked: AtomicBool,
    output_frames: AtomicU64,
    last_short_output_end: AtomicU64,
    output_shortfall: OutputShortfallWindow,
    output_markers: MarkerSlot<OutputMarker>,
    output_xruns: AtomicI32,
    previous_capture_tick: AtomicU64,
}

impl CallbackState {
    fn active_session(&self) -> Option<Arc<Session>> {
        if self.closing.load(Ordering::Acquire)
            || self.state.stopping.load(Ordering::Acquire)
            || self.error.load(Ordering::Acquire) != AAUDIO_OK
        {
            return None;
        }
        self.session.upgrade()
    }

    fn finish_output(&self, frames: u64, full_pcm: bool) -> u64 {
        // AAudio serializes data callbacks for this stream. Publish a shortfall
        // before publishing its ending cursor to the device worker.
        let first = self.output_frames.load(Ordering::Relaxed);
        let end = first + frames;
        if !full_pcm && frames != 0 {
            self.last_short_output_end.store(end, Ordering::Relaxed);
        }
        self.output_frames.store(end, Ordering::Release);
        first
    }

    fn fail(&self, error: i32) {
        if let Some(owner) = &self.playback_owner {
            owner.revoke();
        }
        self.state.device_xruns.fail_route(self.route_id);
        self.state.device_sample.fail_route(self.route_id);
        if self
            .error
            .compare_exchange(AAUDIO_OK, error, Ordering::Release, Ordering::Relaxed)
            .is_ok()
        {
            self.worker.unpark();
        }
    }
}

struct Stream {
    raw: NonNull<AAudioStream>,
    callback: Option<Arc<CallbackState>>,
    output_timing: Option<OutputTiming>,
    burst_output_route: bool,
    native_capture_route: bool,
    device: DeviceConfig,
}

#[derive(Clone, Copy)]
struct OutputMarker {
    frame: u64,
    xruns: i32,
    frame_offset: usize,
    timing: PlaybackTiming,
}

// Marks are normally 200 ms apart. Allow the oldest to wait in a slow
// output alongside two newer marks and one just received by the supervisor.
const MAX_PENDING_OUTPUT_MARKERS: usize = 4;

struct OutputTiming {
    access: TimestampAccess,
    clock: PresentationClock,
    pending: VecDeque<(OutputMarker, u64)>,
    diagnostics: TimingDiagnostics,
}

impl OutputTiming {
    fn collect_marker(&mut self, callback: &CallbackState, now_ns: u64) {
        if let Some(marker) = callback.output_markers.take() {
            if self.pending.len() == MAX_PENDING_OUTPUT_MARKERS {
                self.pending.pop_front();
                self.diagnostics.record(TimingEvent::MarkerEvicted, now_ns);
            }
            self.pending.push_back((marker, now_ns));
        }
    }

    fn poll(
        &mut self,
        session: &Session,
        callback: &CallbackState,
        stamp: TimestampPoll,
        now_ns: u64,
    ) {
        self.diagnostics
            .scope(callback.route_id, session.output_shortfall_scope());
        self.diagnostics.record(
            match stamp {
                TimestampPoll::Confirmed(_) => TimingEvent::Confirmed,
                TimestampPoll::Miss => TimingEvent::Miss,
                TimestampPoll::BufferInFlight => TimingEvent::InFlight,
                TimestampPoll::Unavailable | TimestampPoll::MissWithUnknownXruns => {
                    TimingEvent::Unavailable
                }
            },
            now_ns,
        );
        self.poll_observed(session, callback, stamp, now_ns);
        callback.state.timing_diagnostics.publish(self.diagnostics);
    }

    fn poll_observed(
        &mut self,
        session: &Session,
        callback: &CallbackState,
        stamp: TimestampPoll,
        now_ns: u64,
    ) {
        if matches!(stamp, TimestampPoll::Miss | TimestampPoll::BufferInFlight) {
            // Neither early-return path can prove an expired marker on this poll.
            self.pending.retain(|(_, observed_ns)| {
                let keep = *observed_ns != 0
                    && now_ns
                        .checked_sub(*observed_ns)
                        .is_some_and(|age| age <= MAX_QUEUED_MARKER_WAIT_NS);
                if !keep {
                    self.diagnostics
                        .pruned_marker(*observed_ns, now_ns, MAX_QUEUED_MARKER_WAIT_NS);
                }
                keep
            });
        }
        let invalidate = match stamp {
            TimestampPoll::Confirmed(stamp) => {
                callback.output_xruns.store(stamp.xruns, Ordering::Release);
                self.clock.observe(Some(stamp), now_ns)
            }
            TimestampPoll::Unavailable => {
                callback.output_xruns.store(-1, Ordering::Release);
                self.clock.observe(None, now_ns)
            }
            TimestampPoll::Miss => {
                self.clock.miss();
                // Keep queued frames until the device can identify their presentation.
                self.collect_marker(callback, now_ns);
                return;
            }
            TimestampPoll::MissWithUnknownXruns => {
                // A missing counter cannot qualify any queued frame. Keep
                // the last credible anchor solely to detect a discontinuity.
                callback.output_xruns.store(-1, Ordering::Release);
                self.clock.miss();
                self.pending.clear();
                let _ = callback.output_markers.take();
                return;
            }
            TimestampPoll::BufferInFlight => {
                if self.clock.expire_interpolation(now_ns) {
                    self.diagnostics
                        .record(TimingEvent::InterpolationExpired, now_ns);
                    self.pending.clear();
                    let _ = callback.output_markers.take();
                }
                return;
            }
        };
        if invalidate {
            self.diagnostics.record(
                if matches!(stamp, TimestampPoll::Unavailable) {
                    TimingEvent::UnavailableInvalidated
                } else {
                    TimingEvent::ConfirmedInvalidated
                },
                now_ns,
            );
            self.pending.clear();
            let _ = callback.output_markers.take();
            session.invalidate_presentation_latency();
        }
        self.collect_marker(callback, now_ns);
        self.pending.retain(|(marker, observed_ns)| {
            let frame = OutputFrame {
                frame: marker.frame,
                observed_ns: *observed_ns,
                xruns: marker.xruns,
            };
            match self.clock.presented_observed(frame, now_ns) {
                (Presented::Pending, _) => true,
                (Presented::Unavailable, expired) => {
                    self.diagnostics.record(
                        if expired {
                            TimingEvent::MarkerExpired
                        } else {
                            TimingEvent::DeviceUnavailable
                        },
                        now_ns,
                    );
                    false
                }
                (
                    Presented::At {
                        time_ns,
                        uncertainty_ns,
                    },
                    _,
                ) => {
                    let qualified = session
                        .presentation_latency(
                            marker.timing,
                            DeviceFrameTime {
                                frame_offset: marker.frame_offset,
                                time_ns,
                                uncertainty_ns,
                            },
                        )
                        .is_some();
                    self.diagnostics.record(
                        if qualified {
                            TimingEvent::Qualified
                        } else {
                            TimingEvent::CoreUnresolved
                        },
                        now_ns,
                    );
                    false
                }
            }
        });
    }
}

impl Stream {
    fn open_and_start(
        session: &Arc<Session>,
        state: &Arc<StreamState>,
        route: Route,
        start_waits: usize,
    ) -> io::Result<Self> {
        if state.stopping.load(Ordering::Acquire) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let is_input = !matches!(route, Route::Output);
        let mut activation = is_input.then(|| crate::CaptureActivationGuard::new(|| {
            // Cancellation can race source retirement while Android is opening.
            // Do not leave that retirement's successor published after teardown.
            if state.stopping.load(Ordering::Acquire) || session.is_outgoing_paused() {
                session.revoke_capture_handoff();
            }
        }));
        let capture_grant = if is_input {
            if session.is_outgoing_paused() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            // The previous producer is stopped. Establish this activation's
            // owner before opening a backend that could retain capture PCM.
            session.retire_capture_source();
            let grant = session.capture_activation_grant()
                .ok_or(io::ErrorKind::Interrupted)?;
            if state.stopping.load(Ordering::Acquire) {
                return Err(io::ErrorKind::Interrupted.into());
            }
            Some(grant)
        } else {
            None
        };
        let opening_pcm = matches!(route, Route::Output).then(|| session.begin_playback_preroll());
        let mut builder = ptr::null_mut();
        // SAFETY: AAudio writes the builder pointer to a live out parameter.
        check_result("AAudio builder creation failed", unsafe {
            AAudio_createStreamBuilder(&mut builder)
        })?;
        let builder = Builder(
            NonNull::new(builder).ok_or_else(|| io::Error::other("Missing AAudio builder"))?,
        );
        let playback_owner = if matches!(route, Route::Output) {
            let mut slot = state.playback_owner.lock().unwrap();
            if state.stopping.load(Ordering::Acquire) {
                return Err(io::ErrorKind::Interrupted.into());
            }
            *slot = session.prepare_playback_owner().map(Arc::new);
            slot.clone()
        } else {
            None
        };
        let callback = Arc::new(CallbackState {
            session: Arc::downgrade(session),
            capture_producer: CaptureProducer::new(),
            capture_grant: OnceLock::new(),
            state: Arc::clone(state),
            closing: AtomicBool::new(false),
            error: AtomicI32::new(AAUDIO_OK),
            worker: thread::current(),
            route_id: NEXT_DEVICE_ROUTE.fetch_add(1, Ordering::Relaxed),
            playback_owner,
            opening_pcm: OnceLock::new(),
            opening_pcm_checked: AtomicBool::new(false),
            output_frames: AtomicU64::new(0),
            last_short_output_end: AtomicU64::new(0),
            output_shortfall: OutputShortfallWindow::default(),
            output_markers: MarkerSlot::new(),
            output_xruns: AtomicI32::new(-1),
            previous_capture_tick: AtomicU64::new(0),
        });
        let user_data = Arc::as_ptr(&callback).cast_mut().cast::<c_void>();
        let mut raw = ptr::null_mut();
        let (channels, data_callback): (usize, DataCallback) = match route {
            Route::Output => (CHANNELS, render),
            Route::StereoMicrophone => (CHANNELS, record::<CHANNELS>),
            Route::MonoMicrophone => (1, record::<1>),
        };

        // SAFETY: The live builder is only used on this thread. The callback state lives at
        // a stable address and ownership moves into Stream on successful open.
        unsafe {
            let builder = builder.0.as_ptr();
            AAudioStreamBuilder_setSampleRate(builder, SAMPLE_RATE as i32);
            AAudioStreamBuilder_setChannelCount(builder, channels as i32);
            AAudioStreamBuilder_setFormat(builder, AAUDIO_FORMAT_PCM_I16);
            AAudioStreamBuilder_setPerformanceMode(builder, AAUDIO_PERFORMANCE_MODE_LOW_LATENCY);
            if is_input {
                AAudioStreamBuilder_setDirection(builder, AAUDIO_DIRECTION_INPUT);
            } else {
                AAudioStreamBuilder_setUsage(builder, AAUDIO_USAGE_MEDIA);
                AAudioStreamBuilder_setAllowedCapturePolicy(
                    builder,
                    AAUDIO_ALLOW_CAPTURE_BY_SYSTEM,
                );
            }
            AAudioStreamBuilder_setDataCallback(builder, data_callback, user_data);
            AAudioStreamBuilder_setErrorCallback(builder, on_error, user_data);
            check_result(
                "AAudio stream open failed",
                AAudioStreamBuilder_openStream(builder, &mut raw),
            )?;
        }
        let mut stream = Self {
            raw: NonNull::new(raw).ok_or_else(|| io::Error::other("Missing AAudio stream"))?,
            callback: Some(Arc::clone(&callback)),
            output_timing: None,
            burst_output_route: false,
            native_capture_route: false,
            device: DeviceConfig::default(),
        };

        // SAFETY: The worker owns the stream and keeps the callback and format invariant alive
        // through successful close, including if validation or startup fails here.
        unsafe {
            if AAudioStream_getSampleRate(raw) != SAMPLE_RATE as i32
                || AAudioStream_getChannelCount(raw) != channels as i32
                || AAudioStream_getFormat(raw) != AAUDIO_FORMAT_PCM_I16
            {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "AAudio route did not provide the requested 48 kHz PCM16 format and channel count",
                ));
            }
            let burst = AAudioStream_getFramesPerBurst(raw);
            if !is_input && burst > 0 {
                // The platform selects or clamps the effective buffer size.
                AAudioStream_setBufferSizeInFrames(raw, burst.saturating_mul(2));
            }
            let callback_frames = (!is_input).then(|| AAudioStream_getFramesPerDataCallback(raw));
            // A new stream's first frame is zero in both coordinate systems.
            // A route that reports anything else can play without timing.
            if !is_input && AAudioStream_getFramesWritten(raw) == 0 {
                stream.output_timing = Some(OutputTiming {
                    access: TimestampAccess::new(),
                    clock: PresentationClock::new(SAMPLE_RATE),
                    pending: VecDeque::with_capacity(MAX_PENDING_OUTPUT_MARKERS),
                    diagnostics: TimingDiagnostics::default(),
                });
            }
            // Opening and querying a replacement device can block. If the route
            // was disabled in the meantime, close it without starting.
            if state.stopping.load(Ordering::Acquire) {
                return Err(io::ErrorKind::Interrupted.into());
            }
            if let Some(mut opening) = opening_pcm {
                opening.maintain();
                // requestStart may invoke the callback before returning.
                let _ = callback.opening_pcm.set(opening);
            }
            if is_input && session.is_outgoing_paused() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let start = || AAudioStream_requestStart(raw);
            let result = if let Some(original) = capture_grant {
                crate::start_with_current_capture_grant(
                    &callback.capture_grant,
                    original,
                    || session.capture_activation_grant(),
                    || state.stopping.load(Ordering::Acquire) || session.is_outgoing_paused(),
                    start,
                )?
            } else {
                start()
            };
            check_result("AAudio start failed", result)?;
            wait_for_started(stream.raw, &callback, start_waits)?;
            state.buffer_frames.store(
                AAudioStream_getBufferSizeInFrames(raw).max(0),
                Ordering::Relaxed,
            );
            stream.device = DeviceConfig {
                performance_mode: AAudioStream_getPerformanceMode(raw),
                sharing_mode: AAudioStream_getSharingMode(raw),
                burst_frames: AAudioStream_getFramesPerBurst(raw),
                capacity_frames: AAudioStream_getBufferCapacityInFrames(raw),
                callback_frames,
            };
        }
        if let Some(original) = capture_grant {
            // Android may block while starting. Once callbacks can run, a
            // transport-only binding publication is harmless, but a retired
            // source/peer/consent grant must not become a live activation.
            crate::require_current_capture_grant(
                original,
                Some(session.capture_grant()),
                state.stopping.load(Ordering::Acquire) || session.is_outgoing_paused(),
            )?;
        }
        if is_input {
            session.set_native_capture_timing_route(callback.route_id, false);
            stream.native_capture_route = true;
        } else {
            session.set_burst_output_route(callback.route_id, false);
            stream.burst_output_route = true;
            if let Some(owner) = &callback.playback_owner {
                owner.activate();
            }
        }
        if state.stopping.load(Ordering::Acquire) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        if let Some(activation) = activation.as_mut() {
            activation.commit();
        }
        Ok(stream)
    }

    fn wait_for_error(&mut self, session: &Session, state: &StreamState) -> Option<i32> {
        let callback = self
            .callback
            .as_ref()
            .expect("open stream has callback state");
        if let Some(timing) = self.output_timing.as_mut() {
            timing
                .diagnostics
                .scope(callback.route_id, session.output_shortfall_scope());
            state.timing_diagnostics.publish(timing.diagnostics);
        }
        let mut last_poll_ns = 0;
        let mut next_device_sample = Instant::now();
        let mut qualifying_buffer = false;
        let mut device_sampler = DeviceSampler::default();
        let mut output_tuner = OutputBufferTuner::new(state.buffer_frames.load(Ordering::Relaxed));
        let result = loop {
            if state.stopping.load(Ordering::Acquire) {
                break None;
            }
            let error = callback.error.load(Ordering::Acquire);
            if error != AAUDIO_OK {
                break Some(error);
            }
            let now = Instant::now();
            if now >= next_device_sample {
                qualifying_buffer = sample_device(
                    self.raw,
                    self.device,
                    callback,
                    &mut device_sampler,
                    session,
                    &mut output_tuner,
                );
                let interval = if qualifying_buffer {
                    BUFFER_TRIAL_SAMPLE_INTERVAL
                } else {
                    DEVICE_SAMPLE_INTERVAL
                };
                next_device_sample = Instant::now() + interval;
            }
            if let Some(timing) = self
                .output_timing
                .as_mut()
                .filter(|timing| timing.access.supported())
            {
                // SAFETY: This worker owns the running stream and exclusively calls
                // getTimestamp. The legacy xrun getter can also acquire a platform lock.
                let previous_xruns = timing.clock.previous_xruns();
                let stamp = unsafe {
                    output_timestamp(self.raw.as_ptr(), callback, &mut timing.access, previous_xruns)
                };
                let Some(stamp) = stamp else {
                    // UNIMPLEMENTED is a property of this stream. A replacement
                    // route gets a new access state and resumes normal sampling.
                    timing
                        .diagnostics
                        .scope(callback.route_id, session.output_shortfall_scope());
                    timing
                        .diagnostics
                        .record(TimingEvent::Unsupported, monotonic_ns());
                    callback.output_xruns.store(-1, Ordering::Release);
                    timing.pending.clear();
                    state.device_xruns.clear();
                    session.invalidate_presentation_latency();
                    state.timing_diagnostics.publish(timing.diagnostics);
                    continue;
                };
                let now_ns = monotonic_ns();
                // The previous tick completed before these getters began. It
                // bounds sample age even if this worker stalled during a poll.
                let sampled_after = std::mem::replace(&mut last_poll_ns, now_ns);
                let count = (callback.error.load(Ordering::Acquire) == AAUDIO_OK)
                    .then(|| timing.access.output_xruns())
                    .flatten();
                state
                    .device_xruns
                    .record(callback.route_id, count, sampled_after);
                timing.poll(session, callback, stamp, now_ns);
                let timeout = if qualifying_buffer {
                    TIMESTAMP_POLL_INTERVAL
                        .min(next_device_sample.saturating_duration_since(Instant::now()))
                } else {
                    TIMESTAMP_POLL_INTERVAL
                };
                thread::park_timeout(timeout);
            } else {
                thread::park_timeout(next_device_sample.saturating_duration_since(Instant::now()));
            }
        };
        state.device_sample.fail_route(callback.route_id);
        if let Some(timing) = self.output_timing.as_mut() {
            timing
                .diagnostics
                .scope(callback.route_id, session.output_shortfall_scope());
            timing
                .diagnostics
                .record(TimingEvent::StreamEnded, monotonic_ns());
            state.device_xruns.clear();
            session.invalidate_presentation_latency();
            state.timing_diagnostics.publish(timing.diagnostics);
        }
        result
    }
}

fn sample_device(
    raw: NonNull<AAudioStream>,
    config: DeviceConfig,
    callback: &CallbackState,
    sampler: &mut DeviceSampler,
    session: &Session,
    output_tuner: &mut OutputBufferTuner,
) -> bool {
    let raw = raw.as_ptr();
    let before = callback.output_frames.load(Ordering::Acquire);
    // SAFETY: Only the owning worker samples the running stream and closes it.
    let (buffer_frames, counters) = unsafe {
        let buffer_frames = AAudioStream_getBufferSizeInFrames(raw);
        (
            buffer_frames,
            DeviceCounters {
                started_ns: monotonic_ns(),
                xrun_before: AAudioStream_getXRunCount(raw),
                read_before: AAudioStream_getFramesRead(raw),
                written: AAudioStream_getFramesWritten(raw),
                read_after: AAudioStream_getFramesRead(raw),
                xrun_after: AAudioStream_getXRunCount(raw),
                finished_ns: monotonic_ns(),
            },
        )
    };
    let mut sample = sampler.observe(callback.route_id, config, buffer_frames, counters);
    let mut qualifying_buffer = false;
    if config.callback_frames.is_some() {
        let after = callback.output_frames.load(Ordering::Acquire);
        let last_short = callback.last_short_output_end.load(Ordering::Relaxed);
        let progress = (before == after
            && counters.xrun_before == counters.xrun_after
            && counters.timely()
            && callback.error.load(Ordering::Acquire) == AAUDIO_OK
            && !callback.state.stopping.load(Ordering::Acquire))
        .then_some((after, last_short));
        let protection = session.audio_policy_request().protection.strength();
        if let Some(actual) = output_tuner.observe(sample, progress, protection, |frames| {
            // SAFETY: Only this worker changes the live output stream's device buffer.
            unsafe { AAudioStream_setBufferSizeInFrames(raw, frames) }
        }) {
            callback
                .state
                .buffer_frames
                .store(actual, Ordering::Relaxed);
        }
        qualifying_buffer = output_tuner.qualifying_reduction(protection);
        sample.shortfall = session.output_shortfall_scope().and_then(|scope| {
            callback
                .output_shortfall
                .snapshot(scope, counters.finished_ns)
        });
        callback.output_shortfall.begin(counters.finished_ns);
    }
    callback.state.device_sample.publish(sample);
    qualifying_buffer
}

impl Drop for Stream {
    fn drop(&mut self) {
        if let Some(callback) = &self.callback {
            callback.closing.store(true, Ordering::Release);
            if let Some(owner) = &callback.playback_owner {
                owner.revoke();
            }
            if let Some(session) = callback.session.upgrade() {
                if self.burst_output_route {
                    session.set_burst_output_route(callback.route_id, true);
                }
                if self.native_capture_route {
                    session.set_native_capture_timing_route(callback.route_id, true);
                }
            }
        }
        // SAFETY: Only the worker issues stream control operations. Successful close shuts
        // down callbacks before the userdata is freed.
        let result = unsafe {
            let raw = self.raw.as_ptr();
            AAudioStream_requestStop(raw);
            AAudioStream_close(raw)
        };
        if result != AAUDIO_OK {
            // If the platform refuses to close, it may still hold the userdata pointer.
            if let Some(callback) = self.callback.take() {
                std::mem::forget(callback);
            }
        }
    }
}

fn supervise(
    mut stream: Stream,
    session: &Arc<Session>,
    state: &Arc<StreamState>,
    route: Route,
    mut attempts: usize,
) {
    let mut opened = Instant::now();
    while let Some(error) = stream.wait_for_error(session, state) {
        state.started.store(false, Ordering::Release);
        drop(stream);
        if !matches!(route, Route::Output) {
            session.retire_capture_source();
        }
        state.buffer_frames.store(0, Ordering::Relaxed);
        let failure = device_error("AAudio device stopped", error);
        // AAudio can end its callback loop after a timed-out speaker write.
        // Reopen on the same transient failures as initial speaker startup.
        let retry_output = matches!(route, Route::Output) && retryable(&failure);
        if error != AAUDIO_ERROR_DISCONNECTED && !retry_output {
            let _ = state.failure.set(failure);
            return;
        }
        if opened.elapsed() >= STABLE_ROUTE_TIME {
            attempts = 0;
        }
        let Some(next) = reopen(session, state, route, &mut attempts, failure) else {
            return;
        };
        stream = next;
        state.started.store(true, Ordering::Release);
        opened = Instant::now();
    }
}

fn retryable(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}

fn reopen(
    session: &Arc<Session>,
    state: &Arc<StreamState>,
    route: Route,
    attempts: &mut usize,
    mut failure: io::Error,
) -> Option<Stream> {
    loop {
        let Some(delay) = reopen_delay(route, *attempts, retryable(&failure)) else {
            let _ = state.failure.set(failure);
            return None;
        };
        // A slow output can still be starting when one wait expires.
        let start_waits = if matches!(route, Route::Output) {
            2 << (*attempts).min(3)
        } else {
            1
        };
        *attempts = attempts.saturating_add(1);
        if !wait_for_reopen(state, delay) {
            return None;
        }
        match Stream::open_and_start(session, state, route, start_waits) {
            Ok(stream) => return Some(stream),
            Err(cause) => failure = cause,
        }
    }
}

fn wait_for_started(
    raw: NonNull<AAudioStream>,
    callback: &CallbackState,
    mut waits_left: usize,
) -> io::Result<()> {
    loop {
        if callback.state.stopping.load(Ordering::Acquire) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let mut next_state = 0;
        // SAFETY: The worker exclusively owns the open stream throughout this wait.
        let result = unsafe {
            AAudioStream_waitForStateChange(
                raw.as_ptr(),
                AAUDIO_STREAM_STATE_STARTING,
                &mut next_state,
                START_TIMEOUT_NS,
            )
        };
        check_result(
            "AAudio route start failed",
            callback.error.load(Ordering::Acquire),
        )?;
        if result == AAUDIO_ERROR_TIMEOUT
            && next_state == AAUDIO_STREAM_STATE_STARTING
            && waits_left > 1
        {
            waits_left -= 1;
            continue;
        }
        check_result("AAudio route did not start", result)?;
        return match next_state {
            AAUDIO_STREAM_STATE_STARTED => Ok(()),
            AAUDIO_STREAM_STATE_DISCONNECTED => Err(device_error(
                "AAudio route disconnected during startup",
                AAUDIO_ERROR_DISCONNECTED,
            )),
            _ => Err(io::Error::other(format!(
                "AAudio route entered state {next_state} during startup"
            ))),
        };
    }
}

fn reopen_delay(route: Route, attempts: usize, transient: bool) -> Option<Duration> {
    if let Some(&delay) = REOPEN_DELAYS.get(attempts) {
        return Some(delay);
    }
    if matches!(route, Route::Output) && transient {
        // Poll promptly during a headset handoff, then spend at most one open
        // attempt per second on a persistently absent output.
        return Some(Duration::from_millis(
            match attempts - REOPEN_DELAYS.len() {
                0..=6 => 250,
                7..=14 => 500,
                _ => 1_000,
            },
        ));
    }
    None
}

fn wait_for_reopen(state: &StreamState, delay: Duration) -> bool {
    let deadline = Instant::now() + delay;
    while !state.stopping.load(Ordering::Acquire) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return true;
        }
        thread::park_timeout(remaining);
    }
    false
}

fn check_result(message: &str, result: i32) -> io::Result<()> {
    if result == AAUDIO_OK {
        Ok(())
    } else {
        Err(device_error(message, result))
    }
}

fn device_error(message: &str, result: i32) -> io::Error {
    let kind = match result {
        AAUDIO_ERROR_DISCONNECTED | AAUDIO_ERROR_UNAVAILABLE | AAUDIO_ERROR_NO_SERVICE => {
            io::ErrorKind::WouldBlock
        }
        AAUDIO_ERROR_TIMEOUT => io::ErrorKind::TimedOut,
        _ => io::ErrorKind::Other,
    };
    io::Error::new(kind, format!("{message} ({result})"))
}

unsafe extern "C" fn render(
    _: *mut AAudioStream,
    user_data: *mut c_void,
    audio_data: *mut c_void,
    frames: i32,
) -> i32 {
    let output = audio_data.cast::<i16>();
    if user_data.is_null() {
        return AAUDIO_CALLBACK_RESULT_STOP;
    }
    // SAFETY: Stream keeps this state alive until AAudio has shut down callbacks.
    let callback = unsafe { &*user_data.cast::<CallbackState>() };
    if !valid_pcm_buffer(output, frames, CHANNELS) {
        callback.fail(AAUDIO_ERROR_INTERNAL);
        return AAUDIO_CALLBACK_RESULT_STOP;
    }
    let samples = frames as usize * CHANNELS;
    // SAFETY: The output stream supplies a writable buffer of this validated PCM16 shape
    // for the call. Initialize it before creating a Rust reference, then let the core fill it.
    let output = unsafe {
        output.write_bytes(0, samples);
        std::slice::from_raw_parts_mut(output, samples)
    };
    let Some(session) = callback.active_session() else {
        return AAUDIO_CALLBACK_RESULT_STOP;
    };
    let opening = !callback.opening_pcm_checked.load(Ordering::Relaxed);
    if opening {
        // The first callback can arrive long after requestStart. Leave its buffer
        // silent if we cannot exclude stale PCM and try again on the next pull.
        if frames == 0
            || !callback
                .opening_pcm
                .get()
                .is_some_and(|pcm| pcm.prepare_callback(frames as usize))
        {
            callback.finish_output(frames as u64, false);
            return AAUDIO_CALLBACK_RESULT_CONTINUE;
        }
    }
    // Snapshot before rendering so a concurrent worker poll cannot make an
    // already-started callback look newer when its result gets published.
    let window_start = callback.output_shortfall.window_start();
    let (timing, shortfall) = session.pull_playback_timed_for_output(output, callback.route_id);
    if callback.playback_owner.as_ref().is_some_and(|owner| !owner.allows_timed_handoff(timing)) {
        output.fill(0);
        callback.finish_output(frames as u64, false);
        return AAUDIO_CALLBACK_RESULT_CONTINUE;
    }
    if opening && timing.samples > 0 {
        callback.opening_pcm_checked.store(true, Ordering::Relaxed);
    }
    if let Some(shortfall) = shortfall {
        callback.output_shortfall.record(
            window_start,
            shortfall.scope,
            shortfall.requested_frames,
            shortfall.furnished_frames,
        );
    }
    // One serial callback supplies whole frames, including silence. The worker
    // separately verifies how many of those frames Android actually wrote.
    let first = callback.finish_output(frames as u64, timing.samples == samples);
    if let Some(frame_offset) = timing
        .marker_frame()
        .filter(|&offset| offset < frames as usize)
    {
        let xruns = callback.output_xruns.load(Ordering::Acquire);
        if xruns >= 0 {
            callback.output_markers.put(OutputMarker {
                frame: first + frame_offset as u64,
                xruns,
                frame_offset,
                timing,
            });
        }
    }
    AAUDIO_CALLBACK_RESULT_CONTINUE
}

unsafe fn output_timestamp(
    stream: *mut AAudioStream,
    callback: &CallbackState,
    access: &mut TimestampAccess,
    previous_xruns: i32,
) -> Option<TimestampPoll> {
    // SAFETY: The calling worker guarantees a live started stream. All out pointers are valid.
    unsafe {
        access.poll(
            || AAudioStream_getXRunCount(stream),
            || {
                let (mut frame, mut time_ns) = (-1, -1);
                match AAudioStream_getTimestamp(stream, CLOCK_MONOTONIC, &mut frame, &mut time_ns) {
                    AAUDIO_OK => DeviceTimestamp::Sample { frame, time_ns },
                    AAUDIO_ERROR_UNIMPLEMENTED => DeviceTimestamp::Unsupported,
                    AAUDIO_ERROR_UNAVAILABLE | AAUDIO_ERROR_INVALID_STATE
                        if AAudioStream_getState(stream) == AAUDIO_STREAM_STATE_STARTED =>
                    {
                        DeviceTimestamp::Miss
                    }
                    _ => DeviceTimestamp::Unavailable,
                }
            },
            || {
                let before = callback.output_frames.load(Ordering::Acquire);
                let written = AAudioStream_getFramesWritten(stream);
                let after = callback.output_frames.load(Ordering::Acquire);
                confirmed_frames(before, written, after)
            },
            previous_xruns,
        )
    }
}

unsafe extern "C" fn record<const INPUT_CHANNELS: usize>(
    _: *mut AAudioStream,
    user_data: *mut c_void,
    audio_data: *mut c_void,
    frames: i32,
) -> i32 {
    let input = audio_data.cast::<i16>();
    if user_data.is_null() {
        return AAUDIO_CALLBACK_RESULT_STOP;
    }
    // SAFETY: Stream keeps this state alive until AAudio has shut down callbacks.
    let callback = unsafe { &*user_data.cast::<CallbackState>() };
    if !valid_pcm_buffer(input, frames, INPUT_CHANNELS) {
        callback.fail(AAUDIO_ERROR_INTERNAL);
        return AAUDIO_CALLBACK_RESULT_STOP;
    }
    // SAFETY: The input stream supplies initialized PCM16 in the configured format for
    // this callback, and the worker retains the callback state until the stream closes.
    let input = unsafe { std::slice::from_raw_parts(input, frames as usize * INPUT_CHANNELS) };
    let Some(session) = callback.active_session() else {
        return AAUDIO_CALLBACK_RESULT_STOP;
    };
    let provenance = callback.capture_grant.get().map(|&grant| {
        session
            .begin_capture_with_grant(&callback.capture_producer, grant)
            .finish(frames as usize)
    });
    // Input callbacks on a stream are serial. This sender tick was observed
    // by the previous callback, so it cannot be later than this PCM's arrival.
    let route = callback.route_id;
    let before_ns = callback.previous_capture_tick.swap(
        session.observe_native_capture_witness(route),
        Ordering::Relaxed,
    );
    if INPUT_CHANNELS == 1 {
        if let Some(provenance) = provenance.as_ref() {
            session.push_mono_capture_witnessed_with_provenance(input, route, before_ns, provenance);
        } else {
            session.push_mono_capture_witnessed(input, route, before_ns);
        }
    } else if let Some(provenance) = provenance.as_ref() {
        session.push_capture_witnessed_with_provenance(input, route, before_ns, provenance);
    } else {
        session.push_capture_witnessed(input, route, before_ns);
    }
    AAUDIO_CALLBACK_RESULT_CONTINUE
}

fn valid_pcm_buffer(data: *const i16, frames: i32, channels: usize) -> bool {
    !data.is_null()
        && data.is_aligned()
        && frames >= 0
        && frames as usize <= isize::MAX as usize / (channels * std::mem::size_of::<i16>())
}

unsafe extern "C" fn on_error(_: *mut AAudioStream, user_data: *mut c_void, error: i32) {
    // SAFETY: The stream passes its still-live callback userdata back here.
    if let Some(callback) = unsafe { user_data.cast::<CallbackState>().as_ref() } {
        callback.fail(error);
    }
}

#[cfg(test)]
mod reopen_tests {
    use super::*;

    #[test]
    fn established_output_recovers_after_the_rapid_retry_window() {
        let delays: Vec<_> = (0..8)
            .map(|n| reopen_delay(Route::Output, n, true).unwrap().as_millis())
            .collect();
        assert_eq!(delays, [0, 75, 200, 250, 250, 250, 250, 250]);
        assert_eq!(
            reopen_delay(Route::Output, 10, true),
            Some(Duration::from_millis(500))
        );
        assert_eq!(
            reopen_delay(Route::Output, usize::MAX, true),
            Some(Duration::from_secs(1))
        );
        for route in [
            Route::Output,
            Route::MonoMicrophone,
            Route::StereoMicrophone,
        ] {
            assert_eq!(reopen_delay(route, 2, false), Some(REOPEN_DELAYS[2]));
            assert_eq!(reopen_delay(route, 3, false), None);
        }
        assert_eq!(reopen_delay(Route::StereoMicrophone, 3, true), None);
        assert_eq!(reopen_delay(Route::MonoMicrophone, 3, true), None);
        for error in [
            AAUDIO_ERROR_UNAVAILABLE,
            AAUDIO_ERROR_DISCONNECTED,
            AAUDIO_ERROR_NO_SERVICE,
        ] {
            assert_eq!(
                check_result("open", error).unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
        }
        assert_eq!(
            check_result("open", AAUDIO_ERROR_INTERNAL)
                .unwrap_err()
                .kind(),
            io::ErrorKind::Other
        );
    }
}
