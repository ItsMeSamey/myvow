use std::io;
use std::os::fd::{AsFd, AsRawFd};
use std::time::Instant;

/// Wait for input up to the audio deadline, including fractions of a millisecond.
pub(super) fn wait_readable(socket: &impl AsFd, cutoff: Instant) -> io::Result<bool> {
    let remaining = cutoff.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Ok(false);
    }
    let mut watched = libc::pollfd {
        fd: socket.as_fd().as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    let timeout = libc::timespec {
        tv_sec: remaining.as_secs().try_into().unwrap_or(libc::time_t::MAX),
        tv_nsec: remaining.subsec_nanos() as _,
    };
    // SAFETY: the socket stays borrowed, watched is one writable pollfd, and
    // timeout is initialized and live through this call. Keep the signal mask.
    let result = unsafe { libc::ppoll(&mut watched, 1, &timeout, std::ptr::null()) };
    match result {
        -1 => Err(io::Error::last_os_error()),
        0 => Ok(false),
        _ if watched.revents & libc::POLLIN != 0 => Ok(true),
        _ => Err(io::Error::other(
            "Audio socket reported an exceptional event",
        )),
    }
}
