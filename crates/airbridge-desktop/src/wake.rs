use std::{
    io::{self, Write},
    os::unix::net::UnixStream,
    sync::Arc,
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
        let _ = (&*self.0).write(&[1]);
    }
}
