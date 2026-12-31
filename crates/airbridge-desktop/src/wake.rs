use std::{
    io::{self, Write},
    os::unix::net::UnixStream,
    sync::{Arc, atomic::{AtomicBool, Ordering}},
};

/// An advisory wake for a thread polling a Unix descriptor. The recipient
/// rechecks its authoritative state after reading the notification.
#[derive(Clone)]
pub(crate) struct Wake(Arc<UnixStream>);

impl Wake {
    pub(crate) fn pair() -> io::Result<(Self, UnixStream)> {
        let (sender, receiver) = UnixStream::pair()?;
        sender.set_nonblocking(true)?;
        receiver.set_nonblocking(true)?;
        Ok((Self(Arc::new(sender)), receiver))
    }

    pub(crate) fn notify(&self) {
        // A full socket already holds a wake. Closing the listener retires it.
        loop {
            match (&*self.0).write(&[1]) {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                _ => break,
            }
        }
    }
}

/// The flag preserves the existing stop check during engine/IPC work; a
/// dedicated unread socket makes an otherwise indefinite poll interruptible
/// even if the process signal was delivered to a different worker thread.
pub(crate) struct ShutdownWake {
    stopping: Arc<AtomicBool>,
    pub(crate) input: UnixStream,
    registrations: Vec<signal_hook::SigId>,
}

impl ShutdownWake {
    pub(crate) fn new(signals: &[libc::c_int]) -> io::Result<Self> {
        let (sender, input) = UnixStream::pair()?;
        sender.set_nonblocking(true)?;
        input.set_nonblocking(true)?;
        let mut shutdown = Self {
            stopping: Arc::new(AtomicBool::new(false)),
            input,
            registrations: Vec::with_capacity(signals.len() * 2),
        };
        for &signal in signals {
            shutdown.registrations.push(signal_hook::flag::register(
                signal, Arc::clone(&shutdown.stopping),
            )?);
            shutdown.registrations.push(signal_hook::low_level::pipe::register(
                signal, sender.try_clone()?,
            )?);
        }
        // The registered signal handlers own sender clones. Never consume
        // shutdown bytes: readiness itself remains authoritative, even if
        // the flag handler and socket handler were observed out of order.
        Ok(shutdown)
    }

    pub(crate) fn stopping(&self) -> bool {
        self.stopping.load(Ordering::Acquire)
    }
}

impl Drop for ShutdownWake {
    fn drop(&mut self) {
        for id in self.registrations.drain(..) {
            signal_hook::low_level::unregister(id);
        }
    }
}
