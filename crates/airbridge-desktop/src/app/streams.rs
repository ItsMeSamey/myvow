//! Per-sink-input mixer. The PulseAudio connection and durable writes stay on
//! one worker, isolated from the transport, MPRIS and the daemon control loop.
use super::{read_audio_setting, write_audio_setting};
use crate::{audio::Pulse, wake::Wake};
use airbridge_core::Stream;
use libpulse_binding::{
    callbacks::ListResult,
    context::{introspect::SinkInputInfo, subscribe::Operation as DeviceEvent},
    volume::{ChannelVolumes, Volume},
};
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet},
    io::{self, Read},
    os::{fd::AsRawFd, unix::net::UnixStream},
    path::PathBuf,
    rc::Rc,
    sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError, TrySendError},
    thread,
    time::{Duration, Instant},
};

// Test-only instrumentation of actual monitor requests, independent of
// observer-side introspection in the isolated live fixture.
#[cfg(test)]
static INVENTORY_LISTS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

const RECONNECT: Duration = Duration::from_millis(450);
const TIMEOUT: Duration = Duration::from_secs(2);

pub(super) struct Mixer {
    edits: SyncSender<(u32, u16)>,
    updates: Receiver<Vec<Stream>>,
    wake: Wake,
}

#[derive(Default)]
struct MixerEvents {
    dirty: Cell<bool>,
    retired: RefCell<BTreeSet<u32>>,
}

impl MixerEvents {
    fn observe(&self, event: Option<DeviceEvent>, index: u32) {
        self.dirty.set(true);
        if event != Some(DeviceEvent::Changed) {
            self.retired.borrow_mut().insert(index);
        }
    }

    fn take(&self, registry: &mut Registry) -> bool {
        for index in self.retired.take() {
            registry.active.remove(&index);
        }
        self.dirty.replace(false)
    }
}

fn drain_wake(wake: &mut UnixStream) -> bool {
    let mut bytes = [0; 128];
    loop {
        match wake.read(&mut bytes) {
            Ok(0) => return false,
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return true,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return false,
        }
    }
}

fn publish_inventory(
    publish: &SyncSender<Vec<Stream>>,
    current: &[Stream],
    last: &mut Vec<Stream>,
    notify: Option<&Wake>,
) -> bool {
    if current == last.as_slice() {
        return true;
    }
    match publish.try_send(current.to_vec()) {
        Ok(()) => {
            *last = current.to_vec();
            if let Some(wake) = notify { wake.notify(); }
            true
        }
        Err(TrySendError::Full(_)) => true,
        Err(TrySendError::Disconnected(_)) => false,
    }
}

fn monitor(
    pulse: &mut Pulse,
    registry: &mut Registry,
    requests: &Receiver<(u32, u16)>,
    publish: &SyncSender<Vec<Stream>>,
    last: &mut Vec<Stream>,
    wake: &Rc<RefCell<UnixStream>>,
    pending: &mut BTreeMap<u32, u16>,
    notify: Option<&Wake>,
) -> io::Result<()> {
    let events = Rc::new(MixerEvents::default());
    let callback = Rc::clone(&events);
    let closed = Rc::new(Cell::new(false));
    let closed_callback = Rc::clone(&closed);
    let receiver = Rc::clone(wake);
    let fd = wake.borrow().as_raw_fd();
    let _wake_event = pulse.watch_mixer_wake(fd, move || {
        if !drain_wake(&mut receiver.borrow_mut()) {
            closed_callback.set(true);
        }
    })?;
    pulse.watch_mixer_inputs(move |event, index| callback.observe(event, index))?;
    // Subscribe before the first snapshot: events during the list are retained.
    events.dirty.set(true);
    let mut current = Vec::new();
    loop {
        if closed.get() {
            return Ok(());
        }
        for _ in 0..128 {
            match requests.try_recv() {
                Ok((id, value)) => { pending.insert(id, value); }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return Ok(()),
            }
        }
        if events.take(registry) || !pending.is_empty() {
            #[cfg(test)]
            INVENTORY_LISTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let inputs = list(pulse)?;
            // An index may have been reused while the asynchronous list was
            // in flight. Reconcile it before an old UI edit can target it.
            if !events.retired.borrow().is_empty() {
                continue;
            }
            current = registry.refresh(inputs, pending, |index, channels| {
                // A retirement during an earlier server operation invalidates
                // the remainder of this snapshot.
                if events.retired.borrow().contains(&index) {
                    return false;
                }
                set_volume(pulse, index, channels)
            });
            pending.clear();
            // Never publish a just-retired stream as current while another
            // asynchronous server volume operation was being dispatched.
            if !events.retired.borrow().is_empty() {
                continue;
            }
            if !publish_inventory(publish, &current, last, notify) {
                return Ok(());
            }
            continue;
        }
        if !publish_inventory(publish, &current, last, notify) {
            return Ok(());
        }
        // No ready-state timer: Pulse events, edits, queue consumption and
        // reader retirement wake this exact same native event loop.
        pulse.wait_mixer_event()?;
    }
}

impl Mixer {
    pub(super) fn start(directory: Option<PathBuf>, notify: Option<Wake>) -> io::Result<Self> {
        let (edits, requests) = mpsc::sync_channel(128);
        let (publish, updates) = mpsc::sync_channel(2);
        let (wake, receiver) = Wake::pair()?;
        thread::Builder::new()
            .name("myvow-mixer".into())
            .spawn(move || {
                let mut registry = Registry::load(directory);
                let receiver = Rc::new(RefCell::new(receiver));
                let mut pending = BTreeMap::new();
                let mut last = Vec::new();
                loop {
                    let result = Pulse::connect(&|| false).and_then(|mut pulse| {
                        monitor(&mut pulse, &mut registry, &requests, &publish,
                            &mut last, &receiver, &mut pending, notify.as_ref())
                    });
                    if result.is_ok() {
                        break;
                    }
                    registry.active.clear();
                    pending.clear();
                    if !publish_inventory(&publish, &[], &mut last, notify.as_ref()) {
                        break;
                    }
                    // Only an unavailable server has a retry timer.
                    match requests.recv_timeout(RECONNECT) {
                        Ok((id, value)) => { pending.insert(id, value); }
                        Err(RecvTimeoutError::Timeout) => {}
                        Err(RecvTimeoutError::Disconnected) => break,
                    }
                }
            })?;
        Ok(Self { edits, updates, wake })
    }

    #[cfg(test)]
    pub(super) fn test_inventory(notify: Wake) -> (Self, impl FnMut(Vec<Stream>)) {
        let (edits, _requests) = mpsc::sync_channel(128);
        let (publish, updates) = mpsc::sync_channel(2);
        let (wake, receiver) = Wake::pair().unwrap();
        let mut last = Vec::new();
        (Self { edits, updates, wake }, move |rows| {
            // Hold the receiver for the same lifetime as the synthetic publisher.
            let _ = &receiver;
            assert!(publish_inventory(&publish, &rows, &mut last, Some(&notify)));
        })
    }

    pub(super) fn latest(&self) -> Option<Vec<Stream>> {
        let latest = self.updates.try_iter().last();
        if latest.is_some() {
            self.wake.notify();
        }
        latest
    }

    pub(super) fn set(&self, streams: &[Stream], id: u32, value: u16) -> io::Result<()> {
        if value > 150 || !streams.iter().any(|s| s.id == id && s.volume.is_some()) {
            return Err(io::Error::other("This stream volume is unavailable."));
        }
        self.edits.try_send((id, value))
            .map_err(|_| io::Error::other("Mixer busy. Try again."))?;
        self.wake.notify();
        Ok(())
    }
}

struct Input {
    index: u32,
    serial: String,
    identity: String,
    app: String,
    title: String,
    channels: Option<ChannelVolumes>,
    muted: bool,
    playing: bool,
}

fn clean(value: &str) -> String {
    value
        .trim()
        .chars()
        .filter(|ch| !ch.is_control())
        .take(128)
        .collect()
}

impl Input {
    fn read(info: &SinkInputInfo<'_>) -> Option<Self> {
        let get = |key: &str| {
            info.proplist
                .get_str(key)
                .map(|s| clean(&s))
                .filter(|s| !s.is_empty())
        };
        if get("vow.managed").is_some()
            || get("application.process.id").and_then(|v| v.parse::<u32>().ok())
                == Some(std::process::id())
        {
            return None;
        }
        let binary = get("application.process.binary");
        let name = get("application.name");
        let app_id = get("application.id");
        let title = get("media.title")
            .or_else(|| get("window.title"))
            .or_else(|| get("media.name"))
            .or_else(|| info.name.as_deref().map(clean))
            .unwrap_or_default();
        let app = name
            .clone()
            .or_else(|| binary.clone())
            .or_else(|| app_id.clone())
            .or_else(|| get("node.name"))
            .unwrap_or_else(|| "Audio stream".into());
        let key = app_id
            .or(binary)
            .or(name)
            .or_else(|| get("node.name"))
            .or_else(|| get("module-stream-restore.id"))
            .unwrap_or_else(|| {
                if title.is_empty() {
                    "anonymous".into()
                } else {
                    title.clone()
                }
            });
        let role = get("media.role").unwrap_or_default();
        let identity = format!("{}:{key}:{role}", key.len());
        let serial = get("object.serial").unwrap_or_else(|| format!("{:?}", info.client));
        Some(Self {
            index: info.index,
            serial,
            identity,
            title: if title == app { String::new() } else { title },
            app,
            channels: (info.has_volume && info.volume_writable && info.volume.len() > 0)
                .then_some(info.volume),
            muted: info.mute,
            playing: !info.corked,
        })
    }
}

fn list(pulse: &mut Pulse) -> io::Result<Vec<Input>> {
    let items = Rc::new(RefCell::new(Vec::new()));
    let sink = Rc::clone(&items);
    let complete = Rc::new(Cell::new(false));
    let done = Rc::clone(&complete);
    let op = pulse
        .context
        .introspect()
        .get_sink_input_info_list(move |item| match item {
            ListResult::Item(info) => sink.borrow_mut().extend(Input::read(info)),
            ListResult::End => done.set(true),
            ListResult::Error => {}
        });
    pulse.finish(op, Instant::now() + TIMEOUT, "Listing playback streams")?;
    if !complete.get() {
        return Err(io::Error::other("Incomplete playback stream list"));
    }
    let mut result = items.take();
    result.sort_by_key(|input| input.index);
    Ok(result)
}

fn set_volume(pulse: &mut Pulse, index: u32, channels: ChannelVolumes) -> bool {
    let ok = Rc::new(Cell::new(false));
    let result = Rc::clone(&ok);
    let op = pulse.context.introspect().set_sink_input_volume(
        index,
        &channels,
        Some(Box::new(move |accepted| result.set(accepted))),
    );
    pulse
        .finish(op, Instant::now() + TIMEOUT, "Adjusting stream volume")
        .is_ok()
        && ok.get()
}

struct Active {
    id: u32,
    serial: String,
    identity: String,
    slot: usize,
    restored: bool,
}

#[derive(Default)]
struct Registry {
    next: u32,
    active: BTreeMap<u32, Active>,
    saved: BTreeMap<String, u16>,
    path: Option<PathBuf>,
}

impl Registry {
    fn load(directory: Option<PathBuf>) -> Self {
        let Some(dir) = directory else {
            return Self::default();
        };
        let path = dir.join("stream-volumes.json");
        if std::fs::create_dir_all(&dir).is_err() {
            return Self::default();
        }
        match read_audio_setting(&path) {
            Ok(saved) => Self {
                path: Some(path),
                saved,
                ..Self::default()
            },
            Err(_) => {
                eprintln!("myvow: preserving unreadable stream settings");
                Self::default()
            }
        }
    }

    fn refresh(
        &mut self,
        inputs: Vec<Input>,
        edits: &BTreeMap<u32, u16>,
        mut apply: impl FnMut(u32, ChannelVolumes) -> bool,
    ) -> Vec<Stream> {
        // Public IDs are never Pulse indices. A stale phone command cannot
        // follow index reuse after a stream ends or the audio server restarts.
        self.active.retain(|index, active| {
            inputs.iter().any(|input| {
                input.index == *index
                    && input.serial == active.serial
                    && input.identity == active.identity
            })
        });
        let mut changed = false;
        let mut result = Vec::new();
        for input in inputs {
            if !self.active.contains_key(&input.index) {
                // Distinguish simultaneous streams from one application. Keep
                // their slots through pauses, title changes and route moves.
                let slot = (0..)
                    .find(|slot| {
                        !self
                            .active
                            .values()
                            .any(|a| a.identity == input.identity && a.slot == *slot)
                    })
                    .unwrap();
                let Some(id) = self.next.checked_add(1) else {
                    continue;
                };
                self.next = id;
                self.active.insert(
                    input.index,
                    Active {
                        id,
                        serial: input.serial,
                        identity: input.identity,
                        slot,
                        restored: false,
                    },
                );
            }
            if !input.playing {
                continue;
            }
            let active = self.active.get_mut(&input.index).unwrap();
            let volume = input.channels.map(|mut channels| {
                let key = format!("{}:{}", active.identity, active.slot);
                let current = ((u64::from(channels.max().0) * 100 + 32768) / 65536).min(150) as u16;
                let edit = edits.get(&active.id).copied();
                let target = edit.or_else(|| {
                    (!active.restored)
                        .then(|| self.saved.get(&key).copied())
                        .flatten()
                });
                let Some(target) = target.filter(|v| *v <= 150) else {
                    active.restored = true;
                    return current;
                };
                let requested = Volume((u32::from(target) * Volume::NORMAL.0 + 50) / 100);
                if channels.max() != requested {
                    if channels.scale(requested).is_none() || !apply(input.index, channels) {
                        return current;
                    }
                }
                active.restored = true;
                if edit.is_some() && self.saved.get(&key) != Some(&target) {
                    self.saved.insert(key, target);
                    changed = true;
                }
                target
            });
            result.push(Stream {
                id: active.id,
                app: input.app,
                title: input.title,
                volume,
                muted: input.muted,
            });
        }
        if changed {
            if let Some(path) = &self.path {
                if write_audio_setting(path, &self.saved).is_err() {
                    eprintln!("myvow: unable to save stream volumes");
                }
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(index: u32) -> Input {
        let mut channels = ChannelVolumes::default();
        channels.set(2, Volume::NORMAL);
        channels.get_mut()[0] = Volume(32768);
        Input {
            index,
            serial: index.to_string(),
            identity: "org.example.player".into(),
            app: "Player".into(),
            title: "Program".into(),
            channels: Some(channels),
            muted: false,
            playing: true,
        }
    }

    #[test]
    fn sink_events_coalesce_and_reuse_retires_exact_old_identity() {
        let events = MixerEvents::default();
        let mut registry = Registry::default();
        let empty = BTreeMap::new();
        assert!(!events.take(&mut registry)); // no ready-state work
        events.dirty.set(true); // initial subscribed snapshot
        assert!(events.take(&mut registry));
        let before = registry.refresh(vec![input(10)], &empty, |_, _| panic!())[0].id;
        assert!(!events.take(&mut registry));
        events.observe(Some(DeviceEvent::Changed), 10);
        events.observe(Some(DeviceEvent::Changed), 10);
        assert!(events.take(&mut registry));
        assert!(!events.take(&mut registry));
        let mut next = input(10);
        next.title = "New title".into();
        next.channels.as_mut().unwrap().set(2, Volume(32768));
        let changed = registry.refresh(vec![next], &empty, |_, _| panic!());
        assert_eq!(changed[0].id, before);
        assert_eq!(changed[0].volume, Some(50));

        events.observe(Some(DeviceEvent::Removed), 10);
        events.observe(Some(DeviceEvent::New), 10);
        assert!(events.take(&mut registry));
        assert!(!events.take(&mut registry));
        // Even the same index, client serial and app identity is a new
        // stream once the actual subscription reported retirement.
        let replacement = registry.refresh(
            vec![input(10)], &BTreeMap::from([(before, 12)]), |_, _| panic!(),
        );
        assert_ne!(replacement[0].id, before);
        assert_eq!(replacement[0].volume, Some(100));
        events.observe(Some(DeviceEvent::Removed), 10);
        assert!(events.take(&mut registry));
        assert!(registry.refresh(vec![], &empty, |_, _| panic!()).is_empty());
    }

    #[test]
    fn descriptor_wake_and_queue_backpressure_do_not_require_inventory_polling() {
        let (sender, mut receiver) = Wake::pair().unwrap();
        assert!(drain_wake(&mut receiver));
        for _ in 0..100 { sender.notify(); }
        assert!(drain_wake(&mut receiver));
        assert!(drain_wake(&mut receiver));
        drop(sender);
        assert!(!drain_wake(&mut receiver));

        let mut registry = Registry::default();
        let empty = BTreeMap::new();
        let first = registry.refresh(vec![input(10)], &empty, |_, _| panic!());
        let second = registry.refresh(vec![input(12)], &empty, |_, _| panic!());
        let (publish, updates) = mpsc::sync_channel(1);
        let mut last = vec![];
        let (notify, mut notice) = Wake::pair().unwrap();
        let mut byte = [0; 1];
        let quiet = |r: &mut UnixStream| {
            assert_eq!(r.read(&mut [0; 1]).unwrap_err().kind(), io::ErrorKind::WouldBlock);
        };
        assert!(publish_inventory(&publish, &first, &mut last, Some(&notify)));
        assert_eq!(notice.read(&mut byte).unwrap(), 1);
        assert!(publish_inventory(&publish, &second, &mut last, Some(&notify))); // full
        quiet(&mut notice);
        assert_eq!(last, first);
        assert_eq!(updates.try_recv().unwrap(), first);
        assert!(publish_inventory(&publish, &second, &mut last, Some(&notify)));
        assert_eq!(updates.try_recv().unwrap(), second);
        assert_eq!(notice.read(&mut byte).unwrap(), 1);
        assert!(publish_inventory(&publish, &second, &mut last, Some(&notify)));
        assert!(updates.try_recv().is_err());
        quiet(&mut notice);
    }

    #[test]
    fn simultaneous_inputs_restore_independent_levels_and_balance_after_restart() {
        let path = std::env::temp_dir().join(format!(
            "myvow-streams-{}-{}",
            std::process::id(),
            airbridge_core::monotonic_ns()
        ));
        let mut registry = Registry::load(Some(path.clone()));
        let first = registry.refresh(
            vec![input(10), input(12)],
            &BTreeMap::new(),
            |_, _| panic!(),
        );
        let edits = BTreeMap::from([(first[0].id, 50), (first[1].id, 0)]);
        let mut values = Vec::new();
        registry.refresh(vec![input(10), input(12)], &edits, |_, v| {
            values.push(v);
            true
        });
        assert_eq!(values[0].get(), &[Volume(16384), Volume(32768)]);
        assert!(values[1].is_muted());
        let mut after = Registry::load(Some(path.clone()));
        let streams = after.refresh(vec![input(21), input(22)], &BTreeMap::new(), |_, _| true);
        assert_eq!(streams[0].volume, Some(50));
        assert_eq!(streams[1].volume, Some(0));
        std::fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn paused_streams_keep_identity_but_reused_indices_reject_stale_volume() {
        let mut registry = Registry::default();
        let empty = BTreeMap::new();
        let first = registry.refresh(vec![input(10)], &empty, |_, _| panic!())[0].id;
        let mut paused = input(10);
        paused.playing = false;
        assert!(registry
            .refresh(vec![paused], &empty, |_, _| panic!())
            .is_empty());
        let mut renamed = input(10);
        renamed.title = "Next program".into();
        assert_eq!(
            registry.refresh(vec![renamed], &empty, |_, _| panic!())[0].id,
            first
        );
        let mut replacement = input(10);
        replacement.serial = "27".into();
        let streams = registry.refresh(
            vec![replacement],
            &BTreeMap::from([(first, 75)]),
            |_, _| panic!(),
        );
        assert_ne!(streams[0].id, first);
        assert_eq!(streams[0].volume, Some(100));
    }

    #[test]
    fn failed_changes_do_not_become_defaults_and_read_only_streams_remain_visible() {
        let mut registry = Registry::default();
        let first = registry.refresh(vec![input(10)], &BTreeMap::new(), |_, _| panic!())[0].id;
        let mut readonly = input(12);
        readonly.channels = None;
        readonly.muted = true;
        let result = registry.refresh(
            vec![input(10), readonly],
            &BTreeMap::from([(first, 80)]),
            |_, _| false,
        );
        assert_eq!(result[0].volume, Some(100));
        assert_eq!(result[1].volume, None);
        assert!(result[1].muted);
        assert!(registry.saved.is_empty());
    }
}

#[cfg(test)]
fn require_private_audio_fixture() {
    use std::path::Path;
    assert_eq!(std::env::var("MYVOW_PRIVATE_AUDIO_TEST").as_deref(), Ok("1"));
    let runtime=std::env::var("XDG_RUNTIME_DIR").expect("Private runtime directory required");
    let pulse=std::env::var("PULSE_SERVER").expect("Private Pulse socket required");
    let path=pulse.strip_prefix("unix:").expect("Exact unix socket required");
    assert!(Path::new(path).starts_with(Path::new(&runtime)));
    assert!(Path::new(&runtime).join("myvow-private-audio-fixture").is_file());
}

#[cfg(test)]
#[test]
#[ignore = "Requires the isolated private Pulse/pipewire fixture; never use user audio"]
fn live_mixer_idle_is_event_driven_and_stream_retirement_is_observed() {
    use std::{process::{Child,Command},sync::atomic::Ordering};
    require_private_audio_fixture();
    struct Silent(Child);
    impl Drop for Silent{fn drop(&mut self){let _=self.0.kill();let _=self.0.wait();}}
    let initial=INVENTORY_LISTS.load(Ordering::Relaxed);
    let mixer=Mixer::start(None, None).unwrap();
    let until=Instant::now()+Duration::from_secs(3);
    while INVENTORY_LISTS.load(Ordering::Relaxed)==initial && Instant::now()<until {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(INVENTORY_LISTS.load(Ordering::Relaxed)>initial);
    // Wait for initial server setup to settle, then exceed three previous
    // 450ms intervals. No sink input exists on this private server.
    thread::sleep(Duration::from_millis(250));
    let before=INVENTORY_LISTS.load(Ordering::Relaxed);
    thread::sleep(Duration::from_millis(1500));
    assert_eq!(INVENTORY_LISTS.load(Ordering::Relaxed),before);

    let name=format!("myvow-idle-event-{}",std::process::id());
    let spawn=||Silent(Command::new("pacat")
        .args(["--raw","--client-name",&name,"--stream-name",&name])
        .stdin(std::fs::File::open("/dev/zero").unwrap()).spawn().unwrap());
    let wait_rows=|present:bool| {
        let deadline=Instant::now()+Duration::from_secs(4);
        while Instant::now()<deadline {
            if let Some(rows)=mixer.latest() {
                if rows.iter().any(|row|row.app==name)==present{return rows;}
            }
            thread::sleep(Duration::from_millis(10));
        }
        panic!("private sink input event not observed")
    };
    let source=spawn();
    let first=wait_rows(true);
    let id=first.iter().find(|s|s.app==name).unwrap().id;
    mixer.set(&first,id,38).unwrap();
    let mut pulse=Pulse::connect(&||false).unwrap();
    let deadline=Instant::now()+Duration::from_secs(3);
    loop {
        let current=list(&mut pulse).unwrap();
        if current.iter().find(|row|row.app==name).and_then(|row|row.channels)
            .is_some_and(|c|(c.max().0*100+32768)/65536==38) {break;}
        assert!(Instant::now()<deadline,"private volume edit was not delivered");
        thread::sleep(Duration::from_millis(10));
    }
    drop(source);
    wait_rows(false);
    let replacement=spawn();
    let second=wait_rows(true);
    assert_ne!(second.iter().find(|s|s.app==name).unwrap().id,id);
    drop(replacement);
    wait_rows(false);
}

#[cfg(test)]
#[test]
#[ignore = "Requires pipewire-pulse, pw-cat and pacat"]
fn live_silent_pulse_and_native_pipewire_mixer() {
    require_private_audio_fixture();
    use std::process::{Child, Command};
    struct Silent(Child);
    impl Drop for Silent {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let suffix = std::process::id();
    let pulse = format!("myvow-pulse-test-{suffix}");
    let wire = format!("myvow-wire-test-{suffix}");
    let title = format!("window-{suffix}");
    let silence = || std::fs::File::open("/dev/zero").unwrap();
    let _pulse_source = Silent(
        Command::new("pacat")
            .args(["--raw", "--client-name", &pulse, "--stream-name", &pulse])
            .stdin(silence())
            .spawn()
            .unwrap(),
    );
    let _native_source = Silent(Command::new("pw-cat").args(["-p","--raw","-P",
        &format!("{{ application.name = \"{wire}\" media.name = \"{wire}\" window.title = \"{title}\" }}"),"-"])
        .stdin(silence()).spawn().unwrap());
    let mixer = Mixer::start(None, None).unwrap();
    let mut connection = Pulse::connect(&|| false).unwrap();
    let end = Instant::now() + Duration::from_secs(6);
    let mut edited = false;
    while Instant::now() < end {
        if !edited {
            if let Some(rows) = mixer.latest() {
                let (Some(a), Some(b)) = (
                    rows.iter().find(|s| s.app == pulse),
                    rows.iter().find(|s| s.app == wire),
                ) else {
                    continue;
                };
                assert_eq!(b.title, title);
                mixer.set(&rows, a.id, 31).unwrap();
                mixer.set(&rows, b.id, 47).unwrap();
                edited = true;
            }
        } else {
            let scan = list(&mut connection).unwrap();
            let volume = |app: &str| {
                scan.iter()
                    .find(|s| s.app == app)
                    .and_then(|s| s.channels)
                    .map(|c| (c.max().0 * 100 + 32768) / 65536)
            };
            if volume(&pulse) == Some(31) && volume(&wire) == Some(47) {
                return;
            }
        }
        thread::sleep(Duration::from_millis(60));
    }
    panic!("silent sources were not both discovered and independently adjusted");
}
