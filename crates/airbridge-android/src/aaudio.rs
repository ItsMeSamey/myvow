use std::ffi::c_void;
use std::io;
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{mpsc, Arc, Weak};
use std::thread::{self, JoinHandle, Thread};

use airbridge_core::{Session, CHANNELS, SAMPLE_RATE};

const AAUDIO_OK: i32 = 0;
const AAUDIO_FORMAT_PCM_I16: i32 = 1;
const AAUDIO_DIRECTION_INPUT: i32 = 1;
const AAUDIO_STREAM_STATE_STARTING: i32 = 3;
const AAUDIO_STREAM_STATE_STARTED: i32 = 4;
const AAUDIO_PERFORMANCE_MODE_LOW_LATENCY: i32 = 12;
const AAUDIO_USAGE_MEDIA: i32 = 1;
const AAUDIO_ALLOW_CAPTURE_BY_SYSTEM: i32 = 2;
const AAUDIO_CALLBACK_RESULT_CONTINUE: i32 = 0;
const AAUDIO_CALLBACK_RESULT_STOP: i32 = 1;
const MICROPHONE_START_TIMEOUT_NS: i64 = 250_000_000;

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
    fn AAudioStream_getFramesPerBurst(stream: *mut AAudioStream) -> i32;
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
    error: AtomicI32,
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
        Self::start(Arc::clone(&session), Route::StereoMicrophone)
            .or_else(|_| Self::start(session, Route::MonoMicrophone))
    }

    fn start(session: Arc<Session>, route: Route) -> io::Result<Self> {
        let state = Arc::new(StreamState::default());
        let worker_state = Arc::clone(&state);
        let (ready, started) = mpsc::sync_channel(1);
        // Open, start, stop, and close exclusively on this thread.
        let worker = thread::Builder::new()
            .name("airbridge-aaudio".into())
            .spawn(move || {
                let stream = match Stream::open_and_start(session, Arc::clone(&worker_state), route)
                {
                    Ok(stream) => stream,
                    Err(error) => {
                        let _ = ready.send(Err(error));
                        return;
                    }
                };
                if ready.send(Ok(())).is_ok() {
                    while !worker_state.stopping.load(Ordering::Acquire)
                        && worker_state.error.load(Ordering::Acquire) == AAUDIO_OK
                    {
                        thread::park();
                    }
                }
                drop(stream);
            })?;
        let startup = started
            .recv()
            .unwrap_or_else(|_| Err(io::Error::other("AAudio worker exited during startup")));
        if let Err(error) = startup {
            let _ = worker.join();
            return Err(error);
        }
        Ok(Self {
            state,
            worker: Some(worker),
        })
    }

    pub(crate) fn check(&self, failure: &str) -> io::Result<()> {
        check_result(failure, self.state.error.load(Ordering::Acquire))
    }
}

impl Drop for AudioStream {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.take() {
            self.state.stopping.store(true, Ordering::Release);
            worker.thread().unpark();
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
    state: Arc<StreamState>,
    worker: Thread,
}

impl CallbackState {
    fn active_session(&self) -> Option<Arc<Session>> {
        if self.state.stopping.load(Ordering::Acquire) {
            return None;
        }
        self.session.upgrade()
    }
}

struct Stream {
    raw: NonNull<AAudioStream>,
    callback: Option<Arc<CallbackState>>,
}

impl Stream {
    fn open_and_start(
        session: Arc<Session>,
        state: Arc<StreamState>,
        route: Route,
    ) -> io::Result<Self> {
        let mut builder = ptr::null_mut();
        // SAFETY: AAudio writes the builder pointer to a live out parameter.
        check_result("AAudio builder creation failed", unsafe {
            AAudio_createStreamBuilder(&mut builder)
        })?;
        let builder = Builder(
            NonNull::new(builder).ok_or_else(|| io::Error::other("Missing AAudio builder"))?,
        );
        let callback = Arc::new(CallbackState {
            session: Arc::downgrade(&session),
            state: Arc::clone(&state),
            worker: thread::current(),
        });
        let user_data = Arc::as_ptr(&callback).cast_mut().cast::<c_void>();
        let mut raw = ptr::null_mut();
        let is_input = !matches!(route, Route::Output);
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
        let stream = Self {
            raw: NonNull::new(raw).ok_or_else(|| io::Error::other("Missing AAudio stream"))?,
            callback: Some(callback),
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
            check_result("AAudio start failed", AAudioStream_requestStart(raw))?;
            if is_input {
                let mut next_state = AAUDIO_STREAM_STATE_STARTING;
                check_result(
                    "AAudio microphone did not start",
                    AAudioStream_waitForStateChange(
                        raw,
                        AAUDIO_STREAM_STATE_STARTING,
                        &mut next_state,
                        MICROPHONE_START_TIMEOUT_NS,
                    ),
                )?;
                if next_state != AAUDIO_STREAM_STATE_STARTED {
                    return Err(io::Error::other(
                        "AAudio microphone did not reach the started state",
                    ));
                }
                check_result(
                    "AAudio microphone start failed",
                    state.error.load(Ordering::Acquire),
                )?;
            }
        }
        Ok(stream)
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        if let Some(callback) = &self.callback {
            callback.state.stopping.store(true, Ordering::Release);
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

fn check_result(message: &str, result: i32) -> io::Result<()> {
    if result == AAUDIO_OK {
        Ok(())
    } else {
        Err(io::Error::other(format!("{message} ({result})")))
    }
}

unsafe extern "C" fn render(
    _: *mut AAudioStream,
    user_data: *mut c_void,
    audio_data: *mut c_void,
    frames: i32,
) -> i32 {
    let output = audio_data.cast::<i16>();
    if user_data.is_null() || !valid_pcm_buffer(output, frames, CHANNELS) {
        return AAUDIO_CALLBACK_RESULT_STOP;
    }
    let samples = frames as usize * CHANNELS;
    // SAFETY: The output stream supplies a writable buffer of this validated PCM16 shape
    // for the call. Initialize it before creating a Rust reference, then let the core fill it.
    let output = unsafe {
        output.write_bytes(0, samples);
        std::slice::from_raw_parts_mut(output, samples)
    };
    // SAFETY: Stream keeps this state alive until AAudio has shut down callbacks.
    let callback = unsafe { &*user_data.cast::<CallbackState>() };
    let Some(session) = callback.active_session() else {
        return AAUDIO_CALLBACK_RESULT_STOP;
    };
    session.pull_playback(output);
    AAUDIO_CALLBACK_RESULT_CONTINUE
}

unsafe extern "C" fn record<const INPUT_CHANNELS: usize>(
    _: *mut AAudioStream,
    user_data: *mut c_void,
    audio_data: *mut c_void,
    frames: i32,
) -> i32 {
    let input = audio_data.cast::<i16>();
    if user_data.is_null() || !valid_pcm_buffer(input, frames, INPUT_CHANNELS) {
        return AAUDIO_CALLBACK_RESULT_STOP;
    }
    // SAFETY: The input stream supplies initialized PCM16 in the configured format for
    // this callback, and the worker retains the callback state until the stream closes.
    let input = unsafe { std::slice::from_raw_parts(input, frames as usize * INPUT_CHANNELS) };
    let callback = unsafe { &*user_data.cast::<CallbackState>() };
    let Some(session) = callback.active_session() else {
        return AAUDIO_CALLBACK_RESULT_STOP;
    };
    if INPUT_CHANNELS == 1 {
        crate::push_mono(&session, input);
    } else {
        session.push_capture(input);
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
    let callback = unsafe { &*user_data.cast::<CallbackState>() };
    callback.state.error.store(error, Ordering::Release);
    callback.worker.unpark();
}
