//! Per-session audio mixer. Pages are independently authenticated by the
//! transport. Publish a list only when every page of one revision arrived.
use super::{wire::Kind, Session};
use std::{
    collections::BTreeMap,
    sync::Mutex,
    time::{Duration, Instant},
};

const LIMIT: usize = 128;
const PAGE: usize = 8;
const HEADER: usize = 10;
const REFRESH: Duration = Duration::from_secs(2);
const STALE: Duration = Duration::from_secs(7);
const RETRY: Duration = Duration::from_millis(100);

#[derive(Clone, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Stream {
    pub id: u32,
    pub app: String,
    pub title: String,
    /// A missing level explicitly denies remote volume control.
    pub volume: Option<u16>,
    pub muted: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct Entry {
    stream: Stream,
    // IDs may be recycled by the mixer. Old commands must not target a
    // replacement stream, even if its numeric ID and app name match.
    token: u32,
}

struct Request {
    token: u32,
    percent: u16,
    seq: u64,
    remaining: u8,
    due: Instant,
}

#[derive(Default)]
struct State {
    epoch: Option<[u8; 16]>,
    capable: bool,
    local: Vec<Entry>,
    token: u32,
    revision: u64,
    page: usize,
    due: Option<Instant>,
    remote: Vec<Entry>,
    received: Option<Instant>,
    remote_revision: u64,
    pages: Vec<Option<Vec<Entry>>>,
    pending: BTreeMap<u32, Request>,
    next_request: u64,
    applied: BTreeMap<u32, u64>,
    incoming: BTreeMap<u32, u16>,
}

#[derive(Default)]
pub(crate) struct Mixer(Mutex<State>);

fn bounded(value: &mut String, bytes: usize) {
    value.retain(|c| !c.is_control());
    value.truncate(value.floor_char_boundary(bytes.min(value.len())));
    value.shrink_to_fit();
}

impl Session {
    pub fn set_local_streams(&self, mut streams: Vec<Stream>) {
        streams.truncate(LIMIT);
        for stream in &mut streams {
            bounded(&mut stream.app, 40);
            bounded(&mut stream.title, 65);
            stream.volume = stream.volume.map(|v| v.min(150));
        }
        let mut state = self.inner.mixer.0.lock().unwrap();
        if state.local.iter().map(|e| &e.stream).eq(&streams) {
            return;
        }
        let mut entries = Vec::with_capacity(streams.len());
        for stream in streams {
            if entries.iter().any(|e: &Entry| e.stream.id == stream.id) {
                continue;
            }
            let token = match state.local.iter().find(|e| {
                e.stream.id == stream.id
                    && e.stream.app == stream.app
                    && e.stream.volume.is_some() == stream.volume.is_some()
            }) {
                Some(entry) => entry.token,
                None => {
                    state.token = state.token.wrapping_add(1);
                    state.incoming.remove(&stream.id);
                    state.applied.remove(&stream.id);
                    state.token
                }
            };
            entries.push(Entry { stream, token });
        }
        state
            .incoming
            .retain(|id, _| entries.iter().any(|e| e.stream.id == *id));
        state
            .applied
            .retain(|id, _| entries.iter().any(|e| e.stream.id == *id));
        state.local = entries;
        state.revision += 1;
        state.page = 0;
        state.due = Some(Instant::now());
        drop(state);
        self.inner.wake_sender();
    }

    pub fn remote_streams(&self) -> Vec<Stream> {
        let state = self.inner.mixer.0.lock().unwrap();
        if !state.fresh(Instant::now()) {
            return vec![];
        }
        state.remote.iter().map(|e| e.stream.clone()).collect()
    }

    pub fn set_remote_stream_volume(&self, id: u32, percent: u16) -> bool {
        let mut state = self.inner.mixer.0.lock().unwrap();
        let now = Instant::now();
        if percent > 150 || !state.fresh(now) {
            return false;
        }
        let Some(token) = state
            .remote
            .iter()
            .find(|e| e.stream.id == id && e.stream.volume.is_some())
            .map(|e| e.token)
        else {
            return false;
        };
        state.next_request += 1;
        let seq = state.next_request;
        state.pending.insert(
            id,
            Request {
                token,
                percent,
                seq,
                remaining: 3,
                due: now,
            },
        );
        drop(state);
        self.inner.wake_sender();
        true
    }

    pub fn take_stream_volume(&self) -> Option<(u32, u16)> {
        self.inner.mixer.0.lock().unwrap().incoming.pop_first()
    }
}

impl State {
    fn fresh(&self, now: Instant) -> bool {
        self.capable
            && self
                .received
                .is_some_and(|at| now.saturating_duration_since(at) < STALE)
    }

    fn packet(&mut self, now: Instant) -> Option<(Kind, Vec<u8>)> {
        if !self.capable {
            return None;
        }
        if let Some((&id, req)) = self.pending.iter_mut().find(|(_, r)| now >= r.due) {
            let mut buf = Vec::with_capacity(17);
            buf.extend(id.to_le_bytes());
            buf.extend(req.token.to_le_bytes());
            buf.extend(req.seq.to_le_bytes());
            buf.push(req.percent as u8);
            req.due = now + RETRY;
            req.remaining -= 1;
            if req.remaining == 0 {
                self.pending.remove(&id);
            }
            return Some((Kind::StreamVolume, buf));
        }
        if !self.due.is_some_and(|at| now >= at) {
            return None;
        }
        let pages = self.local.len().div_ceil(PAGE).max(1);
        let mut buf = Vec::with_capacity(960);
        buf.extend(self.revision.to_le_bytes());
        buf.push(self.page as u8);
        buf.push(pages as u8);
        for entry in self.local.iter().skip(self.page * PAGE).take(PAGE) {
            let s = &entry.stream;
            buf.extend(s.id.to_le_bytes());
            buf.extend(entry.token.to_le_bytes());
            buf.extend([
                s.volume.map_or(255, |v| v as u8),
                s.muted as u8,
                s.app.len() as u8,
                s.title.len() as u8,
            ]);
            buf.extend(s.app.as_bytes());
            buf.extend(s.title.as_bytes());
        }
        self.page = (self.page + 1) % pages;
        self.due = Some(
            now + if self.page == 0 {
                REFRESH
            } else {
                Duration::from_millis(5)
            },
        );
        Some((Kind::StreamPage, buf))
    }
}
impl Mixer {
    pub(crate) fn bind(&self, epoch: Option<[u8; 16]>) {
        let mut state = self.0.lock().unwrap();
        let local = if state.epoch.is_none() && epoch.is_some() {
            std::mem::take(&mut state.local)
        } else {
            vec![]
        };
        *state = State {
            epoch,
            local,
            token: state.token,
            revision: state.revision + 1,
            ..State::default()
        };
    }

    pub(crate) fn advertise(&self, epoch: [u8; 16], now: Instant) -> bool {
        let Ok(mut state) = self.0.try_lock() else {
            return false;
        };
        if state.epoch != Some(epoch) || state.capable {
            return false;
        }
        state.capable = true;
        state.due = Some(now);
        true
    }

    pub(crate) fn transmit(
        &self,
        epoch: [u8; 16],
        now: Instant,
        send: impl FnOnce(Kind, &[u8]) -> bool,
    ) {
        let Ok(mut state) = self.0.try_lock() else {
            return;
        };
        if state.epoch != Some(epoch) {
            return;
        }
        let Some((kind, buf)) = state.packet(now) else {
            return;
        };
        drop(state);
        send(kind, &buf);
    }

    pub(crate) fn wait(&self, now: Instant) -> Duration {
        let Ok(state) = self.0.try_lock() else {
            return RETRY;
        };
        if !state.capable {
            return Duration::MAX;
        }
        state
            .pending
            .values()
            .map(|r| r.due)
            .chain(state.due)
            .min()
            .map_or(Duration::MAX, |at| at.saturating_duration_since(now))
    }

    pub(crate) fn receive(&self, epoch: [u8; 16], kind: Kind, data: &[u8], now: Instant) {
        let Ok(mut state) = self.0.try_lock() else {
            return;
        };
        if state.epoch != Some(epoch) || !state.capable {
            return;
        }
        match kind {
            Kind::StreamVolume if data.len() == 17 && data[16] <= 150 => {
                let id = u32::from_le_bytes(data[..4].try_into().unwrap());
                let token = u32::from_le_bytes(data[4..8].try_into().unwrap());
                let seq = u64::from_le_bytes(data[8..16].try_into().unwrap());
                if state.applied.get(&id).copied().unwrap_or(0) < seq
                    && state
                        .local
                        .iter()
                        .any(|e| e.stream.id == id && e.token == token && e.stream.volume.is_some())
                {
                    state.applied.insert(id, seq);
                    state.incoming.insert(id, u16::from(data[16]));
                }
            }
            Kind::StreamPage if data.len() >= HEADER => {
                let revision = u64::from_le_bytes(data[..8].try_into().unwrap());
                let index = usize::from(data[8]);
                let count = usize::from(data[9]);
                if revision == 0
                    || revision < state.remote_revision
                    || count > LIMIT / PAGE
                    || index >= count
                {
                    return;
                }
                let Some(entries) = decode(&data[HEADER..]) else {
                    return;
                };
                if index + 1 < count && entries.len() != PAGE || count > 1 && entries.is_empty() {
                    return;
                }
                if revision != state.remote_revision {
                    state.pages = vec![None; count];
                    state.remote_revision = revision;
                }
                if state.pages.len() != count {
                    return;
                }
                state.pages[index] = Some(entries);
                if state.pages.iter().any(Option::is_none) {
                    return;
                }
                let mut list = Vec::new();
                for entry in state.pages.iter().flatten().flatten() {
                    if list.iter().any(|e: &Entry| e.stream.id == entry.stream.id) {
                        return;
                    }
                    list.push(entry.clone());
                }
                state.pending.retain(|id, r| {
                    list.iter()
                        .any(|e| e.stream.id == *id && e.token == r.token)
                });
                state.remote = list;
                state.received = Some(now);
            }
            _ => {}
        }
    }
}

fn decode(mut data: &[u8]) -> Option<Vec<Entry>> {
    let mut entries = Vec::new();
    while !data.is_empty() {
        let (meta, rest) = data.split_at_checked(12)?;
        let app_len = usize::from(meta[10]);
        let title_len = usize::from(meta[11]);
        if entries.len() == PAGE || meta[9] > 1 || app_len > 40 || title_len > 65 {
            return None;
        }
        let (app, rest) = rest.split_at_checked(app_len)?;
        let (title, rest) = rest.split_at_checked(title_len)?;
        let label = |bytes: &[u8]| {
            let text = std::str::from_utf8(bytes).ok()?;
            (!text.chars().any(char::is_control)).then(|| text.to_owned())
        };
        let stream = Stream {
            id: u32::from_le_bytes(meta[..4].try_into().ok()?),
            volume: match meta[8] {
                255 => None,
                v @ 0..=150 => Some(u16::from(v)),
                _ => return None,
            },
            muted: meta[9] == 1,
            app: label(app)?,
            title: label(title)?,
        };
        entries.push(Entry {
            stream,
            token: u32::from_le_bytes(meta[4..8].try_into().ok()?),
        });
        data = rest;
    }
    Some(entries)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Config, Mode, PairingKey};

    fn row(id: u32) -> Stream {
        Stream {
            id,
            app: "Music 🎧".to_owned(),
            title: format!("Window {id}"),
            volume: (id != 0).then_some(85),
            muted: id == 1,
        }
    }

    fn wait(mut predicate: impl FnMut() -> bool) {
        let start = Instant::now();
        while !predicate() {
            assert!(start.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn negotiated_stream_pages_and_volume_cross_a_bound_session() {
        let key = PairingKey::generate().unwrap();
        let host = Session::start(Config {
            bind: "127.0.0.1:0".parse().unwrap(),
            mode: Mode::Host,
            key: key.clone(),
        })
        .unwrap();
        let peer = Session::start(Config {
            bind: "127.0.0.1:0".parse().unwrap(),
            mode: Mode::Join(host.local_addr()),
            key,
        })
        .unwrap();
        let rows: Vec<_> = (0..LIMIT as u32).map(row).collect();
        host.set_local_streams(rows.clone());
        wait(|| peer.remote_streams() == rows);
        assert!(!peer.set_remote_stream_volume(0, 50));
        assert!(!peer.set_remote_stream_volume(1, 151));
        assert!(!peer.set_remote_stream_volume(777, 50));
        assert!(peer.set_remote_stream_volume(127, 150));
        wait(|| host.take_stream_volume() == Some((127, 150)));
        host.set_local_streams(vec![]);
        wait(|| peer.remote_streams().is_empty());
        assert!(host.take_stream_volume().is_none());
        peer.shutdown();
        assert!(peer.remote_streams().is_empty());
    }

    #[test]
    fn reject_stale_reordered_and_recycled_volume_requests() {
        let mixer = Mixer::default();
        let now = Instant::now();
        let epoch = [77; 16];
        mixer.bind(Some(epoch));
        {
            let mut state = mixer.0.lock().unwrap();
            state.local.push(Entry {
                stream: row(1),
                token: 42,
            });
            state.due = Some(now);
            assert!(state.packet(now).is_none());
        }
        assert!(mixer.advertise(epoch, now));
        let command = |epoch, token: u32, seq: u64, volume: u8| {
            let mut buf = Vec::new();
            buf.extend(1_u32.to_le_bytes());
            buf.extend(token.to_le_bytes());
            buf.extend(seq.to_le_bytes());
            buf.push(volume);
            mixer.receive(epoch, Kind::StreamVolume, &buf, now);
        };
        command([1; 16], 42, 9, 12);
        command(epoch, 41, 9, 25);
        command(epoch, 42, 9, 151);
        assert!(mixer.0.lock().unwrap().incoming.is_empty());
        command(epoch, 42, 5, 55);
        command(epoch, 42, 4, 44);
        command(epoch, 42, 5, 66);
        assert_eq!(mixer.0.lock().unwrap().incoming.pop_first(), Some((1, 55)));
        command(epoch, 42, 5, 55);
        assert!(mixer.0.lock().unwrap().incoming.is_empty());
    }
}
