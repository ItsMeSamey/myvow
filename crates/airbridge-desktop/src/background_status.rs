//! StatusNotifierItem for live native audio routes, not the idle discovery
//! listener or installed user service. A private session-bus connection exists
//! only while a route runs; its unique owner disappearing retires the item.
use crate::wake::Wake;
use dbus::{
    blocking::Connection,
    channel::{BusType, Channel, Sender},
    Message, MessageType, MethodErr, Path,
};
use dbus_crossroads::{Crossroads, IfaceBuilder};
use std::{
    io::{self, Read},
    os::{fd::AsRawFd, unix::net::UnixStream},
    sync::{
        atomic::{AtomicU8, Ordering},
        Arc,
    },
    thread::{self, JoinHandle},
    time::Duration,
};

const WATCHER: &str = "org.kde.StatusNotifierWatcher";
const WATCHER_PATH: &str = "/StatusNotifierWatcher";
const ITEM: &str = "org.kde.StatusNotifierItem";
const PATH: &str = "/StatusNotifierItem";
const OWNER_RULE: &str = "type='signal',sender='org.freedesktop.DBus',interface='org.freedesktop.DBus',member='NameOwnerChanged',arg0='org.kde.StatusNotifierWatcher'";

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[repr(u8)]
pub(crate) enum Activity {
    #[default]
    Idle,
    Capture,
    Playback,
    Duplex,
}
impl Activity {
    pub(crate) fn from_routes(capture: bool, playback: bool) -> Self {
        match (capture, playback) {
            (false, false) => Self::Idle,
            (true, false) => Self::Capture,
            (false, true) => Self::Playback,
            (true, true) => Self::Duplex,
        }
    }
    fn load(value: &AtomicU8) -> Self {
        match value.load(Ordering::Acquire) {
            1 => Self::Capture,
            2 => Self::Playback,
            3 => Self::Duplex,
            _ => Self::Idle,
        }
    }
    fn title(self) -> &'static str {
        match self {
            Self::Idle => "MyVow",
            Self::Capture => "MyVow — Audio capture active",
            Self::Playback => "MyVow — Audio playback active",
            Self::Duplex => "MyVow — Capture and playback active",
        }
    }
}

struct Running {
    desired: Arc<AtomicU8>,
    wake: Wake,
    thread: JoinHandle<io::Result<()>>,
}
impl Running {
    fn set(&self, activity: Activity) {
        if self.desired.swap(activity as u8, Ordering::AcqRel) != activity as u8 {
            self.wake.notify();
        }
    }
}

#[derive(Default)]
pub(crate) struct Presenter {
    worker: Option<Running>,
    unavailable: bool,
}
impl Presenter {
    // Called by the existing daemon event loop. The idle path allocates
    // nothing; an unreachable bus does not cause a retry every engine tick.
    pub(crate) fn update(&mut self, activity: Activity) {
        if self.worker.as_ref().is_some_and(|w| w.thread.is_finished()) {
            let worker = self.worker.take().expect("checked worker");
            self.unavailable = !matches!(worker.thread.join(), Ok(Ok(())));
        }
        if activity == Activity::Idle {
            self.unavailable = false;
        }
        if let Some(worker) = &self.worker {
            worker.set(activity);
            return;
        }
        if activity == Activity::Idle || self.unavailable {
            return;
        }
        let result = (|| {
            let (wake, input) = Wake::pair()?;
            let desired = Arc::new(AtomicU8::new(activity as u8));
            let task = Arc::clone(&desired);
            let thread = thread::Builder::new()
                .name("vow-background-status".into())
                .spawn(move || run(task, input))?;
            Ok::<_, io::Error>(Running {
                desired,
                wake,
                thread,
            })
        })();
        match result {
            Ok(worker) => self.worker = Some(worker),
            Err(_) => self.unavailable = true,
        }
    }
}
impl Drop for Presenter {
    fn drop(&mut self) {
        if let Some(worker) = &self.worker {
            worker.set(Activity::Idle);
        }
        // Never make audio-daemon shutdown wait on a broken session bus.
        // Process exit closes the private connection in all cases.
    }
}

struct Item {
    activity: Activity,
    desired: Arc<AtomicU8>,
}
type Pixmaps = Vec<(i32, i32, Vec<u8>)>;

fn item_interface(b: &mut IfaceBuilder<Item>) {
    b.property("Category")
        .get(|_, _| Ok("ApplicationStatus".to_owned()));
    b.property("Id").get(|_, _| Ok("myvow".to_owned()));
    b.property("Title")
        .get(|_, item| Ok(item.activity.title().to_owned()));
    b.property("Status").get(|_, _| Ok("Active".to_owned()));
    b.property("WindowId").get(|_, _| Ok(0u32));
    b.property("IconName").get(|_, _| Ok("myvow".to_owned()));
    for name in [
        "OverlayIconName",
        "AttentionIconName",
        "AttentionMovieName",
        "IconThemePath",
    ] {
        b.property(name).get(|_, _| Ok(String::new()));
    }
    for name in ["IconPixmap", "OverlayIconPixmap", "AttentionIconPixmap"] {
        b.property(name).get(|_, _| Ok(Pixmaps::new()));
    }
    b.property("ToolTip").get(|_, item| {
        Ok((
            "myvow".to_owned(),
            Pixmaps::new(),
            item.activity.title().to_owned(),
            String::new(),
        ))
    });
    b.property("ItemIsMenu").get(|_, _| Ok(false));
    b.property("Menu")
        .get(|_, _| Ok(Path::from("/NO_DBUSMENU")));
    b.signal::<(), _>("NewTitle", ());
    b.signal::<(), _>("NewToolTip", ());
    b.method(
        "Activate",
        ("x", "y"),
        (),
        |ctx, item, (_, _): (i32, i32)| {
            if Activity::load(&item.desired) == Activity::Idle {
                return Err(MethodErr::failed("Audio route is no longer active"));
            }
            // Only explicit tray activation asks the existing systemd user
            // manager to start the GUI unit. Send asynchronously on this bus:
            // no extra systemctl process, no blocking on activation, no restart
            // or enable/disable of the service.
            let mut start = Message::new_method_call(
                "org.freedesktop.systemd1",
                "/org/freedesktop/systemd1",
                "org.freedesktop.systemd1.Manager",
                "StartUnit",
            )
            .map_err(|e| MethodErr::failed(&e))?;
            start.set_no_reply(true);
            ctx.push_msg(start.append2("myvow-window.service", "fail"));
            Ok(())
        },
    );
    for name in ["SecondaryActivate", "ContextMenu"] {
        b.method(name, ("x", "y"), (), |_, _, (_, _): (i32, i32)| Ok(()));
    }
    b.method(
        "Scroll",
        ("delta", "orientation"),
        (),
        |_, _, (_, _): (i32, String)| Ok(()),
    );
}

fn register(bus: &Connection, owner: &str) {
    if owner.is_empty() || !owner.starts_with(':') {
        return;
    }
    // A unique owner cannot auto-activate a missing watcher. As registration
    // has no returned data, send it without waiting for a reply: a host can
    // immediately query item properties on this same connection.
    if let Ok(mut msg) =
        Message::new_method_call(owner, WATCHER_PATH, WATCHER, "RegisterStatusNotifierItem")
    {
        msg.set_no_reply(true);
        let _ = bus.send(msg.append1(PATH));
    }
}

fn run(desired: Arc<AtomicU8>, mut input: UnixStream) -> io::Result<()> {
    let mut current = Activity::load(&desired);
    if current == Activity::Idle {
        return Ok(());
    }
    let mut channel = Channel::get_private(BusType::Session).map_err(io::Error::other)?;
    channel.set_watch_enabled(true);
    let bus = Connection::from(channel);
    let mut objects = Crossroads::new();
    let iface = objects.register(ITEM, item_interface);
    objects.insert(
        PATH,
        &[iface],
        Item {
            activity: current,
            desired: Arc::clone(&desired),
        },
    );
    let dbus = bus.with_proxy(
        "org.freedesktop.DBus",
        "/org/freedesktop/DBus",
        Duration::from_millis(500),
    );
    let _: () = dbus
        .method_call("org.freedesktop.DBus", "AddMatch", (OWNER_RULE,))
        .map_err(io::Error::other)?;
    let initial: Result<(String,), _> =
        dbus.method_call("org.freedesktop.DBus", "GetNameOwner", (WATCHER,));
    if let Ok((owner,)) = initial {
        register(&bus, &owner);
    }

    loop {
        let next = Activity::load(&desired);
        if next == Activity::Idle {
            return Ok(());
        }
        if next != current {
            current = next;
            if let Some(item) = objects.data_mut::<Item>(&Path::from(PATH)) {
                item.activity = current;
            }
            for signal in ["NewTitle", "NewToolTip"] {
                if let Ok(msg) = Message::new_signal(PATH, ITEM, signal) {
                    let _ = bus.send(msg);
                }
            }
        }
        let channel = bus.channel();
        channel
            .read_write(Some(Duration::ZERO))
            .map_err(|_| io::ErrorKind::NotConnected)?;
        let mut again = true;
        for _ in 0..32 {
            let Some(msg) = channel.pop_message() else {
                again = false;
                break;
            };
            if msg.msg_type() == MessageType::Signal
                && msg.sender().as_deref() == Some("org.freedesktop.DBus")
                && msg.interface().as_deref() == Some("org.freedesktop.DBus")
                && msg.member().as_deref() == Some("NameOwnerChanged")
            {
                if let Ok((name, _, owner)) = msg.read3::<String, String, String>() {
                    if name == WATCHER {
                        register(&bus, &owner);
                    }
                }
            } else if msg.msg_type() == MessageType::MethodCall {
                if msg.interface().as_deref() == Some("org.freedesktop.DBus.Peer") {
                    if let Some(reply) = dbus::channel::default_reply(&msg) {
                        let _ = bus.send(reply);
                    }
                } else {
                    let _ = objects.handle_message(msg, &bus);
                }
            }
        }
        let watch = channel.watch();
        let mut descriptors = [
            libc::pollfd {
                fd: input.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: watch.fd,
                events: (if watch.read { libc::POLLIN } else { 0 })
                    | (if watch.write { libc::POLLOUT } else { 0 }),
                revents: 0,
            },
        ];
        if unsafe { libc::poll(descriptors.as_mut_ptr(), 2, if again { 0 } else { -1 }) } < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        if descriptors[0].revents != 0 {
            match input.read(&mut [0u8; 128]) {
                Ok(0) => return Ok(()),
                Ok(_) => (),
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                    ) =>
                {
                    ()
                }
                Err(e) => return Err(e),
            }
        }
        if descriptors[1].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
            return Err(io::ErrorKind::NotConnected.into());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn activity_is_only_running_audio_routes_and_titles_are_generic() {
        assert_eq!(Activity::from_routes(false, false), Activity::Idle);
        assert_eq!(
            Activity::from_routes(true, false).title(),
            "MyVow — Audio capture active"
        );
        assert_eq!(
            Activity::from_routes(false, true).title(),
            "MyVow — Audio playback active"
        );
        assert_eq!(
            Activity::from_routes(true, true).title(),
            "MyVow — Capture and playback active"
        );
        let mut presenter = Presenter::default();
        presenter.update(Activity::Idle);
        assert!(presenter.worker.is_none());
    }

    // Run explicitly on a project-private synthetic bus. Never acquire the
    // real desktop's watcher name or invoke Activate from this fixture.
    #[test]
    #[ignore = "requires MYVOW_SNI_TEST_DIR and a private dbus-daemon socket"]
    fn private_bus_registration_changes_and_retires() {
        use dbus::blocking::stdintf::org_freedesktop_dbus::{Properties, RequestNameReply};
        use std::{path::PathBuf, time::Instant};

        let scratch =
            PathBuf::from(std::env::var_os("MYVOW_SNI_TEST_DIR").expect("private test dir"));
        let scratch = scratch.canonicalize().expect("private test dir");
        assert!(scratch
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("myvow-sni-test-"));
        assert_eq!(
            scratch
                .parent()
                .and_then(|p| p.file_name())
                .and_then(|p| p.to_str()),
            Some(".tmp")
        );
        let address = std::env::var("DBUS_SESSION_BUS_ADDRESS").expect("private bus");
        assert_eq!(
            address.split(',').next(),
            Some(format!("unix:path={}/bus", scratch.display()).as_str())
        );

        fn watcher() -> (Connection, Crossroads) {
            let bus = Connection::new_session().expect("private bus");
            assert_eq!(
                bus.request_name(WATCHER, false, false, true).unwrap(),
                RequestNameReply::PrimaryOwner
            );
            let mut cr = Crossroads::new();
            let iface = cr.register(WATCHER, |b: &mut IfaceBuilder<Option<String>>| {
                b.method(
                    "RegisterStatusNotifierItem",
                    ("service",),
                    (),
                    |ctx, owner, (service,): (String,)| {
                        if service != PATH {
                            return Err(MethodErr::invalid_arg(&service));
                        }
                        *owner = ctx.message().sender().map(|s| s.to_string());
                        Ok(())
                    },
                );
            });
            cr.insert(WATCHER_PATH, &[iface], None::<String>);
            (bus, cr)
        }
        fn registration(bus: &Connection, cr: &mut Crossroads) -> String {
            let end = Instant::now() + Duration::from_secs(3);
            loop {
                if let Some(owner) = cr
                    .data_mut::<Option<String>>(&Path::from(WATCHER_PATH))
                    .and_then(|o| o.clone())
                {
                    return owner;
                }
                assert!(Instant::now() < end, "watcher registration deadline");
                if let Some(msg) = bus
                    .channel()
                    .blocking_pop_message(Duration::from_millis(25))
                    .unwrap()
                {
                    if msg.msg_type() == MessageType::MethodCall {
                        let _ = cr.handle_message(msg, bus);
                    }
                }
            }
        }
        let (first, mut first_objects) = watcher();
        let mut presenter = Presenter::default();
        presenter.update(Activity::Idle);
        assert!(presenter.worker.is_none());
        presenter.update(Activity::Capture);
        let owner = registration(&first, &mut first_objects);
        let proxy = first.with_proxy(owner.as_str(), PATH, Duration::from_millis(500));
        let status: String = proxy.get(ITEM, "Status").unwrap();
        let title: String = proxy.get(ITEM, "Title").unwrap();
        assert_eq!(status, "Active");
        assert_eq!(title, Activity::Capture.title());

        presenter.update(Activity::Duplex);
        let end = Instant::now() + Duration::from_secs(3);
        loop {
            let title: String = proxy.get(ITEM, "Title").unwrap();
            if title == Activity::Duplex.title() {
                break;
            }
            assert!(Instant::now() < end, "title update deadline");
            thread::sleep(Duration::from_millis(10));
        }
        first.release_name(WATCHER).unwrap();
        let (second, mut second_objects) = watcher();
        assert_eq!(
            registration(&second, &mut second_objects),
            owner,
            "same live item must re-register after watcher replacement"
        );
        presenter.update(Activity::Idle);
        let dbus = second.with_proxy(
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            Duration::from_millis(500),
        );
        let end = Instant::now() + Duration::from_secs(3);
        loop {
            let (exists,): (bool,) = dbus
                .method_call("org.freedesktop.DBus", "NameHasOwner", (owner.as_str(),))
                .unwrap();
            if !exists {
                break;
            }
            assert!(Instant::now() < end, "idle item retirement deadline");
            thread::sleep(Duration::from_millis(10));
        }
        println!(
            "VOW_SNI active route, title change, watcher replacement and idle retirement PASS"
        );
    }
}
