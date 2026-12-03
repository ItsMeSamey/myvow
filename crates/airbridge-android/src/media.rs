use std::sync::Arc;

use airbridge_core::{
    MediaAction, MediaActionStatus, MediaControl, MediaControlResult, MediaPlayback, MediaPlayer,
    MediaSeek, Session, MAX_MEDIA_ARTWORK_BYTES, MAX_MEDIA_PLAYERS,
};
use jni::objects::{JByteArray, JClass, JLongArray, JObjectArray, JString};
use jni::sys::{jboolean, jbyteArray, jint, jlong, jlongArray, jobjectArray, JNI_FALSE};
use jni::JNIEnv;

use super::{jni_call, sessions, BridgeError};

// The final publish field is a source item serial. The final remote field is an artwork generation.
const PUBLISH_PLAYER_FIELDS: usize = 10;
const REMOTE_PLAYER_FIELDS: usize = 10;
const CAN_PLAY: u8 = 1;
const CAN_PAUSE: u8 = 2;
const CAN_NEXT: u8 = 4;
const CAN_PREVIOUS: u8 = 8;
const CAN_SEEK_BACKWARD: u8 = 16;
const CAN_SEEK_FORWARD: u8 = 32;
const CAN_REWIND: u8 = 64;
const CAN_FAST_FORWARD: u8 = 128;

fn session(handle: jlong) -> Result<Arc<Session>, BridgeError> {
    sessions()
        .active
        .get(&handle)
        .map(|active| Arc::clone(&active.session))
        .ok_or(BridgeError::Inactive)
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeMedia_startEventObserver(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
) -> jlong {
    jni_call(env, 0, |_| {
        let observer = session(handle)?.start_media_event_observer();
        if observer == 0 {
            return Err(BridgeError::Inactive);
        }
        Ok(observer as jlong)
    })
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeMedia_waitForEvents(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
    observer: jlong,
) -> jint {
    // The registry lock is released before the Android media observer thread sleeps.
    let Ok(session) = session(handle) else {
        return -1;
    };
    let Some(events) = session.wait_media_events(observer as u64, None) else {
        return -1;
    };
    jint::from(events.control_ready)
        | (jint::from(events.action_result) << 1)
        | (jint::from(events.media_changed) << 2)
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeMedia_setPresentationObserved(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
    observer: jlong,
    observed: jboolean,
) {
    if let Ok(session) = session(handle) {
        session.set_media_observer_presentation(observer as u64, observed != JNI_FALSE);
    }
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeMedia_stopEventObserver(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
    observer: jlong,
) {
    if let Ok(session) = session(handle) {
        session.stop_media_event_observer(observer as u64);
    }
}

fn player_id(value: jlong) -> Result<u32, BridgeError> {
    match u32::try_from(value) {
        Ok(id) if id != 0 => Ok(id),
        _ => Err(BridgeError::Input("Invalid media player ID")),
    }
}

fn action(value: jint) -> Result<MediaAction, BridgeError> {
    u8::try_from(value)
        .ok()
        .and_then(MediaAction::from_wire)
        .ok_or(BridgeError::Input("Invalid media action"))
}

fn optional_millis(value: &str) -> Result<Option<u64>, BridgeError> {
    if value.is_empty() {
        return Ok(None);
    }
    value
        .parse::<u64>()
        .ok()
        .filter(|&value| jlong::try_from(value).is_ok())
        .map(Some)
        .ok_or(BridgeError::Input("Invalid media progress"))
}

fn item_serial(value: &str) -> Result<Option<u64>, BridgeError> {
    if value.is_empty() {
        return Ok(None);
    }
    value
        .parse::<jlong>()
        .ok()
        .filter(|&serial| serial > 0)
        .map(|serial| Some(serial as u64))
        .ok_or(BridgeError::Input("Invalid media item serial"))
}

fn seek_token(value: jlong) -> Result<u32, BridgeError> {
    u32::try_from(value)
        .ok()
        .filter(|&value| value != 0)
        .ok_or(BridgeError::Input("Invalid media track token"))
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeMedia_publish(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
    players: JObjectArray<'_>,
) {
    jni_call(env, (), |env| {
        let length = env.get_array_length(&players)? as usize;
        if !length.is_multiple_of(PUBLISH_PLAYER_FIELDS)
            || length > PUBLISH_PLAYER_FIELDS * MAX_MEDIA_PLAYERS
        {
            return Err(BridgeError::Input("Invalid media player list"));
        }
        let mut decoded = Vec::with_capacity(length / PUBLISH_PLAYER_FIELDS);
        let mut items = Vec::with_capacity(length / PUBLISH_PLAYER_FIELDS);
        let mut field = |index: usize| -> Result<String, BridgeError> {
            let value = JString::from(env.get_object_array_element(&players, index as jint)?);
            let text = String::from(env.get_string(&value)?);
            env.delete_local_ref(value)?;
            Ok(text)
        };
        for start in (0..length).step_by(PUBLISH_PLAYER_FIELDS) {
            let id = field(start)?
                .parse::<jlong>()
                .map_err(|_| BridgeError::Input("Invalid media player ID"))?;
            let id = player_id(id)?;
            if let Some(serial) = item_serial(&field(start + 9)?)? {
                items.push((id, serial));
            }
            let name = field(start + 1)?;
            let title = field(start + 2)?;
            let artist = field(start + 8)?;
            let playback = match field(start + 3)?.as_str() {
                "0" => MediaPlayback::Paused,
                "1" => MediaPlayback::Playing,
                "2" => MediaPlayback::Stopped,
                _ => return Err(BridgeError::Input("Invalid media playback state")),
            };
            let caps = field(start + 4)?
                .parse::<u8>()
                .map_err(|_| BridgeError::Input("Invalid media player capabilities"))?;
            decoded.push(MediaPlayer {
                id,
                name,
                title: (!title.is_empty()).then_some(title),
                artist: (!artist.is_empty()).then_some(artist),
                playback,
                can_play: caps & CAN_PLAY != 0,
                can_pause: caps & CAN_PAUSE != 0,
                can_next: caps & CAN_NEXT != 0,
                can_previous: caps & CAN_PREVIOUS != 0,
                can_seek_backward: caps & CAN_SEEK_BACKWARD != 0,
                can_seek_forward: caps & CAN_SEEK_FORWARD != 0,
                can_rewind: caps & CAN_REWIND != 0,
                can_fast_forward: caps & CAN_FAST_FORWARD != 0,
                position_ms: optional_millis(&field(start + 5)?)?,
                duration_ms: optional_millis(&field(start + 6)?)?,
                seek_token: match field(start + 7)?.as_str() {
                    "" => None,
                    token => {
                        Some(seek_token(token.parse().map_err(|_| {
                            BridgeError::Input("Invalid media track token")
                        })?)?)
                    }
                },
            });
        }
        session(handle)?
            .publish_media_with_items(decoded, &items)
            .map_err(|error| BridgeError::Io(error.to_string()))
    })
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeMedia_publishArtwork(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
    id: jlong,
    bytes: JByteArray<'_>,
) {
    jni_call(env, (), |env| {
        let session = session(handle)?;
        let id = player_id(id)?;
        let artwork = if bytes.is_null() {
            None
        } else {
            if env.get_array_length(&bytes)? as usize > MAX_MEDIA_ARTWORK_BYTES {
                return Err(BridgeError::Input("Media artwork exceeds the size limit"));
            }
            Some(env.convert_byte_array(&bytes)?)
        };
        session
            .publish_media_artwork(id, artwork.as_deref())
            .map_err(|error| BridgeError::Io(error.to_string()))
    })
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeMedia_remoteArtwork(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
    id: jlong,
    title: JString<'_>,
    token: jlong,
    artist: JString<'_>,
    generation: jlong,
) -> jbyteArray {
    jni_call(env, std::ptr::null_mut(), |env| {
        let session = session(handle)?;
        let id = player_id(id)?;
        let expected_token = if token == 0 {
            None
        } else {
            Some(seek_token(token)?)
        };
        let expected_title = if title.is_null() {
            None
        } else {
            Some(String::from(env.get_string(&title)?))
        };
        let expected_artist = if artist.is_null() {
            None
        } else {
            Some(String::from(env.get_string(&artist)?))
        };
        let artwork = session.remote_media_artwork_at(
            id,
            expected_title.as_deref(),
            expected_artist.as_deref(),
            expected_token,
            generation as u64,
        );
        match artwork {
            Some(bytes) => Ok(env.byte_array_from_slice(&bytes)?.into_raw()),
            None => Ok(std::ptr::null_mut()),
        }
    })
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeMedia_remote(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
) -> jobjectArray {
    jni_call(env, std::ptr::null_mut(), |env| {
        let session = session(handle)?;
        let (supported, players) = session.remote_media_with_artwork_generations();
        let mut rows = Vec::with_capacity(1 + players.len() * REMOTE_PLAYER_FIELDS);
        rows.push(u8::from(supported).to_string());
        for (player, generation) in players {
            let generation = generation as jlong;
            let caps = (u8::from(player.can_play) * CAN_PLAY)
                | (u8::from(player.can_pause) * CAN_PAUSE)
                | (u8::from(player.can_next) * CAN_NEXT)
                | (u8::from(player.can_previous) * CAN_PREVIOUS)
                | (u8::from(player.can_seek_backward) * CAN_SEEK_BACKWARD)
                | (u8::from(player.can_seek_forward) * CAN_SEEK_FORWARD)
                | (u8::from(player.can_rewind) * CAN_REWIND)
                | (u8::from(player.can_fast_forward) * CAN_FAST_FORWARD);
            rows.extend([
                player.id.to_string(),
                player.name,
                player.title.unwrap_or_default(),
                match player.playback {
                    MediaPlayback::Paused => "0",
                    MediaPlayback::Playing => "1",
                    MediaPlayback::Stopped => "2",
                    MediaPlayback::Unknown => "3",
                }
                .into(),
                caps.to_string(),
                player
                    .position_ms
                    .map(|ms| ms.to_string())
                    .unwrap_or_default(),
                player
                    .duration_ms
                    .map(|ms| ms.to_string())
                    .unwrap_or_default(),
                player
                    .seek_token
                    .map(|token| token.to_string())
                    .unwrap_or_default(),
                player.artist.unwrap_or_default(),
                generation.to_string(),
            ]);
        }
        let result =
            env.new_object_array(rows.len() as jint, "java/lang/String", JString::default())?;
        for (index, row) in rows.into_iter().enumerate() {
            let value = env.new_string(row)?;
            env.set_object_array_element(&result, index as jint, &value)?;
            env.delete_local_ref(value)?;
        }
        Ok(result.into_raw())
    })
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeMedia_requestAction(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
    id: jlong,
    control: jint,
) {
    jni_call(env, (), |_| {
        session(handle)?
            .request_media_action(player_id(id)?, action(control)?)
            .map_err(|error| BridgeError::Io(error.to_string()))
    })
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeMedia_requestSeek(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
    id: jlong,
    token: jlong,
    position: jlong,
) {
    jni_call(env, (), |_| {
        let seek = MediaSeek {
            track_token: seek_token(token)?,
            position_ms: u64::try_from(position)
                .map_err(|_| BridgeError::Input("Invalid media seek position"))?,
        };
        session(handle)?
            .request_media_seek(player_id(id)?, seek)
            .map_err(|error| BridgeError::Io(error.to_string()))
    })
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeMedia_takeActions(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
) -> jlongArray {
    jni_call(env, std::ptr::null_mut(), |env| {
        encode_controls(env, session(handle)?.take_media_controls())
    })
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeMedia_takeActionsExcept(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
    excluded: JLongArray<'_>,
) -> jlongArray {
    jni_call(env, std::ptr::null_mut(), |env| {
        let length = env.get_array_length(&excluded)? as usize;
        if length > MAX_MEDIA_PLAYERS {
            return Err(BridgeError::Input("Invalid media player list"));
        }
        let mut ids = vec![0; length];
        env.get_long_array_region(&excluded, 0, &mut ids)?;
        let ids = ids
            .into_iter()
            .map(player_id)
            .collect::<Result<Vec<_>, _>>()?;
        encode_controls(env, session(handle)?.take_media_controls_excluding(&ids))
    })
}

fn encode_controls(
    env: &mut JNIEnv<'_>,
    controls: Vec<MediaControl>,
) -> Result<jlongArray, BridgeError> {
    let actions: Vec<_> = controls
        .into_iter()
        .flat_map(|control| {
            let (token, position) = control.seek.map_or((0, 0), |seek| {
                (jlong::from(seek.track_token), seek.position_ms as jlong)
            });
            [
                control.request_id as jlong,
                jlong::from(control.player_id),
                jlong::from(control.action as u8),
                token,
                position,
            ]
        })
        .collect();
    let result = env.new_long_array(actions.len() as jint)?;
    env.set_long_array_region(&result, 0, &actions)?;
    Ok(result.into_raw())
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeMedia_completeAction(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
    request_id: jlong,
    result: jint,
) {
    jni_call(env, (), |_| {
        let result = match result {
            0 => MediaControlResult::Applied,
            1 => MediaControlResult::Unavailable,
            2 => MediaControlResult::Failed,
            _ => return Err(BridgeError::Input("Invalid media action result")),
        };
        session(handle)?.complete_media_control(request_id as u64, result);
        Ok(())
    })
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeMedia_actionStatus(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
) -> jint {
    jni_call(env, 0, |_| {
        Ok(match session(handle)?.media_action_status() {
            MediaActionStatus::Idle => 0,
            MediaActionStatus::Pending => 1,
            MediaActionStatus::Applied => 2,
            MediaActionStatus::Unavailable => 3,
            MediaActionStatus::Failed => 4,
            MediaActionStatus::TimedOut => 5,
            MediaActionStatus::Disconnected => 6,
        })
    })
}

#[cfg(test)]
mod tests {
    use super::item_serial;

    #[test]
    fn source_item_serial_accepts_unknown_or_positive_java_longs() {
        assert!(matches!(item_serial(""), Ok(None)));
        assert!(matches!(item_serial("42"), Ok(Some(42))));
        assert!(matches!(
            item_serial("9223372036854775807"),
            Ok(Some(9223372036854775807))
        ));
        for invalid in ["0", "-1", "9223372036854775808", "unknown"] {
            assert!(item_serial(invalid).is_err());
        }
    }
}
