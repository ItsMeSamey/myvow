use std::collections::HashMap;
use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use airbridge_core::{Config, Mode, PairingKey, Session, CHANNELS, PACKET_FRAMES};
use jni::objects::{JClass, JObject, JShortArray, JString, JValue};
use jni::sys::{jboolean, jint, jlong, jobject, jstring, JNI_FALSE};
use jni::JNIEnv;

#[cfg(target_os = "android")]
mod aaudio;
mod discovery;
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

    fn check(&self, _: &str) -> io::Result<()> {
        Ok(())
    }
}

struct ActiveSession {
    microphone: Option<AudioStream>,
    playback: Option<AudioStream>,
    session: Arc<Session>,
}

#[derive(Default)]
struct SessionRegistry {
    last_handle: jlong,
    active: HashMap<jlong, ActiveSession>,
}

fn sessions() -> MutexGuard<'static, SessionRegistry> {
    static SESSIONS: OnceLock<Mutex<SessionRegistry>> = OnceLock::new();
    SESSIONS
        .get_or_init(Mutex::default)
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
    jitter_packets: jint,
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
        let jitter_packets = usize::try_from(jitter_packets)
            .map_err(|_| BridgeError::Input("Jitter packet count must be non-negative"))?;
        let key = {
            let java_key = env.get_string(&key)?;
            std::str::from_utf8(java_key.to_bytes())
                .ok()
                .and_then(|value| value.parse::<PairingKey>().ok())
                .ok_or(BridgeError::Input(
                    "Expected a 64-digit hexadecimal pairing key",
                ))?
        };

        register_session(
            Session::start(Config {
                bind,
                mode,
                key,
                jitter_packets,
            }),
            playback,
        )
    })
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeBridge_startDiscovered(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    reservation: JString<'_>,
    jitter_packets: jint,
    playback: jboolean,
) -> jlong {
    jni_call(env, 0, |env| {
        let token = String::from(env.get_string(&reservation)?);
        let (mut config, socket) =
            discovery::take_reservation(&token).ok_or(BridgeError::MissingReservation)?;
        config.jitter_packets = usize::try_from(jitter_packets)
            .map_err(|_| BridgeError::Input("Jitter packet count must be non-negative"))?;
        register_session(Session::start_with_socket(config, socket), playback)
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
        playback: None,
        session: Arc::new(session),
    };
    active.set_playback(playback != JNI_FALSE)?;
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
    fn set_playback(&mut self, enabled: bool) -> Result<(), BridgeError> {
        if enabled {
            if self.playback.is_none() {
                self.playback = Some(
                    AudioStream::playback(Arc::clone(&self.session))
                        .map_err(|error| BridgeError::Io(error.to_string()))?,
                );
            }
        } else {
            self.playback = None;
        }
        Ok(())
    }
}

impl Drop for ActiveSession {
    fn drop(&mut self) {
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
) {
    jni_call(env, (), |_| {
        sessions()
            .active
            .get_mut(&handle)
            .ok_or(BridgeError::Inactive)?
            .set_playback(enabled != JNI_FALSE)
    })
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeBridge_stopMicrophone(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
) {
    jni_call(env, (), |_| {
        let mut sessions = sessions();
        let active = sessions
            .active
            .get_mut(&handle)
            .ok_or(BridgeError::Inactive)?;
        active.microphone = None;
        Ok(())
    })
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeBridge_startMicrophone(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
) {
    jni_call(env, (), |_| {
        // Serialize startup with removal so stop also waits for any in-progress open.
        // AAudio callbacks never touch the JNI session registry.
        let mut sessions = sessions();
        let active = sessions
            .active
            .get_mut(&handle)
            .ok_or(BridgeError::Inactive)?;
        if active.microphone.is_none() {
            active.microphone = Some(
                AudioStream::microphone(Arc::clone(&active.session))
                    .map_err(|error| BridgeError::Io(error.to_string()))?,
            );
        }
        Ok(())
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
pub extern "system" fn Java_app_smallthings_airbridge_NativeBridge_pushCapture(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
    samples: JShortArray<'_>,
    count: jint,
) -> jint {
    jni_call(env, 0, |env| {
        push_capture(env, handle, samples, count, false)
    })
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeBridge_pushMonoCapture(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
    samples: JShortArray<'_>,
    count: jint,
) -> jint {
    jni_call(env, 0, |env| {
        push_capture(env, handle, samples, count, true)
    })
}

fn push_capture(
    env: &JNIEnv<'_>,
    handle: jlong,
    samples: JShortArray<'_>,
    count: jint,
    mono: bool,
) -> Result<jint, BridgeError> {
    let input_channels = if mono { 1 } else { CHANNELS };
    if count < 0
        || !(count as usize).is_multiple_of(input_channels)
        || count > env.get_array_length(&samples)?
    {
        return Err(BridgeError::Input(
            "Capture count must describe whole frames in the array",
        ));
    }

    let mut scratch = [0; PACKET_FRAMES * CHANNELS * 4];
    let mut accepted = 0;
    while accepted < count {
        let batch = (PACKET_FRAMES * input_channels * 4).min((count - accepted) as usize);
        let pcm = &mut scratch[..batch];
        env.get_short_array_region(&samples, accepted, pcm)?;
        // Removal by stop and the core enqueue share this lock. JNI copies happen
        // outside it, and AAudio never takes it.
        let pushed = sessions()
            .active
            .get(&handle)
            .filter(|active| active.microphone.is_none())
            .map_or(0, |active| {
                if mono {
                    push_mono(&active.session, pcm)
                } else {
                    active.session.push_capture(pcm)
                }
            });
        accepted += pushed as jint;
        if pushed < batch {
            break;
        }
    }
    Ok(accepted)
}

fn push_mono(session: &Session, input: &[i16]) -> usize {
    let mut stereo = [0; PACKET_FRAMES * CHANNELS];
    let mut accepted = 0;
    for chunk in input.chunks(PACKET_FRAMES) {
        let stereo = &mut stereo[..chunk.len() * CHANNELS];
        let (frames, _) = stereo.as_chunks_mut::<CHANNELS>();
        for (frame, &sample) in frames.iter_mut().zip(chunk) {
            frame.fill(sample);
        }
        let pushed = session.push_capture(stereo) / CHANNELS;
        accepted += pushed;
        if pushed < chunk.len() {
            break;
        }
    }
    accepted
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeBridge_stats(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
) -> jobject {
    jni_call(env, std::ptr::null_mut(), |env| {
        let stats = {
            let sessions = sessions();
            let active = sessions.active.get(&handle).ok_or(BridgeError::Inactive)?;
            if let Some(playback) = &active.playback {
                playback
                    .check("AAudio output failed")
                    .map_err(|error| BridgeError::Io(error.to_string()))?;
            }
            if let Some(microphone) = &active.microphone {
                microphone
                    .check("AAudio microphone failed")
                    .map_err(|error| BridgeError::Io(error.to_string()))?;
            }
            active.session.stats()
        };
        let peer = match stats.peer {
            Some(peer) => env.new_string(peer.to_string())?.into(),
            None => JObject::null(),
        };
        let count = |value: u64| JValue::Long(jlong::try_from(value).unwrap_or(jlong::MAX));
        Ok(env
            .new_object(
                "app/smallthings/airbridge/NativeStats",
                "(Ljava/lang/String;JJJJJJF)V",
                &[
                    JValue::Object(&peer),
                    count(stats.sent_packets),
                    count(stats.received_packets),
                    count(stats.lost_packets),
                    count(stats.late_packets),
                    count(stats.playback_underruns),
                    count(stats.queued_frames as u64),
                    JValue::Float(stats.rtt_ms.unwrap_or(f32::NAN)),
                ],
            )?
            .into_raw())
    })
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeBridge_stop(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
) {
    let active = sessions().active.remove(&handle);
    // Teardown joins the audio workers outside the registry lock.
    drop(active);
}
