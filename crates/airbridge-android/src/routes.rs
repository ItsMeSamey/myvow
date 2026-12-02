use std::sync::Arc;

use airbridge_core::{AudioRoute, AudioRouteIntent, AudioRouteResult, AudioRouteStatus, Session};
use jni::objects::JClass;
use jni::sys::{jboolean, jint, jlong, jlongArray, JNI_FALSE};
use jni::JNIEnv;

use crate::{jni_call, sessions, BridgeError};

fn session(handle: jlong) -> Result<Arc<Session>, BridgeError> {
    sessions()
        .active
        .get(&handle)
        .map(|active| Arc::clone(&active.session))
        .ok_or(BridgeError::Inactive)
}

fn route(value: jint) -> Result<AudioRoute, BridgeError> {
    match value {
        0 => Ok(AudioRoute::Send),
        1 => Ok(AudioRoute::Receive),
        _ => Err(BridgeError::Input("Unknown audio route")),
    }
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeBridge_requestAudioRoute(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
    direction: jint,
    intent: jint,
) {
    jni_call(env, (), |_| {
        let intent = u8::try_from(intent)
            .ok()
            .and_then(AudioRouteIntent::from_wire)
            .ok_or(BridgeError::Input("Unknown audio route intent"))?;
        session(handle)?
            .request_audio_route(route(direction)?, intent)
            .map_err(|error| BridgeError::Io(error.to_string()))
    });
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeBridge_takeAudioRouteRequests(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
) -> jlongArray {
    jni_call(env, std::ptr::null_mut(), |env| {
        let requests = session(handle)?.take_audio_route_requests();
        let fields: Vec<jlong> = requests
            .into_iter()
            .flat_map(|request| {
                [
                    request.request_id as jlong,
                    request.route as jlong,
                    request.intent as jlong,
                ]
            })
            .collect();
        let array = env.new_long_array(fields.len() as jint)?;
        env.set_long_array_region(&array, 0, &fields)?;
        Ok(array.into_raw())
    })
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeBridge_isAudioRouteRequestCurrent(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
    request: jlong,
) -> jboolean {
    jni_call(env, JNI_FALSE, |_| {
        Ok(u8::from(
            session(handle)?.is_audio_route_request_current(request as u64),
        ))
    })
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeBridge_isAudioRouteRequestPending(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
    request: jlong,
) -> jboolean {
    jni_call(env, JNI_FALSE, |_| {
        Ok(u8::from(
            session(handle)?.is_audio_route_request_pending(request as u64),
        ))
    })
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeBridge_completeAudioRouteRequest(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
    request: jlong,
    applied: jboolean,
) {
    jni_call(env, (), |_| {
        let result = if applied == JNI_FALSE {
            AudioRouteResult::Rejected
        } else {
            AudioRouteResult::Applied
        };
        session(handle)?.complete_audio_route_request(request as u64, result);
        Ok(())
    });
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeBridge_audioRouteStatus(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
    direction: jint,
) -> jint {
    jni_call(env, 0, |_| {
        Ok(
            match session(handle)?.audio_route_status(route(direction)?) {
                AudioRouteStatus::Idle => 0,
                AudioRouteStatus::Pending => 1,
                AudioRouteStatus::Applied => 2,
                AudioRouteStatus::Rejected => 3,
                AudioRouteStatus::TimedOut => 4,
                AudioRouteStatus::Disconnected => 5,
            },
        )
    })
}
