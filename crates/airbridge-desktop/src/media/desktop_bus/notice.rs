//! One quiet freedesktop notification for an actually rendered source.
use super::variant;
use dbus::{
    arg::PropMap,
    blocking::Connection,
    channel::{BusType, Channel},
    Message, MessageType,
};
use serde_json::Value;
use std::{
    io::{self, Read, Write},
    net::Shutdown,
    os::{fd::AsRawFd, unix::net::UnixStream},
    sync::{mpsc, Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

const SERVICE: &str = "org.freedesktop.Notifications";
const PATH: &str = "/org/freedesktop/Notifications";
const DRIVER: &str = "org.freedesktop.DBus";
const TIMEOUT: Duration = Duration::from_millis(750);

#[derive(Clone, PartialEq)]
struct Source {
    peer: String,
    track: Option<(u64, String)>,
}
#[derive(Clone, PartialEq)]
struct Content {
    source: Source,
    title: String,
    body: String,
    art: Option<String>,
}

fn content(states: &[Value]) -> Option<Content> {
    let playing = states.iter().filter(|p| {
        p["playback"] == "Playing" && p["audio_peer"].as_str().is_some_and(|s| !s.is_empty())
    });
    let peer = playing.clone().next()?["audio_peer"].as_str()?;
    let mut named = playing.filter(|p| p["track"] != "/org/mpris/MediaPlayer2/track/audio");
    let player = named.next();
    let mut result = Content {
        source: Source {
            peer: peer.into(),
            track: None,
        },
        title: format!("Audio from {peer}"),
        body: String::new(),
        art: None,
    };
    if let (Some(p), None) = (player, named.next()) {
        result.source.track = Some((p["id"].as_u64()?, p["track"].as_str()?.into()));
        if let Some(title) = [p["title"].as_str(), p["name"].as_str()]
            .into_iter()
            .flatten()
            .find(|s| !s.is_empty())
        {
            result.title = title.into();
        }
        let mut details = Vec::new();
        for value in [p["artist"].as_str(), p["name"].as_str(), Some(peer)]
            .into_iter()
            .flatten()
        {
            if !value.is_empty() && value != result.title && !details.contains(&value) {
                details.push(value);
            }
        }
        result.body = details.join(" · ");
        result.art = p["art"].as_str().map(str::to_owned);
    }
    Some(result)
}

pub(super) struct Notice {
    worker: Option<Worker>,
    next_start: Option<Instant>,
}
impl Notice {
    pub(super) fn new() -> Self {
        Self {
            worker: None,
            next_start: None,
        }
    }
    pub(super) fn update(&mut self, states: &[Value]) {
        let next = content(states);
        if self.worker.as_ref().is_some_and(|worker| {
            !matches!(worker.finished.try_recv(), Err(mpsc::TryRecvError::Empty))
        }) {
            self.worker = None;
        }
        let now = Instant::now();
        if self.worker.is_none() && next.is_some() && self.next_start.is_none_or(|at| now >= at) {
            self.next_start = Some(now + Duration::from_secs(2));
            self.worker = Worker::start().ok();
        }
        if let Some(worker) = &mut self.worker {
            let mut desired = worker.latest.lock().unwrap();
            if *desired != next {
                *desired = next;
                // A full nonblocking socket already contains a wake for this snapshot.
                let _ = worker.wake.write(&[1]);
            }
        }
    }
}

// The notification server can stall or be restarted independently of the MPRIS
// service. Its worker sees the latest snapshot and sleeps on the bus and wake fds.
struct Worker {
    latest: Arc<Mutex<Option<Content>>>,
    wake: UnixStream,
    finished: mpsc::Receiver<()>,
}
impl Worker {
    fn start() -> io::Result<Self> {
        let (wake, input) = UnixStream::pair()?;
        wake.set_nonblocking(true)?;
        input.set_nonblocking(true)?;
        let latest = Arc::new(Mutex::new(None));
        let observed = latest.clone();
        let (done, finished) = mpsc::channel();
        thread::Builder::new()
            .name("vow-notification".into())
            .spawn(move || {
                let _ = run(input, observed);
                let _ = done.send(());
            })?;
        Ok(Self {
            latest,
            wake,
            finished,
        })
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.wake.shutdown(Shutdown::Write);
        let _ = self.finished.recv_timeout(Duration::from_millis(1550));
    }
}

#[derive(Default)]
struct Display {
    owner: String,
    markup: Option<bool>,
    sent: Option<Content>,
    retry: Option<(Instant, Duration)>,
    dismissed: Option<Source>,
    id: u32,
}
impl Display {
    fn owner_changed(&mut self, owner: &str) {
        if self.owner != owner {
            self.owner = owner.to_owned();
            self.markup = None;
            self.sent = None;
            self.retry = None;
            self.id = 0;
        }
    }
    fn signal(&mut self, message: &Message) {
        if message.msg_type() != MessageType::Signal {
            return;
        }
        let sender = message.sender();
        let interface = message.interface();
        let member = message.member();
        if sender.as_deref() == Some(DRIVER)
            && interface.as_deref() == Some(DRIVER)
            && member.as_deref() == Some("NameOwnerChanged")
        {
            if let Ok((SERVICE, _, owner)) = message.read3::<&str, &str, &str>() {
                self.owner_changed(owner);
            }
        } else if sender.as_deref() == Some(self.owner.as_str())
            && interface.as_deref() == Some(SERVICE)
            && member.as_deref() == Some("NotificationClosed")
            && message.path().as_deref() == Some(PATH)
        {
            if let Ok((id, reason)) = message.read2::<u32, u32>() {
                if id == self.id && id != 0 {
                    self.id = 0;
                    if matches!(reason, 1 | 2) {
                        self.dismissed = self.sent.as_ref().map(|c| c.source.clone());
                    }
                }
            }
        }
    }

    // After each blocking call, dispatch queued signals before reading any newer
    // snapshot. NotificationClosed may arrive before Notify returns its assigned ID.
    fn sync(&mut self, bus: &Connection, desired: Option<Content>) -> bool {
        if self.dismissed.as_ref() != desired.as_ref().map(|c| &c.source) {
            self.dismissed = None;
        }
        let desired = desired.filter(|c| self.dismissed.as_ref() != Some(&c.source));
        if self.owner.is_empty() || desired == self.sent {
            self.retry = None;
            return false;
        }
        if desired.is_some() && self.retry.is_some_and(|(at, _)| Instant::now() < at) {
            return false;
        }
        let proxy = bus.with_proxy(self.owner.as_str(), PATH, TIMEOUT);
        if desired.is_some() && self.markup.is_none() {
            let result: Result<(Vec<String>,), _> =
                proxy.method_call(SERVICE, "GetCapabilities", ());
            self.markup =
                Some(result.map_or(true, |(caps,)| caps.iter().any(|c| c == "body-markup")));
            return true;
        }
        if let Some(c) = &desired {
            let mut hints = PropMap::from([
                ("urgency".to_owned(), variant(0u8)),
                ("suppress-sound".to_owned(), variant(true)),
            ]);
            if let Some(art) = &c.art {
                hints.insert("image-path".into(), variant(art.clone()));
            }
            let body = if self.markup == Some(true) {
                c.body
                    .replace('&', "&amp;")
                    .replace('<', "&lt;")
                    .replace('>', "&gt;")
                    .replace('"', "&quot;")
                    .replace('\'', "&apos;")
            } else {
                c.body.clone()
            };
            let args = (
                "MyVow",
                self.id,
                "audio-headphones",
                c.title.as_str(),
                body,
                Vec::<String>::new(),
                hints,
                -1i32,
            );
            // libdbus's infinite timeout preserves the ID of a slow initial
            // notification. Repeating an unacknowledged Notify(0) could show two.
            // Only this worker waits. Helper shutdown has its own deadline.
            let timeout = if self.id == 0 {
                Duration::from_millis(i32::MAX as u64)
            } else {
                TIMEOUT
            };
            let notify = bus.with_proxy(self.owner.as_str(), PATH, timeout);
            match notify.method_call::<(u32,), _, _, _>(SERVICE, "Notify", args) {
                Ok((id,)) if id != 0 => self.id = id,
                _ => {
                    let delay = self.retry.map_or(Duration::from_millis(300), |(_, prior)| {
                        (prior * 2).min(Duration::from_secs(8))
                    });
                    self.retry = Some((Instant::now() + delay, delay));
                    return true;
                }
            }
        } else if self.id != 0 {
            let id = std::mem::take(&mut self.id);
            let _: Result<(), _> = proxy.method_call(SERVICE, "CloseNotification", (id,));
        }
        self.sent = desired;
        self.retry = None;
        true
    }
}

fn run(mut input: UnixStream, latest: Arc<Mutex<Option<Content>>>) -> io::Result<()> {
    let mut channel = Channel::get_private(BusType::Session).map_err(io::Error::other)?;
    channel.set_watch_enabled(true);
    let bus = Connection::from(channel);
    let driver = bus.with_proxy(DRIVER, "/org/freedesktop/DBus", TIMEOUT);
    driver.method_call::<(), _, _, _>(DRIVER, "AddMatch", ("type='signal',sender='org.freedesktop.DBus',interface='org.freedesktop.DBus',member='NameOwnerChanged',arg0='org.freedesktop.Notifications'",)).map_err(io::Error::other)?;
    driver.method_call::<(), _, _, _>(DRIVER, "AddMatch", ("type='signal',sender='org.freedesktop.Notifications',interface='org.freedesktop.Notifications',member='NotificationClosed',path='/org/freedesktop/Notifications'",)).map_err(io::Error::other)?;
    let mut display = Display::default();
    let _: Result<(u32,), _> = driver.method_call(DRIVER, "StartServiceByName", (SERVICE, 0u32));
    if let Ok((owner,)) =
        driver.method_call::<(String,), _, _, _>(DRIVER, "GetNameOwner", (SERVICE,))
    {
        display.owner_changed(&owner);
    }

    loop {
        let finished = loop {
            match input.read(&mut [0; 128]) {
                Ok(0) => break true,
                Ok(_) => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break false,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        };
        let channel = bus.channel();
        channel
            .read_write(Some(Duration::ZERO))
            .map_err(|()| io::Error::other("notification bus closed"))?;
        while let Some(message) = channel.pop_message() {
            display.signal(&message);
        }
        let desired = if finished {
            None
        } else {
            latest.lock().unwrap().clone()
        };
        if display.sync(&bus, desired) {
            continue;
        }
        if finished {
            return Ok(());
        }
        let watch = channel.watch();
        let events = (if watch.read { libc::POLLIN } else { 0 })
            | (if watch.write { libc::POLLOUT } else { 0 });
        let mut fds = [
            libc::pollfd {
                fd: input.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: watch.fd,
                events,
                revents: 0,
            },
        ];
        let timeout_ms = display.retry.map_or(-1, |(at, _)| {
            at.saturating_duration_since(Instant::now())
                .as_millis()
                .max(1) as i32
        });
        // Both descriptors stay owned by this worker throughout the poll.
        if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, timeout_ms) } < 0 {
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::Interrupted {
                return Err(e);
            }
        }
    }
}
