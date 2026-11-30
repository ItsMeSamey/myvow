use std::{
    io::{self, Read, Write},
    ptr,
};

use airbridge_core::{MAX_MEDIA_ARTWORK_BYTES, MAX_MEDIA_ARTWORK_EDGE};

use super::{MAX_EMBEDDED_BYTES, MAX_SOURCE_BYTES};

unsafe extern "C" {
    fn vow_thumbnail(
        data: *const u8,
        size: usize,
        output: *mut u8,
        capacity: usize,
        edge: libc::c_int,
    ) -> usize;
}

/// Hidden child mode. The caller supplies raster bytes through stdin.
pub(super) fn run() -> io::Result<()> {
    isolate_decoder()?;
    let mut input = Vec::new();
    io::stdin()
        .take(MAX_SOURCE_BYTES + 1)
        .read_to_end(&mut input)?;
    io::stdout().write_all(&normalize(&input))
}

fn isolate_decoder() -> io::Result<()> {
    let tighten_limit = |resource, maximum| {
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // The calls access only the initialized local limit structure.
        unsafe {
            if libc::getrlimit(resource, &mut limit) != 0 {
                return Err(io::Error::last_os_error());
            }
            limit.rlim_cur = limit.rlim_cur.min(maximum);
            limit.rlim_max = limit.rlim_max.min(maximum);
            if libc::setrlimit(resource, &limit) != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    };
    tighten_limit(libc::RLIMIT_AS, 256 * 1024 * 1024)?;
    tighten_limit(libc::RLIMIT_CPU, 1)?;
    let timer = libc::itimerval {
        it_interval: libc::timeval {
            tv_sec: 0,
            tv_usec: 0,
        },
        it_value: libc::timeval {
            tv_sec: 1,
            tv_usec: 500_000,
        },
    };
    // A dedicated child installs the one-shot timeout before reading or decoding.
    unsafe {
        let mut alarm = std::mem::zeroed();
        if libc::sigemptyset(&mut alarm) != 0
            || libc::sigaddset(&mut alarm, libc::SIGALRM) != 0
            || libc::sigprocmask(libc::SIG_UNBLOCK, &alarm, ptr::null_mut()) != 0
            || libc::signal(libc::SIGALRM, libc::SIG_DFL) == libc::SIG_ERR
            || libc::setitimer(libc::ITIMER_REAL, &timer, ptr::null_mut()) != 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

pub(super) fn normalize(input: &[u8]) -> Vec<u8> {
    if input.is_empty() || input.len() as u64 > MAX_SOURCE_BYTES {
        return Vec::new();
    }
    let mut output = vec![0; MAX_MEDIA_ARTWORK_BYTES];
    // The helper borrows both buffers for this call and writes within the supplied capacity.
    let length = unsafe {
        vow_thumbnail(
            input.as_ptr(),
            input.len(),
            output.as_mut_ptr(),
            output.len(),
            MAX_MEDIA_ARTWORK_EDGE as libc::c_int,
        )
    };
    if length == 0 {
        return super::raster::normalize(input).unwrap_or_default();
    }
    output.truncate(length);
    output
}

pub(super) fn decode_base64(data: &[u8]) -> Option<Vec<u8>> {
    if data.is_empty() || data.len() > MAX_EMBEDDED_BYTES || data.len() % 4 != 0 {
        return None;
    }
    let value = |byte| match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    };
    let mut decoded = Vec::with_capacity(data.len() / 4 * 3);
    let mut groups = data.chunks_exact(4).peekable();
    while let Some(group) = groups.next() {
        let first = value(group[0])?;
        let second = value(group[1])?;
        decoded.push((first << 2) | (second >> 4));
        if group[2] == b'=' && group[3] == b'=' && groups.peek().is_none() {
            break;
        }
        let third = value(group[2])?;
        decoded.push((second << 4) | (third >> 2));
        if group[3] == b'=' && groups.peek().is_none() {
            break;
        }
        decoded.push((third << 6) | value(group[3])?);
    }
    Some(decoded)
}

#[cfg(test)]
mod tests {
    use super::decode_base64;

    #[test]
    fn preserves_raster_bytes_and_rejects_invalid_base64() {
        assert_eq!(
            decode_base64(b"/9j/4AA=").as_deref(),
            Some(&b"\xff\xd8\xff\xe0\x00"[..])
        );
        assert_eq!(decode_base64(b"/w==").as_deref(), Some(&b"\xff"[..]));
        for invalid in [b"==AA", b"/w=A", b"/w= ", b"/w=!"] {
            assert!(decode_base64(invalid).is_none());
        }
        assert!(decode_base64(b"/w==abcd").is_none());
        assert!(decode_base64(b"/w=").is_none());
    }
}
