//! Per-sink-input mixer. The PulseAudio connection and durable writes stay on
//! one worker, isolated from the transport, MPRIS and the daemon control loop.
use super::{read_audio_setting, write_audio_setting};
use crate::audio::Pulse;
use airbridge_core::Stream;
use libpulse_binding::{
    callbacks::ListResult,
    context::introspect::SinkInputInfo,
    volume::{ChannelVolumes, Volume},
};
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    io,
    path::PathBuf,
    rc::Rc,
    sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender},
    thread,
    time::{Duration, Instant},
};

const REFRESH: Duration = Duration::from_millis(450);
const TIMEOUT: Duration = Duration::from_secs(2);

pub(super) struct Mixer {
    edits: SyncSender<(u32, u16)>,
    updates: Receiver<Vec<Stream>>,
}

impl Mixer {
    pub(super) fn start(directory: Option<PathBuf>) -> io::Result<Self> {
        let (edits, requests) = mpsc::sync_channel(128);
        let (publish, updates) = mpsc::sync_channel(2);
        thread::Builder::new()
            .name("myvow-mixer".into())
            .spawn(move || {
                let mut registry = Registry::load(directory);
                let mut connection = None;
                let mut pending = BTreeMap::new();
                let mut last = Vec::new();
                loop {
                    // Coalesce rapid slider edits before asking the server.
                    for (id, value) in requests.try_iter().take(128) {
                        pending.insert(id, value);
                    }
                    let next = (|| {
                        if connection.is_none() {
                            connection = Some(Pulse::connect(&|| false)?);
                        }
                        let pulse = connection.as_mut().unwrap();
                        let inputs = list(pulse)?;
                        Ok::<_, io::Error>(registry.refresh(inputs, &pending, |index, channels| {
                            set_volume(pulse, index, channels)
                        }))
                    })();
                    let streams = next.unwrap_or_else(|_| {
                        connection = None;
                        registry.active.clear();
                        Vec::new()
                    });
                    pending.clear();
                    if streams != last && publish.try_send(streams.clone()).is_ok() {
                        last = streams;
                    }
                    match requests.recv_timeout(REFRESH) {
                        Ok((id, value)) => {
                            pending.insert(id, value);
                        }
                        Err(RecvTimeoutError::Timeout) => {}
                        Err(RecvTimeoutError::Disconnected) => break,
                    }
                }
            })?;
        Ok(Self { edits, updates })
    }

    pub(super) fn latest(&self) -> Option<Vec<Stream>> {
        self.updates.try_iter().last()
    }

    pub(super) fn set(&self, streams: &[Stream], id: u32, value: u16) -> io::Result<()> {
        if value > 150 || !streams.iter().any(|s| s.id == id && s.volume.is_some()) {
            return Err(io::Error::other("This stream volume is unavailable."));
        }
        self.edits
            .try_send((id, value))
            .map_err(|_| io::Error::other("Mixer busy. Try again."))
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
#[test]
#[ignore = "Requires pipewire-pulse, pw-cat and pacat"]
fn live_silent_pulse_and_native_pipewire_mixer() {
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
    let mixer = Mixer::start(None).unwrap();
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
