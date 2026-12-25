use std::sync::Arc;

use airbridge_core::{
    AudioPreferenceField, AudioPreferenceRegister, AudioPreferenceSnapshot, AudioPreferences,
    CodecProfileRegister, SendCodecPreference, Session,
};
use jni::objects::{JClass, JLongArray, JString};
use jni::sys::{jboolean, jint, jlong, jlongArray, JNI_FALSE};
use jni::JNIEnv;

use crate::{jni_call, sessions, BridgeError};

const PREFERENCE_FIELDS: usize = 12;
const SNAPSHOT_FIELDS: usize = PREFERENCE_FIELDS + 1;

fn session(handle: jlong) -> Result<Arc<Session>, BridgeError> {
    sessions()
        .active
        .get(&handle)
        .map(|active| Arc::clone(&active.session))
        .ok_or(BridgeError::Inactive)
}

fn field(value: jint) -> Result<AudioPreferenceField, BridgeError> {
    match value {
        0 => Ok(AudioPreferenceField::Quality),
        1 => Ok(AudioPreferenceField::Protection),
        _ => Err(BridgeError::Input("Unknown audio preference")),
    }
}

fn value(value: jint) -> Result<u8, BridgeError> {
    u8::try_from(value)
        .ok()
        .filter(|value| *value <= 100)
        .ok_or(BridgeError::Input(
            "Audio preference must be between 0 and 100",
        ))
}

fn register(fields: &[jlong]) -> Result<AudioPreferenceRegister, BridgeError> {
    Ok(AudioPreferenceRegister {
        value: u8::try_from(fields[0])
            .map_err(|_| BridgeError::Input("Invalid audio preference value"))?,
        revision: u64::try_from(fields[1])
            .map_err(|_| BridgeError::Input("Invalid audio preference revision"))?,
        writer: u8::try_from(fields[2])
            .map_err(|_| BridgeError::Input("Invalid audio preference writer"))?,
    })
}

fn pair(fields: &[jlong]) -> Result<AudioPreferences, BridgeError> {
    let preferences = AudioPreferences {
        quality: register(&fields[..3])?,
        protection: register(&fields[3..6])?,
        codec_profiles: [
            codec_profile(&fields[6..9])?,
            codec_profile(&fields[9..12])?,
        ],
    };
    preferences
        .validate()
        .map_err(|error| BridgeError::Io(error.to_string()))?;
    Ok(preferences)
}

fn codec_profile(fields: &[jlong]) -> Result<CodecProfileRegister, BridgeError> {
    Ok(CodecProfileRegister {
        preference: codec_preference(fields[0])?,
        revision: u64::try_from(fields[1])
            .map_err(|_| BridgeError::Input("Invalid codec profile revision"))?,
        writer: u8::try_from(fields[2])
            .map_err(|_| BridgeError::Input("Invalid codec profile writer"))?,
    })
}

fn codec_preference(packed: jlong) -> Result<SendCodecPreference, BridgeError> {
    let packed = u32::try_from(packed).map_err(|_| BridgeError::Input("Invalid codec profile"))?;
    SendCodecPreference::from_packed(packed).map_err(|error| BridgeError::Io(error.to_string()))
}

fn read<const N: usize>(
    env: &mut JNIEnv<'_>,
    fields: &JLongArray<'_>,
) -> Result<[jlong; N], BridgeError> {
    if env.get_array_length(fields)? != N as jint {
        return Err(BridgeError::Input("Invalid audio preference field count"));
    }
    let mut values = [0; N];
    env.get_long_array_region(fields, 0, &mut values)?;
    Ok(values)
}

fn fields(preferences: AudioPreferences) -> [jlong; PREFERENCE_FIELDS] {
    let q = preferences.quality;
    let p = preferences.protection;
    let [first, second] = preferences.codec_profiles;
    [
        jlong::from(q.value),
        q.revision as jlong,
        jlong::from(q.writer),
        jlong::from(p.value),
        p.revision as jlong,
        jlong::from(p.writer),
        jlong::from(first.preference.pack()),
        first.revision as jlong,
        jlong::from(first.writer),
        jlong::from(second.preference.pack()),
        second.revision as jlong,
        jlong::from(second.writer),
    ]
}

fn array(env: &mut JNIEnv<'_>, values: &[jlong]) -> Result<jlongArray, BridgeError> {
    let output = env.new_long_array(values.len() as jint)?;
    env.set_long_array_region(&output, 0, values)?;
    Ok(output.into_raw())
}

fn snapshot(
    env: &mut JNIEnv<'_>,
    snapshot: AudioPreferenceSnapshot,
) -> Result<jlongArray, BridgeError> {
    let mut output = [0; SNAPSHOT_FIELDS];
    output[0] = snapshot.context as jlong;
    output[1..].copy_from_slice(&fields(snapshot.preferences));
    array(env, &output)
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeBridge_prepareSavedAudioPreference(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    local_id: JString<'_>,
    peer_id: JString<'_>,
    persisted: JLongArray<'_>,
    staged: JLongArray<'_>,
    field_id: jint,
    requested: jint,
) -> jlongArray {
    jni_call(env, std::ptr::null_mut(), |env| {
        let local = String::from(env.get_string(&local_id)?);
        let peer = String::from(env.get_string(&peer_id)?);
        let writer = AudioPreferences::writer_for_pair(&local, &peer)
            .map_err(|error| BridgeError::Io(error.to_string()))?;
        let current = pair(&read::<PREFERENCE_FIELDS>(env, &persisted)?)?;
        let current = if staged.is_null() {
            current
        } else {
            current
                .merged(pair(&read::<PREFERENCE_FIELDS>(env, &staged)?)?)
                .map_err(|error| BridgeError::Io(error.to_string()))?
        };
        let next = match field_id {
            2 => current.edited_codec_profile(
                writer,
                codec_preference(jlong::from(requested))?,
                writer,
            ),
            3 => current.edited_codec_profile(
                1 - writer,
                codec_preference(jlong::from(requested))?,
                writer,
            ),
            _ => current.edited(field(field_id)?, value(requested)?, writer),
        }
        .map_err(|error| BridgeError::Io(error.to_string()))?;
        array(env, &fields(next))
    })
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeBridge_mergeAudioPreferences(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    left: JLongArray<'_>,
    right: JLongArray<'_>,
) -> jlongArray {
    jni_call(env, std::ptr::null_mut(), |env| {
        let left = pair(&read::<PREFERENCE_FIELDS>(env, &left)?)?;
        let right = pair(&read::<PREFERENCE_FIELDS>(env, &right)?)?;
        let merged = left
            .merged(right)
            .map_err(|error| BridgeError::Io(error.to_string()))?;
        array(env, &fields(merged))
    })
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeBridge_configureAudioPreferences(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
    local_id: JString<'_>,
    peer_id: JString<'_>,
    persisted: JLongArray<'_>,
    storage_confirmed: jboolean,
) -> jlongArray {
    jni_call(env, std::ptr::null_mut(), |env| {
        let local = String::from(env.get_string(&local_id)?);
        let peer = String::from(env.get_string(&peer_id)?);
        let current = pair(&read::<PREFERENCE_FIELDS>(env, &persisted)?)?;
        let configured = session(handle)?
            .configure_audio_preferences(&local, &peer, current, storage_confirmed != JNI_FALSE)
            .map_err(|error| BridgeError::Io(error.to_string()))?;
        snapshot(env, configured)
    })
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeBridge_pendingAudioPreferences(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
) -> jlongArray {
    jni_call(env, std::ptr::null_mut(), |env| {
        session(handle)?
            .pending_audio_preferences()
            .map_or(Ok(std::ptr::null_mut()), |pending| snapshot(env, pending))
    })
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeBridge_audioPreferenceSnapshot(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
) -> jlongArray {
    jni_call(env, std::ptr::null_mut(), |env| {
        session(handle)?
            .audio_preference_snapshot()
            .map_or(Ok(std::ptr::null_mut()), |current| snapshot(env, current))
    })
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeBridge_stageSavedAudioPreferences(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
    context: jlong,
    persisted: JLongArray<'_>,
) -> jlongArray {
    jni_call(env, std::ptr::null_mut(), |env| {
        if context <= 0 {
            return Err(BridgeError::Input("Invalid audio preference context"));
        }
        let current = pair(&read::<PREFERENCE_FIELDS>(env, &persisted)?)?;
        let staged = session(handle)?
            .stage_saved_audio_preferences(context as u64, current)
            .map_err(|error| BridgeError::Io(error.to_string()))?;
        snapshot(env, staged)
    })
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeBridge_commitAudioPreferences(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
    persisted: JLongArray<'_>,
    storage_operation: jlong,
) {
    jni_call(env, (), |env| {
        let raw = read::<SNAPSHOT_FIELDS>(env, &persisted)?;
        if raw[0] <= 0 {
            return Err(BridgeError::Input("Invalid audio preference context"));
        }
        if storage_operation <= 0 {
            return Err(BridgeError::Input(
                "Invalid audio preference storage operation",
            ));
        }
        let committed = AudioPreferenceSnapshot {
            context: raw[0] as u64,
            preferences: pair(&raw[1..])?,
        };
        session(handle)?
            .commit_audio_preferences(committed, storage_operation as u64)
            .map_err(|error| BridgeError::Io(error.to_string()))
    });
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeBridge_markAudioPreferenceStorageUnconfirmed(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
    context: jlong,
) -> jlong {
    jni_call(env, 0, |_| {
        if context <= 0 {
            return Err(BridgeError::Input("Invalid audio preference context"));
        }
        session(handle)?
            .mark_audio_preference_storage_unconfirmed(context as u64)
            .map(|operation| operation as jlong)
            .map_err(|error| BridgeError::Io(error.to_string()))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn java_fields_preserve_each_register_and_the_largest_revision() {
        let source = AudioPreferences {
            quality: AudioPreferenceRegister {
                value: 0,
                revision: i64::MAX as u64,
                writer: 1,
            },
            protection: AudioPreferenceRegister {
                value: 100,
                revision: 19,
                writer: 0,
            },
            codec_profiles: [
                CodecProfileRegister {
                    preference: SendCodecPreference::from_packed(1).unwrap(),
                    revision: i64::MAX as u64,
                    writer: 1,
                },
                CodecProfileRegister::default(),
            ],
        };
        let raw = fields(source);
        assert_eq!(raw, [0, i64::MAX, 1, 100, 19, 0, 1, i64::MAX, 1, 0, 0, 0]);
        assert!(pair(&raw).is_ok_and(|restored| restored == source));
        let defaults = AudioPreferences::default();
        assert!(pair(&fields(defaults)).is_ok_and(|restored| restored == defaults));
    }

    #[test]
    fn fixed_codec_ids_round_trip_from_both_android_directions() {
        let raw = [100, 0, 0, 100, 0, 0, 0x800000, 1, 0, 0x800001, 2, 1];
        assert!(pair(&raw).is_ok_and(|restored| fields(restored) == raw));
    }

    #[test]
    fn extended_opus_rates_and_ldac_match_android_words() {
        for profile in [0x180001, 0x1000001, 0x1080001, 0x2000001] {
            let raw = [100, 0, 0, 100, 0, 0, profile, 1, 0, 0x4000000, 2, 1];
            assert!(pair(&raw).is_ok_and(|restored| fields(restored) == raw));
        }
    }

    #[test]
    fn invalid_java_values_do_not_become_an_accepted_register() {
        for bad in [
            [-1, 1, 0, 100, 0, 0],
            [101, 1, 0, 100, 0, 0],
            [100, -1, 0, 100, 0, 0],
            [100, 1, 2, 100, 0, 0],
            [99, 0, 0, 100, 0, 0],
            [100, 0, 1, 100, 0, 0],
        ] {
            let mut raw = fields(AudioPreferences::default());
            raw[..6].copy_from_slice(&bad);
            assert!(pair(&raw).is_err());
        }
        for (offset, value) in [(6, 1), (7, -1), (8, 2), (9, 1 << 27)] {
            let mut raw = fields(AudioPreferences::default());
            raw[offset] = value;
            assert!(pair(&raw).is_err());
        }
    }

    #[test]
    fn java_field_numbers_and_slider_bounds_match_the_contract() {
        assert!(matches!(field(0), Ok(AudioPreferenceField::Quality)));
        assert!(matches!(field(1), Ok(AudioPreferenceField::Protection)));
        assert!(field(-1).is_err());
        assert!(field(2).is_err());
        assert!(matches!(value(0), Ok(0)));
        assert!(matches!(value(100), Ok(100)));
        assert!(value(-1).is_err());
        assert!(value(101).is_err());
    }
}
