//! Wake the local player scanner on a platform change or a completed remote action.
mod bus;
#[cfg(test)]
mod tests;

use std::{
    io::{self, Read},
    os::{fd::AsRawFd, unix::net::UnixStream},
    time::{Duration, Instant},
};

use bus::Bus;
pub(super) use crate::wake::Wake as ScanWake;

const MIN_SIGNAL_INTERVAL: Duration = Duration::from_millis(40);
const SUBSCRIBE_RETRY: Duration = Duration::from_secs(30);

struct ScanSchedule {
    earliest_signal_scan: Instant,
    scan_at: Instant,
}

impl ScanSchedule {
    fn new(started: Instant, fallback_at: Instant) -> Self {
        Self {
            earliest_signal_scan: started + MIN_SIGNAL_INTERVAL,
            scan_at: fallback_at,
        }
    }

    fn changed(&mut self, now: Instant) {
        self.scan_at = self.scan_at.min(now.max(self.earliest_signal_scan));
    }

    fn deadline(&self) -> Instant {
        self.scan_at
    }
}

pub(super) struct ScanWait {
    receiver: UnixStream,
    bus: Option<Bus>,
    retry_at: Option<Instant>,
}

impl ScanWait {
    pub(super) fn new(receiver: UnixStream) -> Self {
        Self {
            receiver,
            bus: None,
            retry_at: None,
        }
    }

    pub(super) fn subscribe(&mut self, enabled: bool) {
        if !enabled {
            self.bus = None;
            self.retry_at = None;
        } else if self.bus.is_none() && self.retry_at.is_none_or(|next| next <= Instant::now()) {
            match Bus::open() {
                Ok(bus) => self.bus = Some(bus),
                Err(_) => self.subscription_failed(),
            }
        }
    }

    fn subscription_failed(&mut self) {
        self.bus = None;
        self.retry_at = Some(Instant::now() + SUBSCRIBE_RETRY);
    }

    pub(super) fn wait(&mut self, started: Instant, timeout: Duration) {
        let mut timing = ScanSchedule::new(started, Instant::now() + timeout);
        loop {
            let mut descriptors = [
                libc::pollfd {
                    fd: self.receiver.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: -1,
                    events: 0,
                    revents: 0,
                },
            ];
            let mut bus_timeout = None;
            if let Some(bus) = &mut self.bus {
                let events = bus.process().and_then(|changed| {
                    if changed {
                        timing.changed(Instant::now());
                    }
                    bus.poll_descriptor()
                });
                match events {
                    Ok((descriptor, timeout)) => {
                        descriptors[1] = descriptor;
                        bus_timeout = timeout;
                    }
                    Err(_) => self.subscription_failed(),
                }
            }
            let remaining = timing.deadline().saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return;
            }
            let wait = bus_timeout.unwrap_or(remaining).min(remaining);
            let millis = wait.as_nanos().div_ceil(1_000_000).min(i32::MAX as u128) as i32;
            // Both descriptor owners remain on this thread throughout poll.
            let ready =
                unsafe { libc::poll(descriptors.as_mut_ptr(), descriptors.len() as _, millis) };
            if ready < 0 {
                if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                self.subscription_failed();
                return;
            }
            if descriptors[0].revents != 0 {
                let mut pending = [0; 512];
                let _ = self.receiver.read(&mut pending);
                return;
            }
            if descriptors[1].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
                self.subscription_failed();
            }
        }
    }
}
