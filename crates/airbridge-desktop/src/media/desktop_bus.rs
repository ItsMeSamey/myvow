//! Per-session MPRIS service on a private packet socket inherited from the daemon.
//! Each player needs a private bus connection because all MPRIS names export the same path.
mod notice;
use dbus::{
    arg::{PropMap, RefArg, Variant},
    blocking::{stdintf::org_freedesktop_dbus::RequestNameReply, Connection},
    channel::{BusType, Channel, Sender},
    Message, MessageType, MethodErr, Path,
};
use dbus_crossroads::{Crossroads, IfaceBuilder};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    io,
    os::{
        fd::{AsFd, AsRawFd},
        unix::net::{UnixDatagram, UnixStream},
    },
    sync::Arc,
    time::{Duration, Instant},
};

const ROOT: &str = "org.mpris.MediaPlayer2";
const PLAYER: &str = "org.mpris.MediaPlayer2.Player";
const PATH: &str = "/org/mpris/MediaPlayer2";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";

#[derive(Deserialize)]
struct State {
    id: u32,
    name: String,
    title: Option<String>,
    artist: Option<String>,
    art: Option<String>,
    playback: String,
    track: String,
    duration_ms: Option<i64>,
    position_ms: Option<i64>,
    can_play: bool,
    can_pause: bool,
    can_next: bool,
    can_previous: bool,
    absolute_seek: bool,
}

fn variant<T: RefArg + 'static>(v: T) -> Variant<Box<dyn RefArg>> {
    Variant(Box::new(v))
}

impl State {
    fn status(&self) -> &str {
        match self.playback.as_str() {
            "Playing" => "Playing",
            "Paused" => "Paused",
            _ => "Stopped",
        }
    }
    fn identity(&self) -> String {
        format!("{} (MyVow)", self.name)
    }
    fn control(&self) -> bool {
        self.can_play || self.can_pause || self.can_next || self.can_previous || self.absolute_seek
    }
    fn metadata(&self) -> PropMap {
        let mut m = PropMap::new();
        m.insert(
            "mpris:trackid".into(),
            variant(Path::new(self.track.clone()).expect("validated track path")),
        );
        if let Some(v) = &self.title {
            m.insert("xesam:title".into(), variant(v.clone()));
        }
        if let Some(v) = &self.artist {
            m.insert("xesam:artist".into(), variant(vec![v.clone()]));
        }
        if let Some(v) = &self.art {
            m.insert("mpris:artUrl".into(), variant(v.clone()));
        }
        if let Some(ms) = self.duration_ms {
            m.insert("mpris:length".into(), variant(ms.saturating_mul(1000)));
        }
        m
    }
    fn changes(&self, old: &State) -> PropMap {
        let mut m = PropMap::new();
        if self.status() != old.status() {
            m.insert("PlaybackStatus".into(), variant(self.status().to_owned()));
        }
        if self.track != old.track
            || self.title != old.title
            || self.artist != old.artist
            || self.art != old.art
            || self.duration_ms != old.duration_ms
        {
            m.insert("Metadata".into(), variant(self.metadata()));
        }
        for (key, current, previous) in [
            ("CanControl", self.control(), old.control()),
            ("CanPlay", self.can_play, old.can_play),
            ("CanPause", self.can_pause, old.can_pause),
            ("CanGoNext", self.can_next, old.can_next),
            ("CanGoPrevious", self.can_previous, old.can_previous),
            ("CanSeek", self.absolute_seek, old.absolute_seek),
        ] {
            if current != previous {
                m.insert(key.into(), variant(current));
            }
        }
        m
    }
}

struct Player {
    state: State,
    when: Instant,
    socket: Arc<UnixDatagram>,
}
fn unsupported(method: &str) -> MethodErr {
    ("org.freedesktop.DBus.Error.NotSupported", method).into()
}

impl Player {
    fn position(&self) -> i64 {
        let p = &self.state;
        let Some(ms) = p.position_ms else { return 0 };
        let elapsed = if p.status() == "Playing" {
            self.when.elapsed().as_micros().min(i64::MAX as u128) as i64
        } else {
            0
        };
        ms.saturating_mul(1000)
            .saturating_add(elapsed)
            .min(p.duration_ms.unwrap_or(i64::MAX).saturating_mul(1000))
    }
    fn send(&self, method: &str, position_ms: Option<i64>) -> Result<(), MethodErr> {
        let data = json!({"id":self.state.id,"action":method,"track":self.state.track,"position_ms":position_ms});
        self.socket
            .send(&serde_json::to_vec(&data).expect("JSON values serialize"))
            .map_err(|e| MethodErr::failed(&e))?;
        Ok(())
    }
    fn action(&self, method: &str) -> Result<(), MethodErr> {
        let s = &self.state;
        let action = match method {
            "PlayPause" if s.status() == "Playing" => "Pause",
            "PlayPause" => "Play",
            other => other,
        };
        let supported = match action {
            "Play" => s.can_play,
            "Pause" => s.can_pause,
            "Next" => s.can_next,
            "Previous" => s.can_previous,
            _ => false,
        };
        if !supported {
            return Err(unsupported(method));
        }
        self.send(action, None)
    }
    fn seek(&self, track: Option<Path<'static>>, pos: i64) -> Result<(), MethodErr> {
        let s = &self.state;
        let end = s
            .duration_ms
            .filter(|_| s.absolute_seek)
            .ok_or_else(|| unsupported("Seek"))?
            .saturating_mul(1000);
        if let Some(track) = track {
            if &*track != s.track || !(0..=end).contains(&pos) {
                return Ok(());
            }
            self.send("SeekTo", Some(pos / 1000))
        } else {
            let next = self.position().saturating_add(pos);
            if next > end && s.can_next {
                self.send("Next", None)
            } else {
                self.send("SeekTo", Some(next.clamp(0, end) / 1000))
            }
        }
    }
}

fn root_interface(b: &mut IfaceBuilder<Player>) {
    b.property("Identity").get(|_, p| Ok(p.state.identity()));
    for prop in ["CanQuit", "CanRaise", "HasTrackList"] {
        b.property(prop).get(|_, _| Ok(false));
    }
    for prop in ["SupportedUriSchemes", "SupportedMimeTypes"] {
        b.property(prop).get(|_, _| Ok(Vec::<String>::new()));
    }
    for method in ["Raise", "Quit"] {
        b.method(method, (), (), move |_, _, (): ()| {
            Err::<(), _>(unsupported(method))
        });
    }
}

fn player_interface(b: &mut IfaceBuilder<Player>) {
    b.property("PlaybackStatus")
        .get(|_, p| Ok(p.state.status().to_owned()));
    b.property("Metadata").get(|_, p| Ok(p.state.metadata()));
    b.property("Position")
        .get(|_, p| Ok(p.position()))
        .emits_changed_false();
    for name in ["Rate", "MinimumRate", "MaximumRate", "Volume"] {
        b.property(name).get(|_, _| Ok(1.0f64));
    }
    b.property("CanPlay").get(|_, p| Ok(p.state.can_play));
    b.property("CanPause").get(|_, p| Ok(p.state.can_pause));
    b.property("CanGoNext").get(|_, p| Ok(p.state.can_next));
    b.property("CanGoPrevious")
        .get(|_, p| Ok(p.state.can_previous));
    b.property("CanSeek").get(|_, p| Ok(p.state.absolute_seek));
    b.property("CanControl").get(|_, p| Ok(p.state.control()));
    for name in ["Play", "Pause", "PlayPause", "Next", "Previous", "Stop"] {
        b.method(name, (), (), move |_, p, (): ()| p.action(name));
    }
    b.method("OpenUri", ("Uri",), (), |_, _, (_,): (String,)| {
        Err::<(), _>(unsupported("OpenUri"))
    });
    b.method("Seek", ("Offset",), (), |_, p, (offset,): (i64,)| {
        p.seek(None, offset)
    });
    b.method(
        "SetPosition",
        ("TrackId", "Position"),
        (),
        |_, p, (track, pos): (Path<'static>, i64)| p.seek(Some(track), pos),
    );
    b.signal::<(i64,), _>("Seeked", ("Position",));
}

struct Endpoint {
    bus: Connection,
    objects: Crossroads,
}

impl Endpoint {
    fn new(state: State, socket: Arc<UnixDatagram>) -> io::Result<Self> {
        let mut channel = Channel::get_private(BusType::Session).map_err(io::Error::other)?;
        channel.set_watch_enabled(true);
        let bus = Connection::from(channel);
        let mut objects = Crossroads::new();
        let root = objects.register(ROOT, root_interface);
        let player = objects.register(PLAYER, player_interface);
        let name = format!("{ROOT}.VOWRemote.p{}.id{}", std::process::id(), state.id);
        objects.insert(
            PATH,
            &[root, player],
            Player {
                state,
                when: Instant::now(),
                socket,
            },
        );
        if bus
            .request_name(name, false, false, true)
            .map_err(io::Error::other)?
            != RequestNameReply::PrimaryOwner
        {
            return Err(io::Error::other("MPRIS name already in use"));
        }
        Ok(Self { bus, objects })
    }
    fn update(&mut self, state: State) {
        let p = self
            .objects
            .data_mut::<Player>(&Path::from(PATH))
            .expect("registered player");
        let changed = state.changes(&p.state);
        let old_pos = p.position();
        if state.name != p.state.name {
            let root = PropMap::from([("Identity".into(), variant(state.identity()))]);
            properties_changed(&self.bus, ROOT, root);
        }
        p.state = state;
        p.when = Instant::now();
        if !changed.is_empty() {
            properties_changed(&self.bus, PLAYER, changed);
        }
        if old_pos.abs_diff(p.position()) > 1_000_000 {
            let msg = Message::new_signal(PATH, PLAYER, "Seeked")
                .unwrap()
                .append1(p.position());
            let _ = self.bus.send(msg);
        }
    }
    fn dispatch(&mut self) -> io::Result<bool> {
        let channel = self.bus.channel();
        channel
            .read_write(Some(Duration::ZERO))
            .map_err(|_| io::ErrorKind::NotConnected)?;
        for _ in 0..32 {
            let Some(msg) = channel.pop_message() else {
                return Ok(false);
            };
            if msg.msg_type() != MessageType::MethodCall {
                continue;
            }
            if msg.interface().as_deref() == Some("org.freedesktop.DBus.Peer") {
                if let Some(reply) = dbus::channel::default_reply(&msg) {
                    let _ = self.bus.send(reply);
                }
            } else {
                let _ = self.objects.handle_message(msg, &self.bus);
            }
        }
        Ok(true)
    }
}

fn properties_changed(bus: &Connection, iface: &str, props: PropMap) {
    let msg = Message::new_signal(PATH, PROPERTIES, "PropertiesChanged")
        .unwrap()
        .append3(iface, props, Vec::<String>::new());
    let _ = bus.send(msg);
}

pub(crate) fn run() -> io::Result<()> {
    // stdin is inherited exclusively from the daemon, not a network listener.
    let socket = Arc::new(UnixDatagram::from(
        io::stdin().as_fd().try_clone_to_owned()?,
    ));
    socket.peer_addr()?;
    socket.set_nonblocking(true)?;
    let (stop, wake) = UnixStream::pair()?;
    signal_hook::low_level::pipe::register(signal_hook::consts::SIGTERM, wake)?;
    let mut endpoints = BTreeMap::<u32, Endpoint>::new();
    let mut notice = notice::Notice::new();
    let mut packet = vec![0; 128 * 1024];
    loop {
        let mut again = false;
        let mut watches = vec![
            libc::pollfd {
                fd: socket.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: stop.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        for endpoint in endpoints.values_mut() {
            again |= endpoint.dispatch()?;
            let watch = endpoint.bus.channel().watch();
            let events = (if watch.read { libc::POLLIN } else { 0 })
                | (if watch.write { libc::POLLOUT } else { 0 });
            watches.push(libc::pollfd {
                fd: watch.fd,
                events,
                revents: 0,
            });
        }
        if unsafe {
            libc::poll(
                watches.as_mut_ptr(),
                watches.len() as _,
                if again { 0 } else { -1 },
            )
        } < 0
        {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        if watches[1].revents != 0 {
            break;
        }
        if watches[0].revents == 0 {
            continue;
        }
        let n = socket.recv(&mut packet)?;
        if n == 0 {
            break;
        }
        let states: Vec<Value> = serde_json::from_slice(&packet[..n])?;
        let typed: Vec<State> = states
            .iter()
            .cloned()
            .map(serde_json::from_value)
            .collect::<Result<_, _>>()?;
        endpoints.retain(|id, _| typed.iter().any(|s| s.id == *id));
        for state in typed {
            if Path::new(state.track.as_str()).is_err() {
                return Err(io::Error::other("invalid track path"));
            }
            match endpoints.entry(state.id) {
                std::collections::btree_map::Entry::Occupied(mut entry) => {
                    entry.get_mut().update(state)
                }
                std::collections::btree_map::Entry::Vacant(entry) => {
                    entry.insert(Endpoint::new(state, socket.clone())?);
                }
            }
        }
        notice.update(&states);
    }
    drop(endpoints);
    drop(notice);
    Ok(())
}
