use super::{jni_call, sessions, BridgeError};
use airbridge_core::{Session, Stream};
use jni::objects::{JByteArray, JClass};
use jni::sys::{jboolean, jbyteArray, jint, jlong, JNI_FALSE};
use jni::JNIEnv;
use std::io::{self, Read};
use std::sync::Arc;

const LIMIT: usize = 128;

fn session(handle: jlong) -> Result<Arc<Session>, BridgeError> {
    sessions()
        .active
        .get(&handle)
        .map(|a| Arc::clone(&a.session))
        .ok_or(BridgeError::Inactive)
}

// The mixer worker batches one bounded inventory and its pending commands per JNI turn.
// Use standard UTF-8, not Java modified UTF-8, for non-BMP app names.
fn read_text(input: &mut &[u8]) -> io::Result<String> {
    let mut length = [0; 2];
    input.read_exact(&mut length)?;
    let bytes = input
        .split_off(..usize::from(u16::from_be_bytes(length)))
        .ok_or(io::ErrorKind::UnexpectedEof)?;
    Ok(String::from_utf8_lossy(bytes).into_owned())
}

fn decode(mut input: &[u8]) -> io::Result<Vec<Stream>> {
    let mut rows = Vec::new();
    while !input.is_empty() {
        if rows.len() >= LIMIT {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut id = [0; 4];
        let mut flags = [0; 2];
        input.read_exact(&mut id)?;
        input.read_exact(&mut flags)?;
        let volume = match flags[0] {
            0..=150 => Some(u16::from(flags[0])),
            255 => None,
            _ => return Err(io::ErrorKind::InvalidData.into()),
        };
        rows.push(Stream {
            id: u32::from_be_bytes(id),
            volume,
            muted: flags[1] != 0,
            app: read_text(&mut input)?,
            title: read_text(&mut input)?,
        });
    }
    Ok(rows)
}

fn encode_row(row: &Stream, out: &mut Vec<u8>) {
    out.extend(row.id.to_be_bytes());
    out.push(row.volume.map_or(255, |v| v.min(150) as u8));
    out.push(u8::from(row.muted));
    for s in [&row.app, &row.title] {
        let text = &s[..s.floor_char_boundary(s.len().min(512))];
        out.extend((text.len() as u16).to_be_bytes());
        out.extend(text.as_bytes());
    }
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeBridge_syncMixer(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
    inventory: JByteArray<'_>,
) -> jbyteArray {
    jni_call(env, std::ptr::null_mut(), |env| {
        let session = session(handle)?;
        if env.get_array_length(&inventory)? > 132_352 {
            return Err(BridgeError::Input("Oversized stream inventory"));
        }
        let bytes = env.convert_byte_array(inventory)?;
        session.set_local_streams(
            decode(&bytes).map_err(|_| BridgeError::Input("Invalid stream inventory"))?,
        );
        let mut out = vec![0];
        for _ in 0..LIMIT {
            let Some((id, percent)) = session.take_stream_volume() else {
                break;
            };
            out[0] += 1;
            out.extend(id.to_be_bytes());
            out.push(percent as u8);
        }
        // The same fresh rows, visited once: no owned list or label clones.
        // The callback only appends bounded bytes; JNI allocation remains
        // outside the mixer lock, after draining the original commands.
        session.visit_remote_streams(|row| encode_row(row, &mut out));
        Ok(env.byte_array_from_slice(&out)?.into_raw())
    })
}

#[no_mangle]
pub extern "system" fn Java_app_smallthings_airbridge_NativeBridge_setRemoteVolume(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
    id: jlong,
    percent: jint,
) -> jboolean {
    jni_call(env, JNI_FALSE, |_| {
        let id = u32::try_from(id).map_err(|_| BridgeError::Input("Invalid stream"))?;
        let level = u16::try_from(percent).map_err(|_| BridgeError::Input("Invalid volume"))?;
        Ok(u8::from(
            session(handle)?.set_remote_stream_volume(id, level),
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // Exact previous encoder, retained only as byte-equivalence oracle.
    fn previous_encode(streams: &[Stream], out: &mut Vec<u8>) {
        for row in streams.iter().take(LIMIT) {
            out.extend(row.id.to_be_bytes());
            out.push(row.volume.map_or(255, |v| v.min(150) as u8));
            out.push(u8::from(row.muted));
            for s in [&row.app, &row.title] {
                let text = &s[..s.floor_char_boundary(s.len().min(512))];
                out.extend((text.len() as u16).to_be_bytes());
                out.extend(text.as_bytes());
            }
        }
    }

    #[test]
    fn borrowed_row_encoder_keeps_exact_previous_wire_bytes() {
        let rows: Vec<_> = (0..LIMIT as u32).map(|id| Stream {
            id,
            volume: (id != 0).then_some((id % 151) as u16),
            muted: id % 2 == 0,
            app: format!("{}🎧", "a".repeat(510)),
            title: if id == 1 { String::new() } else { format!("Track {id}") },
        }).collect();
        // Include actual command prefix to ensure appending never mutates it.
        let prefix = vec![1, 0, 0, 0, 7, 25];
        let mut old = prefix.clone();
        previous_encode(&rows, &mut old);
        let mut new = prefix.clone();
        for row in &rows { encode_row(row, &mut new); }
        assert_eq!(new, old);
        assert_eq!(&new[..prefix.len()], &prefix);
        assert_eq!(decode(&new[prefix.len()..]).unwrap(), decode(&old[prefix.len()..]).unwrap());
        let mut empty = prefix.clone();
        for row in &rows[..0] { encode_row(row, &mut empty); }
        assert_eq!(empty, prefix);
    }

    #[test]
    fn mixer_frame_matches_java_and_rejects_partial_records() {
        let row = Stream {
            id: u32::MAX,
            volume: None,
            muted: true,
            app: "🎧".into(),
            title: "x".into(),
        };
        let mut bytes = Vec::new();
        encode_row(&row, &mut bytes);
        assert_eq!(
            bytes,
            [255, 255, 255, 255, 255, 1, 0, 4, 240, 159, 142, 167, 0, 1, 120]
        );
        assert_eq!(decode(&bytes).unwrap(), vec![row]);
        assert!(decode(&bytes[..14]).is_err());
        bytes[4] = 151;
        assert!(decode(&bytes).is_err());
    }
}
