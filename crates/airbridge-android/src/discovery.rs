use std::collections::HashMap;
use std::io;
use std::net::UdpSocket;
use std::path::Path;
use std::ptr;
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use airbridge_core::discovery::{Device, DeviceKind, Discovery, DiscoveryConfig, Event, Offer};
use airbridge_core::Config;
use jni::objects::{JClass, JObject, JString};
use jni::sys::{jboolean, jint, jlong, jobjectArray, jstring, JNI_FALSE};
use jni::JNIEnv;

use super::{jni_call, BridgeError};

const MAX_RESERVATIONS: usize = 32;
const RESERVATION_TTL: Duration = Duration::from_secs(30);

struct Reservation {
    expires_at: Instant,
    config: Config,
    socket: UdpSocket,
}

#[derive(Default)]
struct DiscoveryRegistry {
    last_handle: jlong,
    last_reservation: u64,
    active: HashMap<jlong, Discovery>,
    reservations: HashMap<String, Reservation>,
    reaper_running: bool,
}

fn registry() -> MutexGuard<'static, DiscoveryRegistry> {
    static REGISTRY: OnceLock<Mutex<DiscoveryRegistry>> = OnceLock::new();
    REGISTRY
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn with_discovery<T>(
    handle: jlong,
    operation: impl FnOnce(&Discovery) -> Result<T, BridgeError>,
) -> Result<T, BridgeError> {
    let registry = registry();
    let discovery = registry
        .active
        .get(&handle)
        .ok_or(BridgeError::Input("Discovery handle is not active"))?;
    operation(discovery)
}

fn audio_port(port: jint) -> Result<u16, BridgeError> {
    u16::try_from(port)
        .ok()
        .filter(|&port| port != 0)
        .ok_or(BridgeError::Input("Audio port must be between 1 and 65535"))
}

fn discovery_error(error: io::Error) -> BridgeError {
    BridgeError::Io(format!("Discovery operation failed: {}", error.kind()))
}

fn string_array(env: &mut JNIEnv<'_>, fields: &[String]) -> Result<jobjectArray, BridgeError> {
    let count = jint::try_from(fields.len()).map_err(|_| BridgeError::Jni)?;
    let array = env.new_object_array(count, "java/lang/String", JObject::null())?;
    for (index, field) in fields.iter().enumerate() {
        let string = env.auto_local(env.new_string(field)?);
        env.set_object_array_element(&array, index as jint, &*string)?;
    }
    Ok(array.into_raw())
}

fn device_array(env: &mut JNIEnv<'_>, devices: Vec<Device>) -> Result<jobjectArray, BridgeError> {
    let fields: Vec<_> = devices
        .into_iter()
        .flat_map(|Device { id, name, kind }| [id, name, kind.as_str().into()])
        .collect();
    string_array(env, &fields)
}

pub(super) fn take_reservation(token: &str) -> Option<(Config, UdpSocket)> {
    registry()
        .reservations
        .remove(token)
        .filter(|reservation| reservation.expires_at > Instant::now())
        .map(|reservation| (reservation.config, reservation.socket))
}

fn reap_reservations() {
    loop {
        let delay = {
            let mut registry = registry();
            let now = Instant::now();
            registry
                .reservations
                .retain(|_, reservation| reservation.expires_at > now);
            let Some(next) = registry.reservations.values().map(|r| r.expires_at).min() else {
                registry.reaper_running = false;
                return;
            };
            next.saturating_duration_since(now)
        };
        thread::sleep(delay);
    }
}

fn event_fields(
    kind: &str,
    id: String,
    device: Device,
    flags: String,
    token: String,
    detail: String,
) -> [String; 8] {
    [
        kind.into(),
        id,
        device.id,
        device.name,
        device.kind.as_str().into(),
        flags,
        token,
        detail,
    ]
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeDiscovery_start(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    name: JString<'_>,
    port: jint,
    prefer_host: jboolean,
    pairing_directory: JString<'_>,
) -> jlong {
    jni_call(env, 0, |env| {
        let name = String::from(env.get_string(&name)?);
        let pairing_directory = String::from(env.get_string(&pairing_directory)?);
        let discovery = Discovery::start_remembering(
            DiscoveryConfig {
                name,
                audio_port: audio_port(port)?,
                prefer_host: prefer_host != JNI_FALSE,
            },
            DeviceKind::Android,
            0,
            Path::new(&pairing_directory),
        )
        .map_err(discovery_error)?;
        let mut registry = registry();
        let handle = registry
            .last_handle
            .checked_add(1)
            .ok_or_else(|| BridgeError::Io("Native discovery handles exhausted".into()))?;
        registry.last_handle = handle;
        registry.active.insert(handle, discovery);
        Ok(handle)
    })
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeDiscovery_localId(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
) -> jstring {
    jni_call(env, ptr::null_mut(), |env| {
        let id = with_discovery(handle, |discovery| Ok(discovery.local_id().to_owned()))?;
        Ok(env.new_string(id)?.into_raw())
    })
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeDiscovery_setChangeSocket(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
    writer: jint,
) {
    use std::os::fd::BorrowedFd;
    use std::os::unix::net::UnixStream;
    jni_call(env, (), |_| {
        if writer < 0 {
            return Err(BridgeError::Input("Invalid discovery wake writer"));
        }
        // Kotlin retains its ParcelFileDescriptor for the complete synchronous
        // call. Duplicate with CLOEXEC; Rust owns only the duplicate, never the
        // caller's fd. No raw fd transfer or Java-adoption failure can leak it.
        let owned = unsafe { BorrowedFd::borrow_raw(writer) }
            .try_clone_to_owned().map_err(discovery_error)?;
        with_discovery(handle, |discovery| {
            discovery.set_change_socket(UnixStream::from(owned)).map_err(discovery_error)
        })
    })
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeDiscovery_checkListening(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
) {
    jni_call(env, (), |_| {
        with_discovery(handle, |discovery| discovery.check_status().map_err(|error|
            BridgeError::Io(format!("Discovery worker stopped: {error}"))))
    })
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeDiscovery_setPort(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
    port: jint,
) {
    jni_call(env, (), |_| {
        let port = audio_port(port)?;
        with_discovery(handle, |discovery| {
            discovery.set_audio_port(port).map_err(discovery_error)
        })
    })
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeDiscovery_refresh(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
) {
    jni_call(env, (), |_| {
        with_discovery(handle, |discovery| {
            discovery.refresh().map_err(discovery_error)
        })
    })
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeDiscovery_devices(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
) -> jobjectArray {
    jni_call(env, ptr::null_mut(), |env| {
        let devices = with_discovery(handle, |discovery| Ok(discovery.devices()))?;
        device_array(env, devices)
    })
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeDiscovery_knownDevices(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
) -> jobjectArray {
    jni_call(env, ptr::null_mut(), |env| {
        let devices = with_discovery(handle, |discovery| Ok(discovery.known_devices()))?;
        device_array(env, devices)
    })
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeDiscovery_offer(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
    device_id: JString<'_>,
) -> jstring {
    jni_call(env, ptr::null_mut(), |env| {
        let device_id = String::from(env.get_string(&device_id)?);
        let offer_id = with_discovery(handle, |discovery| {
            discovery.offer(&device_id).map_err(discovery_error)
        })?;
        Ok(env.new_string(offer_id)?.into_raw())
    })
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeDiscovery_reconnect(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
    device_id: JString<'_>,
) -> jstring {
    jni_call(env, ptr::null_mut(), |env| {
        let device_id = String::from(env.get_string(&device_id)?);
        let offer_id = with_discovery(handle, |discovery| {
            discovery.reconnect(&device_id).map_err(discovery_error)
        })?;
        Ok(env.new_string(offer_id)?.into_raw())
    })
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeDiscovery_isRemembered(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
    device_id: JString<'_>,
) -> jboolean {
    jni_call(env, JNI_FALSE, |env| {
        let device_id = String::from(env.get_string(&device_id)?);
        with_discovery(handle, |discovery| {
            Ok(u8::from(discovery.is_remembered(&device_id)))
        })
    })
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeDiscovery_forgetDevice(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
    device_id: JString<'_>,
) {
    jni_call(env, (), |env| {
        let device_id = String::from(env.get_string(&device_id)?);
        with_discovery(handle, |discovery| {
            discovery.forget(&device_id).map_err(discovery_error)
        })
    })
}

fn respond(
    env: JNIEnv<'_>,
    handle: jlong,
    offer_id: JString<'_>,
    action: fn(&Discovery, &str) -> io::Result<()>,
) {
    jni_call(env, (), |env| {
        let offer_id = String::from(env.get_string(&offer_id)?);
        with_discovery(handle, |discovery| {
            action(discovery, &offer_id).map_err(discovery_error)
        })
    })
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeDiscovery_accept(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
    offer_id: JString<'_>,
) {
    respond(env, handle, offer_id, Discovery::accept)
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeDiscovery_decline(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
    offer_id: JString<'_>,
) {
    respond(env, handle, offer_id, Discovery::decline)
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeDiscovery_busy(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
    offer_id: JString<'_>,
) {
    respond(env, handle, offer_id, Discovery::busy)
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeDiscovery_cancel(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
    offer_id: JString<'_>,
) {
    respond(env, handle, offer_id, Discovery::cancel)
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeDiscovery_poll(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
) -> jobjectArray {
    jni_call(env, ptr::null_mut(), |env| {
        let mut registry = registry();
        let discovery = registry.active.get(&handle)
            .ok_or(BridgeError::Input("Discovery handle is not active"))?;
        let events = discovery.poll();
        if events.is_empty() {
            // Empty is only healthy while the producer is still alive. Reuse
            // this existing JNI turn; do not add a second idle JNI query.
            discovery.check_status().map_err(|error|
                BridgeError::Io(format!("Discovery worker stopped: {error}")))?;
        }
        let now = Instant::now();
        registry
            .reservations
            .retain(|_, reservation| reservation.expires_at > now);
        let mut pending = HashMap::new();
        let fields: Vec<_> = events
            .into_iter()
            .flat_map(|event| {
                let (kind, id, device, token, detail) = match event {
                    Event::Incoming(Offer {
                        id,
                        device,
                        remembered,
                        recovering,
                    }) => {
                        let flags = u8::from(remembered) | (u8::from(recovering) << 1);
                        return event_fields(
                            "incoming",
                            id,
                            device,
                            flags.to_string(),
                            String::new(),
                            String::new(),
                        );
                    }
                    Event::Connected {
                        id,
                        device,
                        config,
                        socket,
                    } => {
                        let next = registry.last_reservation.checked_add(1).filter(|_| {
                            registry.reservations.len() + pending.len() < MAX_RESERVATIONS
                        });
                        if let Some(next) = next {
                            registry.last_reservation = next;
                            let token = next.to_string();
                            pending.insert(
                                token.clone(),
                                Reservation {
                                    expires_at: now + RESERVATION_TTL,
                                    config,
                                    socket,
                                },
                            );
                            ("connected", id, device, token, String::new())
                        } else {
                            (
                                "failed",
                                id,
                                device,
                                String::new(),
                                "Could not reserve the discovered connection".into(),
                            )
                        }
                    }
                    Event::Declined { id, device } => {
                        ("declined", id, device, String::new(), String::new())
                    }
                    Event::Expired { id, device } => {
                        ("expired", id, device, String::new(), String::new())
                    }
                    Event::Failed {
                        id,
                        device,
                        message,
                    } => ("failed", id, device, String::new(), message),
                };
                event_fields(kind, id, device, String::new(), token, detail)
            })
            .collect();
        let array = string_array(env, &fields)?;
        // Publish only after JNI allocation succeeds. The service can then claim
        // the socket even if the activity closes discovery before the handoff.
        if !pending.is_empty() && !registry.reaper_running {
            thread::Builder::new()
                .name("airbridge-reservations".into())
                .spawn(reap_reservations)
                .map_err(discovery_error)?;
            registry.reaper_running = true;
        }
        registry.reservations.extend(pending);
        Ok(array)
    })
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeDiscovery_stop(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
) {
    let discovery = registry().active.remove(&handle);
    drop(discovery);
}
