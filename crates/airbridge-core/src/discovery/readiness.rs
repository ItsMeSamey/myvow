//! Linux/Android discovery readiness. One existing worker owns mDNS and UDP;
//! the mDNS Future's waker and explicit actor signals share a coalescing eventfd.
use super::{
    Arc, Instant, Receiver, ServiceDaemon, ServiceEvent, Shared, UdpSocket, PUNCH_INTERVAL, SERVICE,
};
use rustix::{
    event::{eventfd, poll, EventfdFlags, PollFd, PollFlags},
    fd::OwnedFd,
    io::{read, write, Errno},
};
use std::{
    future::Future,
    io,
    pin::Pin,
    sync::{atomic::Ordering, OnceLock},
    task::{Context, Poll, Wake, Waker},
};

pub(super) struct WakeFd {
    fd: OwnedFd,
    failure: OnceLock<String>,
}

impl WakeFd {
    pub(super) fn new() -> io::Result<Arc<Self>> {
        Ok(Arc::new(Self {
            fd: eventfd(0, EventfdFlags::NONBLOCK | EventfdFlags::CLOEXEC)?,
            failure: OnceLock::new(),
        }))
    }

    pub(super) fn failure(&self) -> Option<&str> {
        self.failure.get().map(String::as_str)
    }

    pub(super) fn record_failure(&self, error: &io::Error) {
        let _ = self.failure.set(error.to_string());
    }

    pub(super) fn signal(&self) -> io::Result<()> {
        loop {
            let error = match write(&self.fd, &1u64.to_ne_bytes()) {
                Ok(8) | Err(Errno::AGAIN) => return Ok(()),
                Err(Errno::INTR) => continue,
                Err(error) => io::Error::other(format!("Discovery eventfd write: {error}")),
                Ok(_) => io::Error::other("Discovery eventfd short write"),
            };
            self.record_failure(&error);
            return Err(error);
        }
    }

    fn drain(&self) -> io::Result<()> {
        let mut value = [0; 8];
        loop {
            match read(&self.fd, &mut value) {
                Ok(8) | Err(Errno::AGAIN) => return Ok(()),
                Err(Errno::INTR) => continue,
                Err(error) => {
                    return Err(io::Error::other(format!("Discovery eventfd read: {error}")))
                }
                Ok(_) => return Err(io::Error::other("Discovery eventfd short read")),
            }
        }
    }

    /// Wait until UDP, an actor signal, an mDNS event, or the existing punch deadline.
    fn wait(&self, udp: &UdpSocket, deadline: Instant) -> io::Result<bool> {
        loop {
            if let Some(error) = self.failure() {
                return Err(io::Error::other(error.to_owned()));
            }
            // Round up, so an early timeout never creates a sub-millisecond spin.
            let timeout = i32::try_from(
                deadline
                    .saturating_duration_since(Instant::now())
                    .as_nanos()
                    .div_ceil(1_000_000),
            )
            .unwrap_or(i32::MAX);
            let mut fds = [
                PollFd::new(udp, PollFlags::IN),
                PollFd::new(&self.fd, PollFlags::IN),
            ];
            match poll(&mut fds, timeout) {
                Err(Errno::INTR) => continue,
                Err(error) => return Err(io::Error::other(format!("Discovery poll: {error}"))),
                Ok(0) => return Ok(false),
                Ok(_) => {}
            }
            let wake_flags = fds[1].revents();
            if wake_flags.intersects(PollFlags::ERR | PollFlags::HUP | PollFlags::NVAL) {
                return Err(io::Error::other(format!(
                    "Discovery eventfd poll: {wake_flags:?}"
                )));
            }
            if wake_flags.contains(PollFlags::IN) {
                self.drain()?;
            }
            let udp_flags = fds[0].revents();
            if udp_flags.intersects(PollFlags::HUP | PollFlags::NVAL) {
                return Err(io::Error::other(format!(
                    "Discovery UDP poll: {udp_flags:?}"
                )));
            }
            if udp_flags.contains(PollFlags::ERR) {
                // The original receive loop treats this transient socket error as a missed
                // datagram, not a fatal discovery failure. Consume SO_ERROR so POLLERR is not
                // permanently readable; still drain any valid queued datagrams normally.
                let _ = udp.take_error().map_err(|error| {
                    io::Error::other(format!("Discovery UDP SO_ERROR: {error}"))
                })?;
            }
            return Ok(udp_flags.intersects(PollFlags::IN | PollFlags::ERR));
        }
    }
}

impl Wake for WakeFd {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        let _ = self.signal();
    }
}

pub(super) fn run(
    shared: &Arc<Shared>,
    daemon: &ServiceDaemon,
    receiver: Receiver<ServiceEvent>,
) -> io::Result<()> {
    let wake = shared
        .changes
        .wake
        .as_ref()
        .expect("startup created discovery readiness");
    let waker = Waker::from(Arc::clone(wake));
    let mut cx = Context::from_waker(&waker);
    let mut receiver = Some(receiver);
    let mut receive = receiver.as_ref().map(|rx| rx.clone().into_recv_async());
    let mut next_punch = Instant::now();
    let mut udp_ready = false;

    while shared.listening.load(Ordering::Acquire) {
        if let Some(error) = wake.failure() {
            return Err(io::Error::other(error.to_owned()));
        }
        if receive.is_none() {
            let mut next_browse = shared.next_browse.lock().unwrap();
            // Refresh holds the same lock while replacing the subscription. An old
            // disconnected receiver therefore cannot be mistaken for daemon failure
            // while a valid replacement is being queued.
            receiver = next_browse.take();
            #[cfg(test)]
            if receiver.is_some() {
                shared
                    .changes
                    .stats
                    .paused_for_fixture
                    .store(false, Ordering::Release);
                shared
                    .changes
                    .stats
                    .replacements
                    .fetch_add(1, Ordering::Relaxed);
            }
            #[cfg(test)]
            let intentional_pause = shared
                .changes
                .stats
                .paused_for_fixture
                .load(Ordering::Acquire);
            #[cfg(not(test))]
            let intentional_pause = false;
            if receiver.is_none() && !intentional_pause && shared.listening.load(Ordering::Acquire)
            {
                // SearchStopped is not evidence of local intent: mdns-sd also emits
                // it in daemon shutdown cleanup. Product never pauses a live browse.
                // Re-subscribe once per actual disconnect (overflow or daemon exit),
                // not on a timer; a dead daemon returns its exact error.
                #[cfg(test)]
                shared
                    .changes
                    .stats
                    .rebrowse_attempts
                    .fetch_add(1, Ordering::Relaxed);
                receiver = Some(daemon.browse(SERVICE).map_err(|error| {
                    io::Error::other(format!("Discovery browse disconnected: {error}"))
                })?);
            }
            drop(next_browse);
            receive = receiver.as_ref().map(|rx| rx.clone().into_recv_async());
        }
        let mut service_ready = false;
        if let Some(future) = receive.as_mut() {
            match Pin::new(future).poll(&mut cx) {
                Poll::Ready(Ok(event)) => {
                    #[cfg(test)]
                    if matches!(&event, ServiceEvent::SearchStopped(_)) {
                        shared
                            .changes
                            .stats
                            .search_stopped
                            .fetch_add(1, Ordering::Relaxed);
                    }
                    shared.handle_service(event);
                    receive = receiver.as_ref().map(|rx| rx.clone().into_recv_async());
                    service_ready = true;
                }
                Poll::Ready(Err(_)) => {
                    // Flume reports disconnected only once its old queue is drained.
                    receive = None;
                    receiver = None;
                    service_ready = true;
                }
                Poll::Pending => {}
            }
        }
        if !shared.listening.load(Ordering::Acquire) {
            break;
        }
        if service_ready || udp_ready {
            // Same one-service-event / MAX_CONTROL_BURST fairness as the original worker.
            shared.receive_datagrams();
            udp_ready = false;
        }
        shared.changes.deliver();
        if !shared.listening.load(Ordering::Acquire) {
            break;
        }
        if Instant::now() >= next_punch {
            shared.punch_discovered();
            next_punch = Instant::now() + PUNCH_INTERVAL;
        }
        if service_ready {
            continue;
        }
        #[cfg(test)]
        shared.changes.stats.waits.fetch_add(1, Ordering::Relaxed);
        udp_ready = wake.wait(&shared.control, next_punch)?;
    }
    Ok(())
}

#[cfg(test)]
#[derive(Default)]
pub(super) struct WorkerStats {
    pub(super) waits: std::sync::atomic::AtomicUsize,
    pub(super) cpu_ns: std::sync::atomic::AtomicU64,
    pub(super) paused_for_fixture: std::sync::atomic::AtomicBool,
    pub(super) search_stopped: std::sync::atomic::AtomicUsize,
    pub(super) rebrowse_attempts: std::sync::atomic::AtomicUsize,
    pub(super) replacements: std::sync::atomic::AtomicUsize,
}

#[cfg(test)]
pub(super) fn cpu_ns() -> u64 {
    let ts = rustix::time::clock_gettime(rustix::time::ClockId::ThreadCPUTime);
    ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{net::Ipv4Addr, time::Duration};

    #[test]
    fn udp_pollerr_is_consumed_and_later_datagrams_are_readable() {
        let wake = WakeFd::new().unwrap();
        let udp = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        udp.set_nonblocking(true).unwrap();
        let target = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let address = target.local_addr().unwrap();
        drop(target);
        udp.connect(address).unwrap();
        udp.send(b"trigger local ICMP port unreachable").unwrap();
        let mut fd = [PollFd::new(&udp, PollFlags::IN)];
        assert_eq!(poll(&mut fd, 1000).unwrap(), 1);
        assert!(fd[0].revents().contains(PollFlags::ERR));
        assert!(wake
            .wait(&udp, Instant::now() + Duration::from_secs(1))
            .unwrap());
        assert!(udp.take_error().unwrap().is_none());
        assert!(!wake.wait(&udp, Instant::now()).unwrap());
        let target = UdpSocket::bind(address).unwrap();
        target.send_to(b"valid", udp.local_addr().unwrap()).unwrap();
        assert!(wake
            .wait(&udp, Instant::now() + Duration::from_secs(1))
            .unwrap());
        let mut bytes = [0; 16];
        assert_eq!(udp.recv(&mut bytes).unwrap(), 5);
        assert_eq!(&bytes[..5], b"valid");
    }

    #[test]
    fn wake_failure_reports_exact_cause_without_waiting_for_punch() {
        let wake = WakeFd::new().unwrap();
        let udp = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        wake.record_failure(&io::Error::other("synthetic descriptor failure"));
        let error = wake
            .wait(&udp, Instant::now() + Duration::from_secs(2))
            .unwrap_err();
        assert_eq!(error.to_string(), "synthetic descriptor failure");
    }
}
