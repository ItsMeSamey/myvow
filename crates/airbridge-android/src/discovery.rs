use std::collections::HashMap;
use std::io;
use std::ptr;
use std::sync::{Mutex, MutexGuard, OnceLock};

use airbridge_core::discovery::{Device, Discovery, DiscoveryConfig, Event, Offer};
use airbridge_core::Mode;
use jni::objects::{JClass, JObject, JString};
use jni::sys::{jboolean, jint, jlong, jobjectArray, jstring, JNI_FALSE};
use jni::JNIEnv;

use super::{jni_call, BridgeError};

#[derive(Default)]
struct DiscoveryRegistry {
    last_handle: jlong,
    active: HashMap<jlong, Discovery>,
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

fn event_fields(event: Event) -> [String; 8] {
    let (kind, id, device, bind, remote, key, detail) = match event {
        Event::Incoming(Offer { id, device }) => (
            "incoming",
            id,
            device,
            String::new(),
            String::new(),
            String::new(),
            String::new(),
        ),
        Event::Connected { id, device, config } => {
            let remote = match config.mode {
                Mode::Host => String::new(),
                Mode::Join(peer) => peer.to_string(),
            };
            (
                "connected",
                id,
                device,
                config.bind.to_string(),
                remote,
                config.key.to_string(),
                String::new(),
            )
        }
        Event::Declined { id, device } => (
            "declined",
            id,
            device,
            String::new(),
            String::new(),
            String::new(),
            String::new(),
        ),
        Event::Expired { id, device } => (
            "expired",
            id,
            device,
            String::new(),
            String::new(),
            String::new(),
            String::new(),
        ),
        Event::Failed {
            id,
            device,
            message,
        } => (
            "failed",
            id,
            device,
            String::new(),
            String::new(),
            String::new(),
            message,
        ),
    };
    [
        kind.into(),
        id,
        device.id,
        device.name,
        bind,
        remote,
        key,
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
) -> jlong {
    jni_call(env, 0, |env| {
        let name = String::from(env.get_string(&name)?);
        let discovery = Discovery::start(DiscoveryConfig {
            name,
            audio_port: audio_port(port)?,
            prefer_host: prefer_host != JNI_FALSE,
        })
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
pub extern "system" fn Java_app_smallthings_airbridge_NativeDiscovery_devices(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
) -> jobjectArray {
    jni_call(env, ptr::null_mut(), |env| {
        let devices = with_discovery(handle, |discovery| Ok(discovery.devices()))?;
        let fields: Vec<_> = devices
            .into_iter()
            .flat_map(|Device { id, name }| [id, name])
            .collect();
        string_array(env, &fields)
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
        let events = with_discovery(handle, |discovery| Ok(discovery.poll()))?;
        let fields: Vec<_> = events.into_iter().flat_map(event_fields).collect();
        string_array(env, &fields)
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
