use std::collections::HashMap;
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, TryLockError};
use std::time::{Duration, Instant};

use airbridge_core::{
    monotonic_ns, AudioDiagnostics, CaptureAcquisition, CaptureProducer, CaptureProvenance, CaptureTiming, Config, LatencyOrigin,
    LatencySnapshot, Mode, OpusSignal, PairingKey, ReceiveBurstAuthorization, ReceiveBurstScope,
    SendChannels, SendCodec, SendCodecPreference, SendGrant, Session, SoftTimeoutState, CHANNELS, PACKET_FRAMES,
};
use jni::objects::{JByteBuffer, JClass, JObject, JString, JValue};
use jni::signature::{Primitive, ReturnType};
use jni::sys::{jboolean, jint, jlong, jlongArray, jobject, jstring, JNI_FALSE};
use jni::JNIEnv;

#[cfg(target_os = "android")]
mod aaudio;
#[cfg(any(target_os = "android", test))]
mod aaudio_device;
mod aaudio_diagnostics;
#[cfg(any(target_os = "android", test))]
mod aaudio_timing;
mod discovery;
mod media;
mod preferences;
mod receive_burst;
mod routes;
#[cfg(target_os = "android")]
use aaudio::AudioStream;

#[cfg(not(target_os = "android"))]
struct AudioStream;

#[cfg(not(target_os = "android"))]
impl AudioStream {
    fn playback(_: Arc<Session>) -> io::Result<Self> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "AAudio playback requires Android",
        ))
    }

    fn microphone(_: Arc<Session>) -> io::Result<Self> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "AAudio microphone capture requires Android",
        ))
    }

    fn started(&self) -> bool {
        false
    }

    fn request_stop(&self) {}

    fn check(&self, _: &str) -> io::Result<()> {
        Ok(())
    }

    fn buffer_frames(&self) -> i32 {
        0
    }

    fn output_device_xruns(&self, _: u64) -> Option<(u64, u32)> {
        None
    }

    fn append_timing_diagnostics(&self, _: &Session, _: u64, row: &mut String) {
        row.push_str(" aaudio_timing_state=unsupported_platform");
    }

    fn append_device_diagnostics(
        &self,
        _: &str,
        _: u64,
        _: Option<(&Session, (u64, u64))>,
        _: &mut String,
    ) {
    }
}

struct ActiveSession {
    microphone: Option<AudioStream>,
    input_transition: bool,
    playback: Option<AudioStream>,
    record_capture: Option<Arc<RecordCapture>>,
    record_preparation: Option<RecordPreparation<SendGrant>>,
    last_record_token: jlong,
    session: Arc<Session>,
    diagnostics: AudioDiagnostics,
}

// Each AudioRecord activation has its own publication gate. Reading from the
// Android device never holds it, so revoking an input can discard a late read.
struct RecordCapture {
    target: Mutex<Option<Arc<Session>>>,
    capture_producer: CaptureProducer,
    continuity: CaptureContinuity<SendGrant>,
}

const RECORD_WAITING: jint = 0;
const RECORD_READY: jint = 1;
const RECORD_RETIRED: jint = -1;

#[derive(Clone, Copy, PartialEq, Eq)]
enum RecordPhase { Waiting, Ready, Starting, Started, Retired }

struct RecordPreparation<G> {
    token: jlong,
    phase: RecordPhase,
    grant: Option<G>,
    source_prepared: bool,
}

impl<G: Copy + Eq> RecordPreparation<G> {
    fn new(token: jlong) -> Self {
        Self { token, phase: RecordPhase::Waiting, grant: None, source_prepared: false }
    }

    fn ready(&mut self, committed: Option<G>, durable: G, paused: bool, ended: bool) -> jint {
        if !matches!(self.phase, RecordPhase::Waiting | RecordPhase::Ready) {
            return RECORD_RETIRED;
        }
        if ended || self.grant.is_some_and(|original| original != durable) {
            self.phase = RecordPhase::Retired;
            return RECORD_RETIRED;
        }
        if paused || !self.source_prepared {
            return RECORD_WAITING;
        }
        let Some(current) = committed.filter(|current| *current == durable) else {
            return RECORD_WAITING;
        };
        if self.grant.is_none() {
            self.grant = Some(current);
        }
        self.phase = RecordPhase::Ready;
        RECORD_READY
    }

    fn start(&mut self, committed: Option<G>, durable: G, paused: bool, ended: bool) -> jint {
        // A provider may only start with the grant pinned before it opened.
        if self.phase != RecordPhase::Ready || self.grant.is_none() {
            if self.phase == RecordPhase::Waiting {
                self.phase = RecordPhase::Retired;
            }
            return RECORD_RETIRED;
        }
        let status = self.ready(committed, durable, paused, ended);
        if status == RECORD_READY {
            self.phase = RecordPhase::Starting;
        }
        status
    }

    fn started(&mut self, durable: G, ended: bool) -> bool {
        if self.phase != RecordPhase::Starting {
            return false;
        }
        if ended || self.grant != Some(durable) {
            self.phase = RecordPhase::Retired;
            return false;
        }
        self.phase = RecordPhase::Started;
        true
    }
}

struct CaptureContinuity<G> {
    original: Option<G>,
    unqualified: AtomicBool,
}

impl<G: Copy + Eq> CaptureContinuity<G> {
    fn new(original: Option<G>) -> Self {
        Self { original, unqualified: AtomicBool::new(original.is_none()) }
    }

    fn observe_grant(&self, current: G) -> bool {
        if self.original != Some(current) {
            self.unqualify();
        }
        self.read_is_unqualified(false)
    }

    fn unqualify(&self) {
        self.unqualified.store(true, Ordering::Release);
    }

    fn read_is_unqualified(&self, before_read: bool) -> bool {
        before_read || self.unqualified.load(Ordering::Acquire)
    }
}

impl RecordCapture {
    #[cfg(test)]
    fn new(session: Option<Arc<Session>>) -> Arc<Self> {
        let grant = session.as_ref().map(|session| session.capture_grant());
        Self::with_grant(session, grant)
    }

    fn with_grant(session: Option<Arc<Session>>, grant: Option<SendGrant>) -> Arc<Self> {
        let continuity = CaptureContinuity::new(grant);
        Arc::new(Self {
            target: Mutex::new(session),
            capture_producer: CaptureProducer::new(),
            continuity,
        })
    }

    fn target(&self) -> MutexGuard<'_, Option<Arc<Session>>> {
        self.target
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn unqualify_continuity(&self) {
        // Provider backlog cannot acquire a new continuity proof after a
        // failed native replacement. Only a new activation clears this latch.
        self.continuity.unqualify();
    }

    fn read_is_unqualified(&self, before_read: bool) -> bool {
        self.continuity.read_is_unqualified(before_read)
    }

    fn begin_read(&self) -> Option<(CaptureAcquisition, bool)> {
        let target = self.target();
        let session = target.as_deref()?;
        let grant = session.capture_grant();
        let unqualified = self.continuity.observe_grant(grant);
        let original = self.continuity.original?;
        Some((session.begin_capture_with_grant(&self.capture_producer, original), unqualified))
    }

    fn finish_read(
        &self,
        acquisition: CaptureAcquisition,
        frames: usize,
        unqualified_before_read: bool,
    ) -> CaptureProvenance {
        let provenance = acquisition.finish(frames);
        if self.read_is_unqualified(unqualified_before_read) {
            provenance.unqualified_frames(frames)
        } else {
            provenance
        }
    }
}

#[cfg(any(target_os = "android", test))]
fn start_with_capture_grant<G, T>(grant: &OnceLock<G>, original: G, start: impl FnOnce() -> T) -> T {
    // Native startup may call back synchronously. An activation's first grant
    // must already be visible, and a later attempt must not replace it.
    let _ = grant.set(original);
    start()
}

#[cfg(any(target_os = "android", test))]
fn require_current_capture_grant<G: Copy + Eq>(
    original: G,
    current: Option<G>,
    stopping: bool,
) -> io::Result<()> {
    if current != Some(original) || stopping {
        return Err(io::ErrorKind::Interrupted.into());
    }
    Ok(())
}

#[cfg(any(target_os = "android", test))]
fn start_with_current_capture_grant<G: Copy + Eq, T>(
    installed: &OnceLock<G>,
    original: G,
    current: impl FnOnce() -> Option<G>,
    stopping: impl FnOnce() -> bool,
    start: impl FnOnce() -> T,
) -> io::Result<T> {
    require_current_capture_grant(original, current(), stopping())?;
    if installed.get().is_some_and(|grant| *grant != original) {
        return Err(io::ErrorKind::Interrupted.into());
    }
    Ok(start_with_capture_grant(installed, original, start))
}

fn finish_capture_source_transition(
    keep_active: impl FnOnce() -> bool,
    retire: impl FnOnce(),
    revoke: impl FnOnce(),
) {
    // Call only with the previous publication owner quiesced. Retirement clears
    // its queued PCM before an explicitly selected successor may acquire more.
    retire();
    if !keep_active() {
        revoke();
    }
}

#[cfg(any(target_os = "android", test))]
struct CaptureActivationGuard<F: FnOnce()> {
    revoke: Option<F>,
}

#[cfg(any(target_os = "android", test))]
impl<F: FnOnce()> CaptureActivationGuard<F> {
    fn new(revoke: F) -> Self { Self { revoke: Some(revoke) } }
    fn commit(&mut self) { self.revoke = None; }
}

#[cfg(any(target_os = "android", test))]
impl<F: FnOnce()> Drop for CaptureActivationGuard<F> {
    fn drop(&mut self) {
        if let Some(revoke) = self.revoke.take() { revoke(); }
    }
}

#[cfg(any(target_os = "android", test))]
fn activate_pending_capture<T>(
    stopping: impl Fn() -> bool,
    ready: impl Fn() -> bool,
    mut wait: impl FnMut(),
    mut open: impl FnMut(bool) -> io::Result<T>,
) -> io::Result<(T, bool)> {
    loop {
        if stopping() { return Err(io::ErrorKind::Interrupted.into()); }
        if !ready() {
            wait();
            continue;
        }
        for mono in [false, true] {
            if stopping() { return Err(io::ErrorKind::Interrupted.into()); }
            match open(mono) {
                Ok(stream) => return Ok((stream, mono)),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => break,
                Err(error) if mono => return Err(error),
                Err(_) => {}
            }
        }
        // An ownership change only retries from a closed, unstarted backend.
        wait();
    }
}

#[test]
fn native_start_installs_original_capture_grant_before_first_callback() {
    let grant = OnceLock::new();
    let first_callback = start_with_capture_grant(&grant, 7_u64, || grant.get().copied());
    assert_eq!(first_callback, Some(7));
    let later_callback = start_with_capture_grant(&grant, 11, || grant.get().copied());
    assert_eq!(later_callback, Some(7));
}

#[test]
fn native_input_waits_for_initial_owner_before_opening_hardware() {
    use std::cell::Cell;
    let ready = Cell::new(false);
    let waits = Cell::new(0);
    let opens = Cell::new(0);
    let result = activate_pending_capture(
        || false,
        || ready.get(),
        || { waits.set(waits.get() + 1); ready.set(true); },
        |mono| {
            assert!(ready.get());
            assert!(!mono);
            opens.set(opens.get() + 1);
            Ok(())
        },
    ).unwrap();
    assert_eq!(result, ((), false));
    assert_eq!(waits.get(), 1);
    assert_eq!(opens.get(), 1);
}

#[test]
fn pending_native_input_cancels_without_opening_hardware() {
    use std::cell::Cell;
    let stopping = Cell::new(false);
    let result = activate_pending_capture::<()>(
        || stopping.get(),
        || false,
        || stopping.set(true),
        |_| panic!("canceled activation opened hardware"),
    );
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted);
}

#[test]
fn cancellation_during_open_revokes_without_requesting_start() {
    use std::cell::Cell;
    let stopping = Cell::new(false);
    let revoked = Cell::new(false);
    let starts = Cell::new(0);
    let result = activate_pending_capture::<()>(
        || stopping.get(),
        || true,
        || {},
        |_| {
            let _activation = CaptureActivationGuard::new(|| revoked.set(true));
            let installed = OnceLock::new();
            start_with_current_capture_grant(&installed, 7,
                || { stopping.set(true); Some(7) },
                || stopping.get(),
                || { starts.set(starts.get() + 1); })
        },
    );
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted);
    assert!(revoked.get());
    assert_eq!(starts.get(), 0);
}

#[test]
fn authority_change_during_open_retries_with_a_clean_activation() {
    use std::cell::Cell;
    let owner = Cell::new(7);
    let opens = Cell::new(0);
    let starts = Cell::new(0);
    let result = activate_pending_capture(
        || false,
        || true,
        || {},
        |mono| {
            assert!(!mono, "ownership retry must not select mono fallback");
            opens.set(opens.get() + 1);
            let original = owner.get();
            let installed = OnceLock::new();
            if opens.get() == 1 { owner.set(11); }
            let mut activation = CaptureActivationGuard::new(|| {});
            let started = start_with_current_capture_grant(&installed, original,
                || Some(owner.get()), || false,
                || { starts.set(starts.get() + 1); installed.get().copied() })?;
            activation.commit();
            Ok(started)
        },
    ).unwrap();
    assert_eq!(result, (Some(11), false));
    assert_eq!(opens.get(), 2);
    assert_eq!(starts.get(), 1);
}

#[test]
fn same_peer_renewal_with_same_grant_keeps_one_native_activation() {
    use std::cell::Cell;
    let binding = Cell::new(1);
    let starts = Cell::new(0);
    let installed = OnceLock::new();
    let first = start_with_current_capture_grant(&installed, 7,
        || { binding.set(2); Some(7) }, || false,
        || { starts.set(starts.get() + 1); installed.get().copied() }).unwrap();
    assert_eq!(first, Some(7));
    assert_eq!(binding.get(), 2);
    binding.set(3);
    // A running stream does not invoke startup or replace its grant on renewal.
    assert_eq!(installed.get(), Some(&7));
    assert_eq!(starts.get(), 1);
}

#[test]
fn pending_native_input_keeps_stereo_to_mono_fallback() {
    let mut attempts = Vec::new();
    let result = activate_pending_capture(|| false, || true,
        || panic!("device fallback must not wait for ownership"),
        |mono| {
            attempts.push(mono);
            if mono { Ok(()) } else { Err(io::ErrorKind::Unsupported.into()) }
        },
    ).unwrap();
    assert_eq!(result, ((), true));
    assert_eq!(attempts, [false, true]);
}

#[test]
fn disabled_capture_source_reenables_before_pending_owner_wait() {
    use std::cell::Cell;
    let generation = Cell::new(1_u64);
    let current = Cell::new(Some(1_u64));
    let retire = || {
        generation.set(generation.get() + 1);
        current.set(Some(generation.get()));
    };
    finish_capture_source_transition(|| false, retire, || current.set(None));
    assert_eq!(current.get(), None);
    finish_capture_source_transition(|| true, retire, || current.set(None));
    let result = activate_pending_capture(
        || false,
        || current.get().is_some(),
        || panic!("new explicit activation must publish before waiting for a peer"),
        |_| Ok(current.get()),
    ).unwrap();
    assert_eq!(result, (Some(3), false));
}

#[test]
fn capture_transition_does_not_leave_a_successor_after_consent_loss() {
    use std::cell::Cell;
    let paused = Cell::new(false);
    let current = Cell::new(Some(1_u64));
    finish_capture_source_transition(
        || !paused.get(),
        || { current.set(Some(2)); paused.set(true); },
        || current.set(None),
    );
    assert_eq!(current.get(), None);
}

#[test]
fn failed_native_replacement_preserves_framework_pcm_without_new_continuity() {
    use std::cell::Cell;
    let continuity = CaptureContinuity::new(Some(7_u64));
    let original_acquisition = 7_u64;
    let before_read = continuity.observe_grant(original_acquisition);
    assert!(!before_read);
    let current = Cell::new(None);
    // The actual failed-open path holds the same gate while restoring the
    // framework source. Useful PCM remains usable, but not continuity proof.
    continuity.unqualify();
    finish_capture_source_transition(|| true, || current.set(Some(11)), || current.set(None));
    assert_eq!(original_acquisition, 7);
    assert_eq!(current.get(), Some(11));
    assert!(continuity.read_is_unqualified(before_read));
    for _ in 0..3 {
        let before_read = continuity.observe_grant(11);
        assert!(continuity.read_is_unqualified(before_read));
    }
    let replacement = CaptureContinuity::new(Some(11));
    assert!(!replacement.read_is_unqualified(false));
    assert!(replacement.read_is_unqualified(true));
}

#[test]
fn framework_first_authentication_cannot_qualify_existing_provider_backlog() {
    let continuity = CaptureContinuity::new(Some((7_u64, false)));
    assert!(!continuity.observe_grant((7, false)));
    assert!(continuity.observe_grant((7, true)));
    assert!(continuity.observe_grant((7, true)));
    assert!(continuity.observe_grant((7, false)));
    assert!(CaptureContinuity::new(None).observe_grant((7, true)));
}

#[test]
fn framework_same_peer_renewal_preserves_grant_but_source_change_quarantines() {
    let continuity = CaptureContinuity::new(Some(7_u64));
    for _ in 0..3 {
        assert!(!continuity.observe_grant(7));
    }
    assert!(continuity.observe_grant(11));
    assert!(continuity.observe_grant(7));
}

#[test]
fn bound_framework_capture_uses_real_grants_and_keeps_unqualified_pcm_usable() {
    fn committed(session: &Session) -> SendGrant {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if let Some(grant) = session.capture_activation_grant() {
                return grant;
            }
            assert!(Instant::now() < deadline, "capture authority was not committed");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    let bind = "127.0.0.1:0".parse().unwrap();
    let key = PairingKey::generate().unwrap();
    let sender = Arc::new(Session::start(Config { bind, mode: Mode::Host, key: key.clone() }).unwrap());
    let peer = Session::start(Config { bind, mode: Mode::Join(sender.local_addr()), key }).unwrap();
    let original_grant = committed(&sender);
    committed(&peer);

    // Use the production RecordCapture constructor and read helpers after the
    // real public Session handshake; no grant or capture binding is fabricated.
    let capture = RecordCapture::new(Some(Arc::clone(&sender)));
    let (acquired, unqualified) = capture.begin_read().unwrap();
    assert!(!unqualified);
    let original = capture.finish_read(acquired, 8, unqualified);
    assert!(original.snapshot_single_detail().is_some());
    let original_summary = original.grant_summary();

    let (in_flight, unqualified_before_read) = capture.begin_read().unwrap();
    sender.retire_capture_source();
    assert_ne!(committed(&sender), original_grant);
    capture.unqualify_continuity();
    let late = capture.finish_read(in_flight, 8, unqualified_before_read);
    assert_eq!(late.grant_summary(), original_summary);
    assert!(late.snapshot_single_detail().is_none());
    let (acquired, unqualified) = capture.begin_read().unwrap();
    assert!(unqualified, "the old provider activation must stay quarantined");
    let continued = capture.finish_read(acquired, 8, unqualified);
    assert!(continued.snapshot_single_detail().is_none());
    assert_eq!(continued.grant_summary(), original_summary);
    assert_eq!(original.grant_summary(), original_summary);

    // The metadata quarantine does not add a PCM admission refusal. A transient
    // capture-writer collision may retry the same immutable block unchanged.
    let pcm = [123_i16; 8 * CHANNELS];
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let accepted = sender.push_capture_with_provenance(&pcm, &continued);
        if accepted != 0 {
            assert_eq!(accepted, pcm.len());
            break;
        }
        assert!(Instant::now() < deadline, "ordinary framework PCM was not admitted");
        std::thread::sleep(Duration::from_millis(1));
    }

    let replacement = RecordCapture::new(Some(Arc::clone(&sender)));
    let (acquired, unqualified) = replacement.begin_read().unwrap();
    assert!(!unqualified);
    assert!(replacement.finish_read(acquired, 8, unqualified).snapshot_single_detail().is_some());
    capture.target().take();
    assert!(capture.begin_read().is_none());
}

#[test]
fn completed_native_start_rechecks_durable_grant_without_reticketing() {
    let installed = OnceLock::new();
    start_with_current_capture_grant(&installed, 7_u64, || Some(7), || false, || ()).unwrap();
    // A same-peer publication leaves durable authority unchanged after start.
    assert!(require_current_capture_grant(7, Some(7), false).is_ok());
    assert_eq!(require_current_capture_grant(7, Some(11), false).unwrap_err().kind(),
        io::ErrorKind::Interrupted);
    assert_eq!(require_current_capture_grant(7, Some(7), true).unwrap_err().kind(),
        io::ErrorKind::Interrupted);
    assert_eq!(installed.get(), Some(&7));
}

#[test]
fn record_token_waits_then_pins_one_original_grant() {
    let mut owner = RecordPreparation::new(1);
    assert_eq!(owner.ready(None, 7_u64, false, false), RECORD_WAITING);
    assert!(owner.grant.is_none());
    assert_eq!(owner.start(Some(7), 7, false, false), RECORD_RETIRED);
    assert!(owner.grant.is_none());
    assert_eq!(owner.ready(Some(7), 7, false, false), RECORD_RETIRED);
    let mut owner = RecordPreparation::new(2);
    owner.source_prepared = true;
    assert_eq!(owner.ready(Some(7), 7, false, false), RECORD_READY);
    assert_eq!(owner.ready(None, 7, false, false), RECORD_WAITING);
    assert_eq!(owner.grant, Some(7));
    assert_eq!(owner.ready(Some(7), 7, false, false), RECORD_READY);
    assert_eq!(owner.start(Some(7), 7, false, false), RECORD_READY);
    assert!(!owner.started(11, false));
    assert_eq!(owner.grant, Some(7));
    assert_eq!(owner.ready(Some(11), 11, false, false), RECORD_RETIRED);
    assert_eq!(owner.start(Some(11), 11, false, false), RECORD_RETIRED);
}

#[test]
fn stale_record_token_cancel_cannot_take_a_successor() {
    let mut owner = Some(RecordPreparation::<u64>::new(2));
    assert!(!take_record_preparation(&mut owner, 1));
    assert_eq!(owner.as_ref().unwrap().token, 2);
    assert!(take_record_preparation(&mut owner, 2));
    assert!(!take_record_preparation(&mut owner, 2));
}

#[test]
fn record_token_start_rejects_stop_and_allows_unchanged_authority() {
    let mut stopped = RecordPreparation::new(1);
    stopped.source_prepared = true;
    assert_eq!(stopped.ready(Some(7_u64), 7, false, false), RECORD_READY);
    assert_eq!(stopped.start(Some(7), 7, false, false), RECORD_READY);
    assert!(!stopped.started(7, true));
    let mut current = RecordPreparation::new(2);
    current.source_prepared = true;
    assert_eq!(current.ready(Some(7), 7, false, false), RECORD_READY);
    assert_eq!(current.start(None, 7, false, false), RECORD_WAITING);
    assert_eq!(current.start(Some(7), 7, false, false), RECORD_READY);
    assert!(current.started(7, false));
    assert!(current.phase == RecordPhase::Started);
}

#[cfg(test)]
struct RecordTestHandle(jlong);

#[test]
fn prepared_framework_token_reaches_started_reads_and_isolates_stale_close() {
    let (handle, sender, key) = record_test_host();
    let token = prepare_record_capture(handle.0).unwrap();
    assert!(token > 0);
    assert_eq!(record_capture_ready(handle.0, token, false).unwrap(), RECORD_WAITING);
    assert!(sessions().active.get(&handle.0).unwrap().record_capture.is_none());
    assert!(record_capture(handle.0, token).unwrap().is_none());
    let _peer = Session::start(Config {
        bind: "127.0.0.1:0".parse().unwrap(), mode: Mode::Join(sender.local_addr()), key,
    }).unwrap();
    wait_record_ready(handle.0, token);
    let prepared = sessions().active.get(&handle.0).unwrap().record_capture.clone().unwrap();
    assert_eq!(record_capture_ready(handle.0, token, false).unwrap(), RECORD_READY);
    assert!(Arc::ptr_eq(&prepared,
        sessions().active.get(&handle.0).unwrap().record_capture.as_ref().unwrap()));
    start_record_when_ready(handle.0, token);
    assert!(record_capture(handle.0, token).unwrap().is_none());
    // This models the post-start return, not actual AudioRecord hardware.
    assert!(record_capture_started(handle.0, token).unwrap());
    let running = record_capture(handle.0, token).unwrap().unwrap();
    assert!(Arc::ptr_eq(&prepared, &running));
    let mut summary = None;
    for _ in 0..3 {
        let same = record_capture(handle.0, token).unwrap().unwrap();
        assert!(std::ptr::eq(&running.capture_producer, &same.capture_producer));
        let (acquired, unqualified) = same.begin_read().unwrap();
        assert!(!unqualified);
        let proof = same.finish_read(acquired, 8, unqualified);
        assert!(proof.snapshot_single_detail().is_some());
        assert_eq!(proof.grant_summary(), *summary.get_or_insert(proof.grant_summary()));
    }
    cancel_record_capture(handle.0, token).unwrap();
    assert!(running.begin_read().is_none());
    let successor = prepare_record_capture(handle.0).unwrap();
    assert!(successor > token);
    wait_record_ready(handle.0, successor);
    let current = sender.capture_grant();
    cancel_record_capture(handle.0, token).unwrap();
    assert_eq!(sender.capture_grant(), current);
    assert_eq!(record_capture_ready(handle.0, token, false).unwrap(), RECORD_RETIRED);
    assert_eq!(record_capture_ready(handle.0, token, true).unwrap(), RECORD_RETIRED);
    start_record_when_ready(handle.0, successor);
    sender.revoke_capture_handoff();
    assert!(!record_capture_started(handle.0, successor).unwrap());
    assert!(record_capture(handle.0, successor).unwrap().is_none());
}

#[cfg(test)]
impl Drop for RecordTestHandle {
    fn drop(&mut self) { stop_session(self.0); }
}

#[test]
fn terminal_waiting_record_owner_retires_without_opening_a_provider() {
    let (handle, session, _key) = record_test_host();
    let token = prepare_record_capture(handle.0).unwrap();
    assert_eq!(record_capture_ready(handle.0, token, false).unwrap(), RECORD_WAITING);
    session.shutdown();
    assert_eq!(record_capture_ready(handle.0, token, false).unwrap(), RECORD_RETIRED);
    assert_eq!(record_capture_ready(handle.0, token, true).unwrap(), RECORD_RETIRED);
    assert!(!record_capture_started(handle.0, token).unwrap());
    assert!(sessions().active.get(&handle.0).unwrap().record_capture.is_none());
    cancel_record_capture(handle.0, token).unwrap();
    assert_eq!(prepare_record_capture(handle.0).unwrap(), 0);
    cancel_record_capture(0, token).unwrap();
    assert_eq!(record_capture_ready(0, token, false).unwrap(), RECORD_RETIRED);
    assert!(record_capture(0, token).unwrap().is_none());
}

#[test]
fn framework_transport_pause_prepares_source_once_and_preserves_pinned_owner() {
    use std::cell::Cell;
    let (handle, session, key) = record_test_host();
    let _peer = Session::start(Config {
        bind: "127.0.0.1:0".parse().unwrap(), mode: Mode::Join(session.local_addr()), key,
    }).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while session.capture_activation_grant().is_none() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(1));
    }
    let before = session.capture_grant();
    let token = prepare_record_capture(handle.0).unwrap();
    assert_eq!(session.capture_grant(), before);
    for _ in 0..3 {
        assert_eq!(record_capture_ready_with_pause(handle.0, token, false, |_| true).unwrap(), RECORD_WAITING);
        assert_eq!(session.capture_grant(), before);
        assert!(sessions().active.get(&handle.0).unwrap().record_capture.is_none());
    }
    // Real registry/source publication, with only its pause observation injected.
    let status = record_capture_ready_with_pause(handle.0, token, false, |_| false).unwrap();
    assert!(matches!(status, RECORD_READY | RECORD_WAITING));
    wait_record_ready(handle.0, token);
    let prepared = session.capture_grant();
    assert_ne!(prepared, before);
    let gate = sessions().active.get(&handle.0).unwrap().record_capture.clone().unwrap();
    for paused in [true, false, true, false] {
        let status = record_capture_ready_with_pause(handle.0, token, false, |_| paused).unwrap();
        if paused { assert_eq!(status, RECORD_WAITING); }
        else {
            assert!(matches!(status, RECORD_READY | RECORD_WAITING));
            wait_record_ready(handle.0, token);
        }
        assert_eq!(session.capture_grant(), prepared);
        assert!(Arc::ptr_eq(&gate, sessions().active.get(&handle.0).unwrap().record_capture.as_ref().unwrap()));
    }
    cancel_record_capture(handle.0, token).unwrap();
    let token = prepare_record_capture(handle.0).unwrap();
    let observations = Cell::new(0);
    assert_eq!(record_capture_ready_with_pause(handle.0, token, false, |_| {
        observations.set(observations.get() + 1);
        observations.get() > 1
    }).unwrap(), RECORD_WAITING);
    let after_race = session.capture_grant();
    // A compensating revoke would leave this prepared token unable to become
    // ready; transient binding publication is allowed its bounded normal retry.
    wait_record_ready(handle.0, token);
    assert_eq!(session.capture_grant(), after_race);
    assert_eq!(record_capture_ready_with_pause(handle.0, token, true, |_| true).unwrap(), RECORD_WAITING);
    start_record_when_ready(handle.0, token);
    // Post-start commit consults durable ownership and terminal lifetime only;
    // transport admission can pause independently after the provider has started.
    assert!(record_capture_started(handle.0, token).unwrap());
    assert!(record_capture(handle.0, token).unwrap().is_some());
}

#[test]
fn record_token_exhaustion_never_wraps_or_retires_another_source() {
    let (handle, session, _key) = record_test_host();
    sessions().active.get_mut(&handle.0).unwrap().last_record_token = jlong::MAX;
    let grant = session.capture_grant();
    assert!(prepare_record_capture(handle.0).is_err());
    assert_eq!(session.capture_grant(), grant);
    assert_eq!(sessions().active.get(&handle.0).unwrap().last_record_token, jlong::MAX);
}

#[cfg(test)]
fn record_test_host() -> (RecordTestHandle, Arc<Session>, PairingKey) {
    let key = PairingKey::generate().unwrap();
    let session = Session::start(Config {
        bind: "127.0.0.1:0".parse().unwrap(), mode: Mode::Host, key: key.clone(),
    }).unwrap();
    let handle = RecordTestHandle(register_session(Ok(session), JNI_FALSE).unwrap());
    let session = Arc::clone(&sessions().active.get(&handle.0).unwrap().session);
    (handle, session, key)
}

#[cfg(test)]
fn wait_record_ready(handle: jlong, token: jlong) {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let status = record_capture_ready(handle, token, false).unwrap();
        if status == RECORD_READY { return; }
        assert_eq!(status, RECORD_WAITING);
        assert!(Instant::now() < deadline, "prepared record source did not become ready");
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[cfg(test)]
fn start_record_when_ready(handle: jlong, token: jlong) {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let ready = record_capture_ready(handle, token, false).unwrap();
        assert!(matches!(ready, RECORD_READY | RECORD_WAITING));
        if ready == RECORD_READY {
            let started = record_capture_ready(handle, token, true).unwrap();
            if started == RECORD_READY { return; }
            assert_eq!(started, RECORD_WAITING);
        }
        assert!(Instant::now() < deadline, "prepared input did not reach its start boundary");
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[derive(Default)]
struct SessionRegistry {
    last_handle: jlong,
    active: HashMap<jlong, ActiveSession>,
}

fn session_registry() -> &'static Mutex<SessionRegistry> {
    static SESSIONS: OnceLock<Mutex<SessionRegistry>> = OnceLock::new();
    SESSIONS.get_or_init(Mutex::default)
}

fn sessions() -> MutexGuard<'static, SessionRegistry> {
    session_registry()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

// Opening a replacement speaker must wait for the old callback to drain.
// Media commands and status readers never take this hardware transition lock.
fn speaker_transition() -> MutexGuard<'static, ()> {
    static TRANSITION: Mutex<()> = Mutex::new(());
    TRANSITION
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

// Hardware input operations may wait for Android. Serialize their ownership
// without holding the registry used by status, media and route controls.
// Always acquire this before the registry (and before the speaker transition
// when removing a whole session).
fn input_transition() -> MutexGuard<'static, ()> {
    static TRANSITION: Mutex<()> = Mutex::new(());
    TRANSITION
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

enum BridgeError {
    Input(&'static str),
    Inactive,
    MissingReservation,
    Io(String),
    Jni,
}

impl From<jni::errors::Error> for BridgeError {
    fn from(_: jni::errors::Error) -> Self {
        Self::Jni
    }
}

fn jni_call<'local, T>(
    mut env: JNIEnv<'local>,
    fallback: T,
    operation: impl FnOnce(&mut JNIEnv<'local>) -> Result<T, BridgeError>,
) -> T {
    match operation(&mut env) {
        Ok(value) => value,
        Err(error) => {
            if matches!(env.exception_check(), Ok(false)) {
                let (class, message) = match &error {
                    BridgeError::Input(message) => ("java/lang/IllegalArgumentException", *message),
                    BridgeError::Inactive => {
                        ("java/lang/IllegalStateException", "Session is not active")
                    }
                    BridgeError::MissingReservation => (
                        "java/lang/IllegalStateException",
                        "Discovered connection reservation is not available",
                    ),
                    BridgeError::Io(message) => ("java/io/IOException", message.as_str()),
                    BridgeError::Jni => {
                        ("java/lang/RuntimeException", "JNI bridge operation failed")
                    }
                };
                let _ = env.throw_new(class, message);
            }
            fallback
        }
    }
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeBridge_generateKey(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
) -> jstring {
    jni_call(env, std::ptr::null_mut(), |env| {
        let key = PairingKey::generate().map_err(|error| {
            BridgeError::Io(format!("Pairing key generation failed: {}", error.kind()))
        })?;
        Ok(env.new_string(key.to_string())?.into_raw())
    })
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeBridge_start(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    bind: JString<'_>,
    peer: JString<'_>,
    key: JString<'_>,
    playback: jboolean,
) -> jlong {
    jni_call(env, 0, |env| {
        let bind = String::from(env.get_string(&bind)?)
            .parse::<SocketAddr>()
            .map_err(|_| BridgeError::Input("Bind must be a numeric socket address"))?;
        let mode = if peer.is_null() {
            Mode::Host
        } else {
            Mode::Join(
                String::from(env.get_string(&peer)?)
                    .parse()
                    .map_err(|_| BridgeError::Input("Peer must be a numeric socket address"))?,
            )
        };
        let key = {
            let java_key = env.get_string(&key)?;
            std::str::from_utf8(java_key.to_bytes())
                .ok()
                .and_then(|value| value.parse::<PairingKey>().ok())
                .ok_or(BridgeError::Input(
                    "Expected a 64-digit hexadecimal pairing key",
                ))?
        };

        register_session(Session::start(Config { bind, mode, key }), playback)
    })
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeBridge_startDiscovered(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    reservation: JString<'_>,
    playback: jboolean,
) -> jlong {
    jni_call(env, 0, |env| {
        let token = String::from(env.get_string(&reservation)?);
        let (config, socket) =
            discovery::take_reservation(&token).ok_or(BridgeError::MissingReservation)?;
        register_session(
            Session::start_with_socket(config, socket).map(|session| {
                session.enable_same_socket_continuation();
                session
            }),
            playback,
        )
    })
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeBridge_discardDiscovered(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    reservation: JString<'_>,
) {
    jni_call(env, (), |env| {
        let token = String::from(env.get_string(&reservation)?);
        drop(discovery::take_reservation(&token));
        Ok(())
    })
}

fn register_session(
    session: io::Result<Session>,
    playback: jboolean,
) -> Result<jlong, BridgeError> {
    let session = session
        .map_err(|error| BridgeError::Io(format!("Transport start failed: {}", error.kind())))?;
    let mut active = ActiveSession {
        microphone: None,
        input_transition: false,
        playback: None,
        record_capture: None,
        record_preparation: None,
        last_record_token: 0,
        session: Arc::new(session),
        diagnostics: AudioDiagnostics::default(),
    };
    let _transition = (playback != JNI_FALSE).then(speaker_transition);
    if playback != JNI_FALSE {
        active.enable_playback()?;
    }
    let mut sessions = sessions();
    let handle = sessions
        .last_handle
        .checked_add(1)
        .ok_or_else(|| BridgeError::Io("Native session handles exhausted".into()))?;
    sessions.last_handle = handle;
    sessions.active.insert(handle, active);
    Ok(handle)
}

impl ActiveSession {
    fn revoke_record_capture(&mut self) {
        self.record_preparation = None;
        if let Some(capture) = self.record_capture.take() {
            capture.target().take();
        }
    }

    fn record_started(&self) -> bool {
        self.record_preparation.as_ref().is_some_and(|owner| owner.phase == RecordPhase::Started)
            && self.record_capture.is_some()
    }

    fn playback_ready(&self) -> bool {
        self.playback.as_ref().is_some_and(AudioStream::started)
    }

    fn microphone_ready(&self) -> bool {
        self.microphone.as_ref().is_some_and(AudioStream::started)
    }

    fn begin_output_stop(&self) {
        if let Some(stream) = &self.playback {
            stream.request_stop();
        }
    }

    fn enable_playback(&mut self) -> Result<bool, BridgeError> {
        if self.playback.is_none() {
            self.playback = Some(
                AudioStream::playback(Arc::clone(&self.session))
                    .map_err(|error| BridgeError::Io(error.to_string()))?,
            );
        }
        Ok(self.playback_ready())
    }
}

impl Drop for ActiveSession {
    fn drop(&mut self) {
        self.session.revoke_capture_handoff();
        self.revoke_record_capture();
        self.begin_output_stop();
        self.session.close_media_event_observers();
        self.microphone = None;
        self.playback = None;
        // An in-flight callback may hold a short-lived reference after a failed AAudio close.
        // Join here so the callback cannot inherit transport teardown when it exits.
        self.session.shutdown();
    }
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeBridge_setPlayback(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
    enabled: jboolean,
) -> jboolean {
    jni_call(env, JNI_FALSE, |_| {
        update_playback(handle, enabled != JNI_FALSE).map(u8::from)
    })
}

fn update_playback(handle: jlong, enabled: bool) -> Result<bool, BridgeError> {
    let _transition = speaker_transition();
    let retired = {
        let mut registry = sessions();
        let active = registry
            .active
            .get_mut(&handle)
            .ok_or(BridgeError::Inactive)?;
        if enabled {
            return active.enable_playback();
        }
        active.begin_output_stop();
        active.playback.take()
    };
    drop(retired);
    Ok(false)
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeBridge_playbackReady(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
) -> jboolean {
    jni_call(env, JNI_FALSE, |_| {
        sessions()
            .active
            .get(&handle)
            .map(|active| u8::from(active.playback_ready()))
            .ok_or(BridgeError::Inactive)
    })
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeBridge_microphoneReady(
    env: JNIEnv<'_>, _class: JClass<'_>, handle: jlong,
) -> jboolean {
    jni_call(env, JNI_FALSE, |_| Ok(u8::from(
        sessions().active.get(&handle).is_some_and(ActiveSession::microphone_ready),
    )))
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeBridge_setPlaybackGainPercent(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
    percent: jint,
) {
    jni_call(env, (), |_| {
        sessions()
            .active
            .get(&handle)
            .ok_or(BridgeError::Inactive)?
            .session
            .set_playback_gain_percent(u32::try_from(percent).unwrap_or_default());
        Ok(())
    })
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeBridge_setSendCodecPreference(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
    codec: jint,
    lc3_bitrate_kbps: jint,
    lc3_channels: jint,
    opus_bitrate_kbps: jint,
    opus_channels: jint,
    opus_signal: jint,
) {
    fn channels(value: jint) -> Result<SendChannels, BridgeError> {
        match value {
            0 => Ok(SendChannels::Auto),
            1 => Ok(SendChannels::Mono),
            2 => Ok(SendChannels::Stereo),
            _ => Err(BridgeError::Input("Unsupported sending channel setting")),
        }
    }
    fn bitrate(value: jint) -> Result<u16, BridgeError> {
        u16::try_from(value).map_err(|_| BridgeError::Input("Unsupported sending codec bitrate"))
    }
    jni_call(env, (), |_| {
        let preference = SendCodecPreference {
            codec: match codec {
                0 => SendCodec::Lc3,
                1 => SendCodec::Opus,
                _ => return Err(BridgeError::Input("Unsupported sending codec")),
            },
            lc3_bitrate_kbps: bitrate(lc3_bitrate_kbps)?,
            lc3_channels: channels(lc3_channels)?,
            opus_bitrate_kbps: bitrate(opus_bitrate_kbps)?,
            opus_channels: channels(opus_channels)?,
            opus_signal: match opus_signal {
                0 => OpusSignal::Music,
                1 => OpusSignal::Voice,
                2 => OpusSignal::Auto,
                _ => return Err(BridgeError::Input("Unsupported Opus content hint")),
            },
        };
        sessions()
            .active
            .get(&handle)
            .ok_or(BridgeError::Inactive)?
            .session
            .set_send_codec_preference(preference)
            .map_err(|_| BridgeError::Input("Unsupported sending codec bitrate"))
    })
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeBridge_stopMicrophone(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
) {
    jni_call(env, (), |_| stop_microphone(handle))
}

fn stop_microphone(handle: jlong) -> Result<(), BridgeError> {
    let _transition = input_transition();
    let (session, retired) = {
        let mut registry = sessions();
        let active = registry
            .active
            .get_mut(&handle)
            .ok_or(BridgeError::Inactive)?;
        let Some(stream) = active.microphone.take() else {
            return Ok(());
        };
        active.session.revoke_capture_handoff();
        active.input_transition = true;
        active.session.invalidate_receive_burst_scope();
        (Arc::clone(&active.session), stream)
    };
    // Drop joins the AAudio worker. Other registry users stay responsive.
    drop(retired);
    let mut registry = sessions();
    let active = registry
        .active
        .get_mut(&handle)
        .filter(|active| Arc::ptr_eq(&active.session, &session))
        .ok_or(BridgeError::Inactive)?;
    finish_capture_source_transition(
        || false,
        || active.session.retire_capture_source(),
        || active.session.revoke_capture_handoff(),
    );
    active.input_transition = false;
    Ok(())
}

fn start_microphone(handle: jlong) -> Result<(), BridgeError> {
    let _transition = input_transition();
    let (session, framework_capture) = {
        let mut registry = sessions();
        let active = registry
            .active
            .get_mut(&handle)
            .ok_or(BridgeError::Inactive)?;
        if active.microphone.is_some() {
            return Ok(());
        }
        if active.session.is_outgoing_paused() {
            return Err(BridgeError::Io("Outgoing audio is paused".into()));
        }
        if active.record_preparation.as_ref().is_some_and(|owner| owner.phase != RecordPhase::Started) {
            return Err(BridgeError::Io("A framework audio input is opening".into()));
        }
        active.input_transition = true;
        active.session.invalidate_receive_burst_scope();
        (Arc::clone(&active.session), active.record_capture.clone())
    };
    // Pause the existing framework producer while Android opens. The gate is
    // independent of the registry and remains usable if hardware startup fails.
    let mut framework_input = framework_capture.as_deref().map(RecordCapture::target);
    // This explicit activation also reopens a previously disabled local source.
    // Establish it before the pending worker waits for committed peer authority.
    finish_capture_source_transition(
        || !session.is_outgoing_paused(),
        || session.retire_capture_source(),
        || session.revoke_capture_handoff(),
    );
    let (mut stream, failure) = match AudioStream::microphone(Arc::clone(&session)) {
        Ok(stream) => (Some(stream), None),
        Err(error) => (None, Some(BridgeError::Io(error.to_string()))),
    };
    let result = {
        let mut registry = sessions();
        match registry
            .active
            .get_mut(&handle)
            .filter(|active| Arc::ptr_eq(&active.session, &session))
        {
            Some(active) => {
                active.input_transition = false;
                if active.session.is_outgoing_paused() {
                    session.revoke_capture_handoff();
                    Err(BridgeError::Io("Outgoing audio is paused".into()))
                } else {
                    if let Some(stream) = stream.take() {
                        active.microphone = Some(stream);
                        if let Some(target) = &mut framework_input {
                            target.take();
                        }
                        // A delayed close of the old framework token must not
                        // revoke this newly started native source.
                        active.record_preparation = None;
                        active.record_capture = None;
                    } else if failure.is_some()
                        && active.record_capture.as_ref().zip(framework_capture.as_ref())
                            .is_some_and(|(active, original)| Arc::ptr_eq(active, original))
                        && framework_input.as_ref().is_some_and(|target| {
                            target.as_ref().is_some_and(|target| Arc::ptr_eq(target, &session))
                        })
                    {
                        // Native failure has joined its worker. Preserve the
                        // unchanged AudioRecord activation under its held gate.
                        // Its provider backlog has no new physical boundary.
                        if let Some(capture) = &framework_capture {
                            capture.unqualify_continuity();
                        }
                        finish_capture_source_transition(
                            || !session.is_outgoing_paused(),
                            || session.retire_capture_source(),
                            || session.revoke_capture_handoff(),
                        );
                    } else if failure.is_some() {
                        // This also covers failure to spawn the native worker.
                        session.revoke_capture_handoff();
                    }
                    failure.map_or(Ok(()), Err)
                }
            }
            None => {
                session.revoke_capture_handoff();
                if let Some(target) = &mut framework_input {
                    target.take();
                }
                Err(BridgeError::Inactive)
            }
        }
    };
    drop(framework_input);
    // A retired owner's late stream must also close outside the registry.
    drop(stream);
    result
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeBridge_startMicrophone(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
) {
    jni_call(env, (), |_| start_microphone(handle))
}

fn prepare_record_capture(handle: jlong) -> Result<jlong, BridgeError> {
    let _transition = input_transition();
    let mut registry = sessions();
    let Some(active) = registry.active.get_mut(&handle) else { return Ok(0); };
    if active.session.capture_activation_ended() {
        return Ok(0);
    }
    if active.microphone.is_some() || active.record_preparation.is_some() || active.record_capture.is_some() {
        return Ok(0);
    }
    let token = active.last_record_token.checked_add(1)
        .ok_or_else(|| BridgeError::Io("Capture activation tokens exhausted".into()))?;
    active.last_record_token = token;
    active.session.invalidate_receive_burst_scope();
    // Local intent can wait through a transport pause without publishing or
    // revoking a source. The first unpaused readiness prepares it once.
    active.record_preparation = Some(RecordPreparation::new(token));
    Ok(token)
}

fn record_capture_ready(handle: jlong, token: jlong, starting: bool) -> Result<jint, BridgeError> {
    record_capture_ready_with_pause(handle, token, starting, Session::is_outgoing_paused)
}

fn record_capture_ready_with_pause(
    handle: jlong,
    token: jlong,
    starting: bool,
    observe_pause: impl Fn(&Session) -> bool,
) -> Result<jint, BridgeError> {
    let _transition = input_transition();
    let mut registry = sessions();
    let Some(active) = registry.active.get_mut(&handle) else { return Ok(RECORD_RETIRED); };
    let Some(owner) = active.record_preparation.as_mut().filter(|owner| owner.token == token) else {
        return Ok(RECORD_RETIRED);
    };
    if starting && active.record_capture.is_none() {
        owner.phase = RecordPhase::Retired;
        return Ok(RECORD_RETIRED);
    }
    if !starting && owner.phase == RecordPhase::Waiting && !owner.source_prepared
        && !active.session.capture_activation_ended() && active.microphone.is_none()
    {
        if observe_pause(&active.session) {
            return Ok(RECORD_WAITING);
        }
        // This exact local owner still has no provider. Publish once before
        // waiting for authentication; a previously disabled source is revoked.
        active.session.retire_capture_source();
        owner.source_prepared = true;
        // A racing transport pause below waits without undoing this successor.
    }
    let committed = active.session.capture_activation_grant();
    let durable = active.session.capture_grant();
    let paused = observe_pause(&active.session);
    let ended = active.microphone.is_some() || active.session.capture_activation_ended();
    let status = if starting { owner.start(committed, durable, paused, ended) }
        else { owner.ready(committed, durable, paused, ended) };
    if status == RECORD_READY && active.record_capture.is_none() {
        active.record_capture = Some(RecordCapture::with_grant(
            Some(Arc::clone(&active.session)), owner.grant,
        ));
    }
    if owner.phase == RecordPhase::Retired {
        if let Some(capture) = active.record_capture.take() { capture.target().take(); }
    }
    Ok(status)
}

fn record_capture_started(handle: jlong, token: jlong) -> Result<bool, BridgeError> {
    let _transition = input_transition();
    let mut registry = sessions();
    let Some(active) = registry.active.get_mut(&handle) else { return Ok(false); };
    let Some(owner) = active.record_preparation.as_mut().filter(|owner| owner.token == token) else {
        return Ok(false);
    };
    let started = owner.started(active.session.capture_grant(),
        active.microphone.is_some() || active.record_capture.is_none()
            || active.session.capture_activation_ended());
    if !started && owner.phase == RecordPhase::Retired {
        if let Some(capture) = active.record_capture.take() { capture.target().take(); }
    }
    Ok(started)
}

fn take_record_preparation<G>(owner: &mut Option<RecordPreparation<G>>, token: jlong) -> bool {
    if owner.as_ref().is_some_and(|owner| owner.token == token) {
        owner.take();
        true
    } else {
        false
    }
}

fn cancel_record_capture(handle: jlong, token: jlong) -> Result<(), BridgeError> {
    let _transition = input_transition();
    let mut registry = sessions();
    if let Some(active) = registry.active.get_mut(&handle) {
        if take_record_preparation(&mut active.record_preparation, token) {
            active.session.revoke_capture_handoff();
            active.session.invalidate_receive_burst_scope();
            if let Some(capture) = active.record_capture.take() { capture.target().take(); }
        }
    }
    Ok(())
}

fn record_capture(handle: jlong, token: jlong) -> Result<Option<Arc<RecordCapture>>, BridgeError> {
    // A reader that arrives during an attempted microphone open waits outside
    // the registry. If the open fails it can still use the original input.
    let _transition = input_transition();
    let registry = sessions();
    let Some(active) = registry.active.get(&handle) else { return Ok(None); };
    Ok(if active.microphone.is_some() || !active.record_preparation.as_ref()
        .is_some_and(|owner| owner.token == token && owner.phase == RecordPhase::Started)
    {
        None
    } else {
        active.record_capture.clone()
    })
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeBridge_localAddress(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
) -> jstring {
    jni_call(env, std::ptr::null_mut(), |env| {
        let address = sessions()
            .active
            .get(&handle)
            .ok_or(BridgeError::Inactive)?
            .session
            .local_addr();
        Ok(env.new_string(address.to_string())?.into_raw())
    })
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeBridge_prepareRecordCapture(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
) -> jlong {
    jni_call(env, 0, |_| prepare_record_capture(handle))
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeBridge_recordCaptureReady(
    env: JNIEnv<'_>, _class: JClass<'_>, handle: jlong, token: jlong,
) -> jint {
    jni_call(env, RECORD_RETIRED, |_| record_capture_ready(handle, token, false))
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeBridge_startRecordCapture(
    env: JNIEnv<'_>, _class: JClass<'_>, handle: jlong, token: jlong,
) -> jint {
    jni_call(env, RECORD_RETIRED, |_| record_capture_ready(handle, token, true))
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeBridge_recordCaptureStarted(
    env: JNIEnv<'_>, _class: JClass<'_>, handle: jlong, token: jlong,
) -> jboolean {
    jni_call(env, JNI_FALSE, |_| record_capture_started(handle, token).map(u8::from))
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeBridge_cancelRecordCapture(
    env: JNIEnv<'_>, _class: JClass<'_>, handle: jlong, token: jlong,
) {
    jni_call(env, (), |_| cancel_record_capture(handle, token));
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeBridge_runCapture(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
    token: jlong,
    record: JObject<'_>,
    mono: jboolean,
) -> jboolean {
    jni_call(env, JNI_FALSE, |env| {
        let Some(capture) = record_capture(handle, token)? else {
            return Ok(JNI_FALSE);
        };
        // Android requires an AudioRecord configured with MediaProjection for app playback.
        // Its blocking read writes native-endian PCM into this thread's reusable direct buffer.
        let mono = mono != JNI_FALSE;
        let frame_bytes = size_of::<i16>() * if mono { 1 } else { CHANNELS };
        let buffer_bytes = PACKET_FRAMES * frame_bytes;
        let buffer = JByteBuffer::from(
            env.call_static_method(
                "java/nio/ByteBuffer",
                "allocateDirect",
                "(I)Ljava/nio/ByteBuffer;",
                &[JValue::Int(buffer_bytes as jint)],
            )?
            .l()?,
        );
        let address = env.get_direct_buffer_address(&buffer)?.cast::<i16>();
        if !address.is_aligned() || env.get_direct_buffer_capacity(&buffer)? != buffer_bytes {
            return Err(BridgeError::Input(
                "Capture buffer does not hold aligned PCM",
            ));
        }
        let record_class = env.get_object_class(&record)?;
        let read = env.get_method_id(&record_class, "read", "(Ljava/nio/ByteBuffer;II)I")?;
        let recording_state = env.get_method_id(&record_class, "getRecordingState", "()I")?;
        const READ_BLOCKING: jint = 0; // AudioRecord.READ_BLOCKING
        const RECORDING: jint = 3; // AudioRecord.RECORDSTATE_RECORDING
        const ERROR_DEAD_OBJECT: jint = -6; // AudioRecord.ERROR_DEAD_OBJECT
        const EMPTY_READ_TIMEOUT: Duration = Duration::from_millis(500);
        let args = [
            JValue::Object(&buffer).as_jni(),
            JValue::Int(buffer_bytes as jint).as_jni(),
            JValue::Int(READ_BLOCKING).as_jni(),
        ];
        let mut empty_since = None;
        loop {
            // Keep the grant that existed before Android transfers this block.
            // The activation gate remains free while read may block.
            let Some((acquisition, unqualified_before_read)) = capture.begin_read() else {
                return Ok(JNI_FALSE);
            };
            let read_started_ns = monotonic_ns();
            // SAFETY: read was resolved against record's class with the exact signature above.
            // The buffer and class stay live for the whole call, with no Rust borrow during read.
            let count = unsafe {
                env.call_method_unchecked(
                    &record,
                    read,
                    ReturnType::Primitive(Primitive::Int),
                    &args,
                )
            }?
            .i()?;
            let ingress = capture_ingress(read_started_ns);
            // An unrelated speaker close can block in Android for many audio
            // periods. Publication synchronizes only with this input's owner.
            let target = capture.target();
            let Some(session) = target.as_deref() else {
                return Ok(JNI_FALSE);
            };
            if count < 0 {
                return Ok(u8::from(count == ERROR_DEAD_OBJECT));
            }
            let count = count as usize;
            if count == 0 {
                drop(target);
                if empty_since.get_or_insert_with(Instant::now).elapsed() >= EMPTY_READ_TIMEOUT {
                    return Ok(JNI_FALSE);
                }
                // SAFETY: this ID also matches the record's class and exact no-argument signature.
                let state = unsafe {
                    env.call_method_unchecked(
                        &record,
                        recording_state,
                        ReturnType::Primitive(Primitive::Int),
                        &[],
                    )
                }?
                .i()?;
                if state != RECORDING {
                    return Ok(JNI_FALSE);
                }
                std::thread::sleep(Duration::from_millis(5));
                continue;
            }
            empty_since = None;
            if count > buffer_bytes || !count.is_multiple_of(frame_bytes) {
                return Err(BridgeError::Input(
                    "Capture read did not return whole PCM frames",
                ));
            }
            // SAFETY: the direct buffer is aligned, privately owned by this thread, and
            // AudioRecord wrote the validated number of bytes before returning from read.
            let pcm = unsafe { std::slice::from_raw_parts(address, count / size_of::<i16>()) };
            let provenance = capture.finish_read(acquisition, count / frame_bytes, unqualified_before_read);
            if mono {
                push_mono(pcm, |samples, offset| {
                    let frames = samples.len() / CHANNELS;
                    let part = provenance.slice_frames(offset, frames).unwrap_or_else(|| {
                        // Invalid coverage retains the original grant and owner;
                        // it cannot turn a retired grant into missing metadata.
                        provenance.unqualified_frames(frames)
                    });
                    session.push_capture_timed_with_provenance(samples, ingress, &part)
                });
            } else {
                session.push_capture_timed_with_provenance(pcm, ingress, &provenance);
            }
        }
    })
}

fn capture_ingress(read_started_ns: u64) -> CaptureTiming {
    let read_finished_ns = monotonic_ns();
    // The first frame reached our direct buffer during this read. Either clock
    // observation can be separated from that transfer by a scheduling pause.
    let width = read_finished_ns.checked_sub(read_started_ns).unwrap_or(u64::MAX);
    CaptureTiming {
        time_ns: read_started_ns.midpoint(read_finished_ns),
        uncertainty_ns: width.div_ceil(2) + 1_000,
    }
}

#[test]
fn capture_ingress_includes_transfer_before_the_reader_resumes() {
    // The provider copied the samples after 2.5 ms. The reader resumed 120 ms later.
    let resumed_ns = monotonic_ns();
    let read_started_ns = resumed_ns.saturating_sub(122_500_000);
    let transferred_ns = resumed_ns.saturating_sub(120_000_000);
    let timing = capture_ingress(read_started_ns);
    let observed_by_ns = monotonic_ns();

    let earliest_ns = timing.time_ns.saturating_sub(timing.uncertainty_ns);
    let latest_ns = timing.time_ns.saturating_add(timing.uncertainty_ns);
    assert!((earliest_ns..=latest_ns).contains(&transferred_ns));
    // Include both ends of the read, allowing the clock error and midpoint rounding.
    assert!((read_started_ns.saturating_sub(1_001)..=read_started_ns).contains(&earliest_ns));
    assert!((resumed_ns..=observed_by_ns.saturating_add(1_000)).contains(&latest_ns));
}

fn push_mono(input: &[i16], mut push: impl FnMut(&[i16], usize) -> usize) -> usize {
    let mut stereo = [0; PACKET_FRAMES * CHANNELS];
    let mut accepted = 0;
    let mut offset = 0;
    for chunk in input.chunks(PACKET_FRAMES) {
        let stereo = &mut stereo[..chunk.len() * CHANNELS];
        let (frames, _) = stereo.as_chunks_mut::<CHANNELS>();
        for (frame, &sample) in frames.iter_mut().zip(chunk) {
            frame.fill(sample);
        }
        let pushed = push(stereo, offset) / CHANNELS;
        accepted += pushed;
        if pushed < chunk.len() {
            break;
        }
        offset += chunk.len();
    }
    accepted
}

#[test]
fn mono_expansion_preserves_native_frame_offsets_and_partial_acceptance() {
    let input: Vec<_> = (0..PACKET_FRAMES + 3).map(|i| i as i16).collect();
    let mut offsets = Vec::new();
    let accepted = push_mono(&input, |samples, offset| {
        offsets.push(offset);
        for (i, frame) in samples.chunks_exact(CHANNELS).enumerate() {
            assert!(frame.iter().all(|&sample| sample == input[offset + i]));
        }
        samples.len()
    });
    assert_eq!(accepted, input.len());
    assert_eq!(offsets, [0, PACKET_FRAMES]);

    let mut calls = 0;
    let accepted = push_mono(&input, |_, offset| {
        calls += 1;
        assert_eq!(offset, 0);
        (PACKET_FRAMES - 1) * CHANNELS
    });
    assert_eq!(accepted, PACKET_FRAMES - 1);
    assert_eq!(calls, 1);
}

fn receive_burst_allowed(active: &ActiveSession) -> bool {
    active.playback.is_some()
        && !active.input_transition
        && active.microphone.is_none()
        && active.record_capture.is_none()
        && active.record_preparation.is_none()
}

fn receive_burst_session(handle: jlong) -> Option<Arc<Session>> {
    let registry = session_registry().try_lock().ok()?;
    let active = registry.active.get(&handle)?;
    receive_burst_allowed(active).then(|| Arc::clone(&active.session))
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeBridge_receiveBurstScope(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
) -> jlongArray {
    let scope = || {
        let scope = {
            let registry = session_registry().try_lock().ok()?;
            let active = registry.active.get(&handle)?;
            if !receive_burst_allowed(active) {
                return None;
            }
            active.session.receive_burst_scope()?
        };
        let array = env.new_long_array(3).ok()?;
        env.set_long_array_region(
            &array,
            0,
            &[
                scope.route as jlong,
                scope.link_generation as jlong,
                scope.authorization_generation as jlong,
            ],
        )
        .ok()?;
        Some(array.into_raw())
    };
    scope().unwrap_or(std::ptr::null_mut())
}

fn burst_authorization(
    process_start_ms: jlong,
    process_start_ns: jlong,
    audio_session: jlong,
    expected_route: jlong,
    expected_link_generation: jlong,
    expected_authorization_generation: jlong,
    expires_monotonic_ns: jlong,
) -> Option<ReceiveBurstAuthorization> {
    if [
        process_start_ms,
        process_start_ns,
        audio_session,
        expected_route,
        expected_link_generation,
        expected_authorization_generation,
        expires_monotonic_ns,
    ]
    .into_iter()
    .any(|value| value <= 0)
    {
        return None;
    }
    Some(ReceiveBurstAuthorization {
        process_start_ms: process_start_ms as u64,
        process_start_ns: process_start_ns as u64,
        audio_session: audio_session as u64,
        expires_monotonic_ns: expires_monotonic_ns as u64,
        scope: ReceiveBurstScope {
            route: expected_route as u64,
            link_generation: expected_link_generation as u64,
            authorization_generation: expected_authorization_generation as u64,
        },
    })
}

/// Ordinary app I/O worker call. Success attests this exact arm; zero supplies no receipt.
#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeBridge_retireReceiveDiagnostic(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
    process_start_ms: jlong,
    process_start_ns: jlong,
    audio_session: jlong,
    expected_route: jlong,
    expected_link_generation: jlong,
    expected_authorization_generation: jlong,
    expires_monotonic_ns: jlong,
    receiver_generation: jlong,
) -> jlong {
    let retire = || {
        let authorization = burst_authorization(
            process_start_ms,
            process_start_ns,
            audio_session,
            expected_route,
            expected_link_generation,
            expected_authorization_generation,
            expires_monotonic_ns,
        )?;
        let receiver_generation = u64::try_from(receiver_generation)
            .ok()
            .filter(|&value| value != 0)?;
        let session = {
            let registry = sessions();
            let active = registry.active.get(&handle)?;
            if !receive_burst_allowed(active) {
                return None;
            }
            Arc::clone(&active.session)
        };
        let successor = session.retire_receive_diagnostic(authorization, receiver_generation)?;
        jlong::try_from(successor).ok()
    };
    retire().unwrap_or(0)
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeBridge_readReceiveBurst(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
    armed: jboolean,
    process_start_ms: jlong,
    process_start_ns: jlong,
    audio_session: jlong,
    expected_route: jlong,
    expected_link_generation: jlong,
    expected_authorization_generation: jlong,
    expires_monotonic_ns: jlong,
    owner_timing: jboolean,
) -> jstring {
    let read = || {
        let authorization = burst_authorization(
            process_start_ms,
            process_start_ns,
            audio_session,
            expected_route,
            expected_link_generation,
            expected_authorization_generation,
            expires_monotonic_ns,
        )?;
        let enabled = armed != JNI_FALSE;
        let session = if enabled {
            receive_burst_session(handle)?
        } else {
            // The diagnostics worker issues one disarm. Do not lose it to registry contention.
            Arc::clone(&sessions().active.get(&handle)?.session)
        };
        let until = if enabled {
            // The Instant is sampled before CLOCK_MONOTONIC, rounding the authorization earlier.
            let local = Instant::now();
            let remaining_ns = authorization
                .expires_monotonic_ns
                .checked_sub(monotonic_ns())?;
            let remaining = Duration::from_nanos(remaining_ns);
            if remaining.is_zero() || remaining > Duration::from_secs(600) {
                return None;
            }
            Some(local.checked_add(remaining)?)
        } else {
            None
        };
        let burst = session.take_receive_burst_with_owner_timing(
            authorization,
            until,
            owner_timing != JNI_FALSE,
        )?;
        let encoded = receive_burst::archive(&burst)?;
        if !session.is_receive_burst_current(burst.generation) {
            return None;
        }
        env.new_string(encoded).ok().map(JString::into_raw)
    };
    read().unwrap_or(std::ptr::null_mut())
}

/// A user-owned receive arm must already exist. This read never opens,
/// extends, consumes or retires it. All app-local identity is excluded from rows.
#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeBridge_readReceiveTimingWindow(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
    process_start_ms: jlong,
    process_start_ns: jlong,
    audio_session: jlong,
    expected_route: jlong,
    expected_link_generation: jlong,
    expected_authorization_generation: jlong,
    expires_monotonic_ns: jlong,
    finish: jboolean,
) -> jlongArray {
    let read = || {
        let authorization = burst_authorization(
            process_start_ms,
            process_start_ns,
            audio_session,
            expected_route,
            expected_link_generation,
            expected_authorization_generation,
            expires_monotonic_ns,
        )?;
        let session = receive_burst_session(handle)?;
        let report = session.receive_timing_window(authorization, finish != JNI_FALSE)?;
        let mut fields = Vec::with_capacity(3 + report.rows.len() * 7);
        fields.extend([
            jlong::try_from(report.generation).ok()?,
            i64::from(report.joined_count),
            i64::from(report.observed_enqueues),
        ]);
        for value in report.rows.into_iter().flatten() {
            fields.push(jlong::try_from(value).ok()?);
        }
        let array = env.new_long_array(fields.len() as jint).ok()?;
        env.set_long_array_region(&array, 0, &fields).ok()?;
        session
            .is_receive_burst_current(report.generation)
            .then(|| array.into_raw())
    };
    read().unwrap_or(std::ptr::null_mut())
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeBridge_isReceiveBurstCurrent(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
    generation: jlong,
) -> jboolean {
    u8::from(
        generation > 0
            && receive_burst_session(handle)
                .is_some_and(|session| session.is_receive_burst_current(generation as u64)),
    )
}

#[derive(Clone, Copy)]
enum LatencyDirection {
    Receive,
    Send,
}

// Scope is always the first three longs, including active routes without a reading.
// IDs are opaque bit patterns. Durations and absolute local times must fit a JVM long.
fn latency_snapshot_fields(snapshot: LatencySnapshot, direction: LatencyDirection) -> Vec<jlong> {
    let scope = snapshot.scope;
    let mut fields = Vec::with_capacity(9);
    fields.extend([
        scope.session as jlong,
        scope.epoch as jlong,
        scope.route as jlong,
    ]);
    let Some(observation) = snapshot.observation else {
        return fields;
    };
    let event = observation.event;
    let origin = match (direction, event.origin) {
        (LatencyDirection::Receive, LatencyOrigin::PresentedAt(time))
        | (LatencyDirection::Send, LatencyOrigin::MappedEarliest(time)) => time,
        _ => return fields,
    };
    let reading = observation.reading;
    if let (Ok(origin), Ok(lower), Ok(upper), Ok(expires)) = (
        jlong::try_from(origin),
        jlong::try_from(reading.bounds.lower_ns),
        jlong::try_from(reading.bounds.upper_ns),
        jlong::try_from(reading.expires_at_ns),
    ) {
        fields.extend([
            event.id as jlong,
            event.source_time as jlong,
            origin,
            lower,
            upper,
            expires,
        ]);
    }
    fields
}

fn latency_snapshot_array<'local>(
    env: &JNIEnv<'local>,
    snapshot: Option<LatencySnapshot>,
    direction: LatencyDirection,
) -> jni::errors::Result<JObject<'local>> {
    let Some(snapshot) = snapshot else {
        return Ok(JObject::null());
    };
    let fields = latency_snapshot_fields(snapshot, direction);
    let array = env.new_long_array(fields.len() as jint)?;
    env.set_long_array_region(&array, 0, &fields)?;
    Ok(array.into())
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeBridge_stats(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
) -> jobject {
    jni_call(env, std::ptr::null_mut(), |env| {
        let (
            stats,
            output_buffer_frames,
            playback_open,
            playback_failed,
            microphone_failed,
            diagnostic,
            output_xruns,
            receive_latency,
            send_latency,
            peer_supports_codec_profiles,
        ) = {
            let mut sessions = sessions();
            let active = sessions
                .active
                .get_mut(&handle)
                .ok_or(BridgeError::Inactive)?;
            let shortfall_scope = active.session.output_shortfall_scope();
            let stats = active.session.stats();
            let playback_failed = active
                .playback
                .as_ref()
                .is_some_and(|stream| stream.check("AAudio output failed").is_err());
            let microphone_failed = active
                .microphone
                .as_ref()
                .is_some_and(|stream| stream.check("AAudio microphone failed").is_err());
            let diagnostic = active.diagnostics.observe(
                Instant::now(),
                &stats,
                active.session.audio_evidence(),
                playback_failed || microphone_failed,
            );
            let output_xruns = active
                .playback
                .as_ref()
                .filter(|_| diagnostic.is_some() && !playback_failed)
                .and_then(|stream| stream.output_device_xruns(monotonic_ns()));
            let diagnostic = diagnostic.map(|event| {
                let now_ns = monotonic_ns();
                let mut row = event.to_string();
                if let Some(stream) = active.playback.as_ref().filter(|_| !playback_failed) {
                    stream.append_device_diagnostics(
                        "aaudio_output",
                        now_ns,
                        shortfall_scope
                            .filter(|_| stats.peer.is_some() && !stats.remote_disconnected)
                            .map(|scope| (active.session.as_ref(), scope)),
                        &mut row,
                    );
                }
                if let Some(stream) = active.microphone.as_ref().filter(|_| !microphone_failed) {
                    stream.append_device_diagnostics("aaudio_input", now_ns, None, &mut row);
                }
                let baseline_len = row.len();
                if let Some(stream) = active.playback.as_ref() {
                    stream.append_timing_diagnostics(active.session.as_ref(), now_ns, &mut row);
                }
                (row, baseline_len)
            });
            let playback_open = active.playback_ready();
            (
                stats,
                active
                    .playback
                    .as_ref()
                    .filter(|_| playback_open)
                    .map_or(0, AudioStream::buffer_frames),
                playback_open,
                playback_failed,
                microphone_failed,
                diagnostic,
                output_xruns,
                (stats.peer.is_some() && playback_open)
                    .then(|| active.session.latest_presentation_snapshot()),
                (stats.peer.is_some()
                    && ((active.microphone.is_some() && !microphone_failed)
                        || active.record_started()))
                .then(|| active.session.latest_peer_presentation_snapshot()),
                active.session.peer_supports_codec_profiles(),
            )
        };
        let peer = match stats.peer {
            Some(peer) => env.new_string(peer.to_string())?.into(),
            None => JObject::null(),
        };
        let (output_xrun_route, output_device_xruns) = output_xruns
            .map_or((-1_i128, -1_i64), |(route, count)| {
                (i128::from(route), i64::from(count))
            });
        let diagnostic = match diagnostic {
            Some((event, baseline_len)) => {
                let suffix = format!(" output_buffer_frames={output_buffer_frames} playback_open={playback_open} playback_failed={playback_failed} microphone_failed={microphone_failed} output_device_xruns={output_device_xruns} output_device_xrun_route={output_xrun_route}");
                env.new_string(aaudio_diagnostics::finish_row(event, baseline_len, &suffix))?
                    .into()
            }
            None => JObject::null(),
        };
        let count = |value: u64| JValue::Long(jlong::try_from(value).unwrap_or(jlong::MAX));
        let receive = latency_snapshot_array(env, receive_latency, LatencyDirection::Receive)?;
        let send = latency_snapshot_array(env, send_latency, LatencyDirection::Send)?;
        let codec_code = |codec| match codec {
            SendCodec::Lc3 => 0,
            SendCodec::Opus => 1,
        };
        let bitrate_code = |bps| jint::try_from(bps).unwrap_or(jint::MAX);
        let (tx_codec, tx_bitrate_bps) = stats
            .tx_audio_encoding
            .map_or((-1, 0), |(codec, bps)| (codec_code(codec), bitrate_code(bps)));
        let (rx_codec, rx_bitrate_bps, rx_channels) =
            stats.rx_audio_encoding.map_or((-1, 0, 0), |encoding| {
                (
                    codec_code(encoding.codec),
                    encoding.bitrate_bps.map_or(0, bitrate_code),
                    jint::from(encoding.channels),
                )
            });
        Ok(env
            .new_object(
                "app/smallthings/airbridge/NativeStats",
                "(Ljava/lang/String;JJJJJJJJJFIZZZLjava/lang/String;[J[JIIIIIZZ)V",
                &[
                    JValue::Object(&peer),
                    count(stats.sent_packets),
                    count(stats.received_packets),
                    count(stats.sent_signal_packets),
                    count(stats.received_signal_packets),
                    count(stats.lost_packets),
                    count(stats.late_packets),
                    count(stats.playback_underruns),
                    count(stats.queued_frames as u64),
                    JValue::Long(jlong::from(output_buffer_frames)),
                    JValue::Float(stats.rtt_ms.unwrap_or(f32::NAN)),
                    JValue::Int(stats.audio_error_permille.map_or(-1, i32::from)),
                    JValue::Bool(u8::from(stats.remote_disconnected)),
                    JValue::Bool(u8::from(playback_failed)),
                    JValue::Bool(u8::from(microphone_failed)),
                    JValue::Object(&diagnostic),
                    JValue::Object(&receive),
                    JValue::Object(&send),
                    JValue::Int(tx_codec),
                    JValue::Int(tx_bitrate_bps),
                    JValue::Int(rx_codec),
                    JValue::Int(rx_bitrate_bps),
                    JValue::Int(rx_channels),
                    JValue::Bool(u8::from(peer_supports_codec_profiles)),
                    JValue::Bool(u8::from(stats.receive_only)),
                ],
            )?
            .into_raw())
    })
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeBridge_hasAuthenticatedPeer(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
) -> jboolean {
    let Ok(registry) = session_registry().try_lock() else {
        return JNI_FALSE;
    };
    u8::from(
        registry
            .active
            .get(&handle)
            .is_some_and(|active| active.session.has_authenticated_peer()),
    )
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeBridge_keepSocketAfterSoftTimeout(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
) -> jboolean {
    jni_call(env, JNI_FALSE, |_| {
        let sessions = sessions();
        let active = sessions.active.get(&handle).ok_or(BridgeError::Inactive)?;
        Ok(u8::from(active.session.keep_socket_after_soft_timeout()))
    })
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeBridge_softTimeoutState(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
) -> jint {
    soft_timeout_result(env, handle, Session::try_soft_timeout_state)
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeBridge_tryRetireExpiredTransport(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
) -> jint {
    soft_timeout_result(env, handle, Session::try_retire_expired_transport)
}

fn soft_timeout_result(
    env: JNIEnv<'_>,
    handle: jlong,
    decide: impl FnOnce(&Session) -> Option<SoftTimeoutState>,
) -> jint {
    jni_call(env, 3, |_| {
        let sessions = match session_registry().try_lock() {
            Ok(sessions) => sessions,
            Err(TryLockError::Poisoned(error)) => error.into_inner(),
            Err(TryLockError::WouldBlock) => return Ok(3),
        };
        let active = sessions.active.get(&handle).ok_or(BridgeError::Inactive)?;
        Ok(match decide(&active.session) {
            Some(SoftTimeoutState::Expired) => 1,
            Some(SoftTimeoutState::RemoteDisconnected) => 2,
            Some(SoftTimeoutState::Keep) => 0,
            None => 3,
        })
    })
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeBridge_disconnect(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
) {
    jni_call(env, (), |_| {
        let _input_transition = input_transition();
        let session = sessions()
            .active
            .get_mut(&handle)
            .map(|active| {
                active.session.revoke_capture_handoff();
                active.revoke_record_capture();
                active.begin_output_stop();
                Arc::clone(&active.session)
            })
            .ok_or(BridgeError::Inactive)?;
        session.disconnect();
        Ok(())
    });
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeBridge_stop(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
) {
    stop_session(handle);
}

fn stop_session(handle: jlong) {
    let _input_transition = input_transition();
    let transition = speaker_transition();
    let mut active = {
        let mut registry = sessions();
        let mut active = registry.active.remove(&handle);
        if let Some(active) = &mut active {
            active.session.revoke_capture_handoff();
            active.begin_output_stop();
            active.revoke_record_capture();
        }
        active
    };
    if let Some(active) = &mut active {
        active.session.close_media_event_observers();
        drop(active.playback.take());
    }
    drop(transition);
    drop(active);
}
