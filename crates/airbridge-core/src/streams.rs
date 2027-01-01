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

// Canonical entry header, shared by serialization and byte-exact duplicate
// comparison. Stored entries have already passed normalization/strict decode.
fn entry_wire_metadata(entry: &Entry) -> [u8; 12] {
    let s = &entry.stream;
    let mut meta = [0; 12];
    meta[..4].copy_from_slice(&s.id.to_le_bytes());
    meta[4..8].copy_from_slice(&entry.token.to_le_bytes());
    meta[8..].copy_from_slice(&[
        s.volume.map_or(255, |v| v as u8),
        s.muted as u8,
        s.app.len() as u8,
        s.title.len() as u8,
    ]);
    meta
}

fn page_matches_entries(mut data: &[u8], entries: &[Entry]) -> bool {
    for entry in entries {
        let Some((meta, rest)) = data.split_at_checked(12) else { return false; };
        if meta != entry_wire_metadata(entry).as_slice() { return false; }
        let s = &entry.stream;
        let Some((app, rest)) = rest.split_at_checked(s.app.len()) else { return false; };
        let Some((title, rest)) = rest.split_at_checked(s.title.len()) else { return false; };
        if app != s.app.as_bytes() || title != s.title.as_bytes() { return false; }
        data = rest;
    }
    data.is_empty()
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
    // Only set after the currently stored complete page set was validated
    // and published. Invalid/partial sets must never extend freshness.
    pages_published: bool,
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

fn canonicalize(streams: &mut Vec<Stream>) {
    streams.truncate(LIMIT);
    for stream in streams {
        bounded(&mut stream.app, 40);
        bounded(&mut stream.title, 65);
        stream.volume = stream.volume.map(|v| v.min(150));
    }
}

fn bounded_label_eq(raw: &str, canonical: &str, limit: usize) -> bool {
    // Stored labels are already canonical. The ordinary short label needs
    // just one byte equality check, not another Unicode scan.
    if raw == canonical {
        return true;
    }
    let mut remaining = limit;
    let mut target = canonical.chars();
    for c in raw.chars().filter(|c| !c.is_control()) {
        if c.len_utf8() > remaining {
            break;
        }
        if target.next() != Some(c) {
            return false;
        }
        remaining -= c.len_utf8();
        if remaining == 0 {
            break;
        }
    }
    target.next().is_none()
}

// Desktop mixer labels already cap at 128 characters. For larger caller
// inputs, retain the owned path instead of scanning unbounded text in the lock.
const FAST_LABEL_BYTES: usize = 128 * 4;

impl Session {
    pub fn set_local_streams(&self, mut streams: Vec<Stream>) {
        canonicalize(&mut streams);
        let changed = self.inner.mixer.0.lock().unwrap().replace_local(streams);
        if changed {
            self.inner.wake_sender();
        }
    }

    pub fn set_local_streams_ref(&self, streams: &[Stream]) {
        let streams = &streams[..streams.len().min(LIMIT)];
        if streams
            .iter()
            .any(|s| s.app.len() > FAST_LABEL_BYTES || s.title.len() > FAST_LABEL_BYTES)
        {
            self.set_local_streams(streams.to_vec());
            return;
        }
        let changed = self
            .inner
            .mixer
            .0
            .lock()
            .unwrap()
            .replace_local_ref(streams);
        if changed {
            self.inner.wake_sender();
        }
    }

    pub fn remote_streams(&self) -> Vec<Stream> {
        let state = self.inner.mixer.0.lock().unwrap();
        if !state.fresh(Instant::now()) {
            return vec![];
        }
        state.remote.iter().map(|e| e.stream.clone()).collect()
    }

    /// Visit the current fresh remote rows in publication order without cloning
    /// their owned labels. The visitor must be bounded, nonblocking and must
    /// not reenter this session (the mixer lock is held for the visit). No
    /// borrowed row can escape this call; take an owned snapshot if needed.
    pub fn visit_remote_streams(&self, visit: impl FnMut(&Stream)) {
        let state = self.inner.mixer.0.lock().unwrap();
        state.visit_remote_at(Instant::now(), visit);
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
    fn replace_local_ref(&mut self, streams: &[Stream]) -> bool {
        if self.local.len() == streams.len()
            && self.local.iter().zip(streams).all(|(entry, stream)| {
                let current = &entry.stream;
                current.id == stream.id
                    && current.muted == stream.muted
                    && current.volume == stream.volume.map(|v| v.min(150))
                    && bounded_label_eq(&stream.app, &current.app, 40)
                    && bounded_label_eq(&stream.title, &current.title, 65)
            })
        {
            return false;
        }
        // The equality decision and any publication hold this same mixer lock.
        let mut owned = streams.to_vec();
        canonicalize(&mut owned);
        self.replace_local(owned)
    }

    fn replace_local(&mut self, streams: Vec<Stream>) -> bool {
        if self.local.iter().map(|e| &e.stream).eq(&streams) {
            return false;
        }
        let mut entries = Vec::with_capacity(streams.len());
        for stream in streams {
            if entries.iter().any(|e: &Entry| e.stream.id == stream.id) {
                continue;
            }
            let token = match self.local.iter().find(|e| {
                e.stream.id == stream.id
                    && e.stream.app == stream.app
                    && e.stream.volume.is_some() == stream.volume.is_some()
            }) {
                Some(entry) => entry.token,
                None => {
                    self.token = self.token.wrapping_add(1);
                    self.incoming.remove(&stream.id);
                    self.applied.remove(&stream.id);
                    self.token
                }
            };
            entries.push(Entry { stream, token });
        }
        self.incoming
            .retain(|id, _| entries.iter().any(|e| e.stream.id == *id));
        self.applied
            .retain(|id, _| entries.iter().any(|e| e.stream.id == *id));
        self.local = entries;
        self.revision += 1;
        self.page = 0;
        self.due = Some(Instant::now());
        true
    }

    fn fresh(&self, now: Instant) -> bool {
        self.capable
            && self
                .received
                .is_some_and(|at| now.saturating_duration_since(at) < STALE)
    }

    fn visit_remote_at(&self, now: Instant, mut visit: impl FnMut(&Stream)) {
        if self.fresh(now) {
            for entry in self.remote.iter().take(LIMIT) {
                visit(&entry.stream);
            }
        }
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
            buf.extend(entry_wire_metadata(entry));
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
                // A byte-identical page is already strictly validated for
                // this exact revision/count/index. Avoid allocating labels
                // to compare it with the retained publication. Changed,
                // malformed, or newer pages still take the original parser.
                if revision == state.remote_revision
                    && state.pages.len() == count
                    && state.pages[index].as_ref()
                        .is_some_and(|entries| page_matches_entries(&data[HEADER..], entries))
                {
                    if state.pages_published {
                        state.received = Some(now);
                    }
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
                    state.pages_published = false;
                }
                if state.pages.len() != count {
                    return;
                }
                // Periodic refreshes use the same revision and byte-level
                // entry identity. Once this exact page set has been published,
                // renewal needs no full-list clone or pending-token rescan.
                // A partial or invalid complete set is not a publication.
                if state.pages[index].as_ref() == Some(&entries) {
                    if state.pages_published {
                        state.received = Some(now);
                    }
                    return;
                }
                state.pages_published = false;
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
                    #[cfg(test)]
                    tests::count_remote_clone();
                }
                state.pending.retain(|id, r| {
                    list.iter()
                        .any(|e| e.stream.id == *id && e.token == r.token)
                });
                state.remote = list;
                state.received = Some(now);
                state.pages_published = true;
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
    #[cfg(test)]
    tests::count_remote_decoded(entries.len());
    Some(entries)
}

#[cfg(test)]
pub(crate) mod tests {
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

    // Count only allocations from the thread running this fixture.
    struct CountAlloc;
    std::thread_local! {
        static ALLOCATIONS: std::cell::Cell<Option<usize>> =
            const { std::cell::Cell::new(None) };
        static REMOTE_WORK: std::cell::Cell<Option<(usize, usize)>> =
            const { std::cell::Cell::new(None) };
    }

    pub(super) fn count_remote_decoded(rows: usize) {
        REMOTE_WORK.with(|work| {
            if let Some((decoded, clones)) = work.get() {
                work.set(Some((decoded + rows, clones)));
            }
        });
    }

    pub(super) fn count_remote_clone() {
        REMOTE_WORK.with(|work| {
            if let Some((decoded, clones)) = work.get() {
                work.set(Some((decoded, clones + 1)));
            }
        });
    }
    fn count_alloc() {
        let _ = ALLOCATIONS.try_with(|n| {
            if let Some(value) = n.get() {
                n.set(Some(value + 1));
            }
        });
    }
    unsafe impl std::alloc::GlobalAlloc for CountAlloc {
        unsafe fn alloc(&self, layout: std::alloc::Layout) -> *mut u8 {
            count_alloc();
            unsafe { std::alloc::GlobalAlloc::alloc(&std::alloc::System, layout) }
        }
        unsafe fn alloc_zeroed(&self, layout: std::alloc::Layout) -> *mut u8 {
            count_alloc();
            unsafe { std::alloc::GlobalAlloc::alloc_zeroed(&std::alloc::System, layout) }
        }
        unsafe fn realloc(&self, ptr: *mut u8, layout: std::alloc::Layout, size: usize) -> *mut u8 {
            count_alloc();
            unsafe { std::alloc::GlobalAlloc::realloc(&std::alloc::System, ptr, layout, size) }
        }
        unsafe fn dealloc(&self, ptr: *mut u8, layout: std::alloc::Layout) {
            unsafe { std::alloc::GlobalAlloc::dealloc(&std::alloc::System, ptr, layout) }
        }
    }
    #[global_allocator]
    static ALLOCATOR: CountAlloc = CountAlloc;

    pub(crate) fn count_allocations(f: impl FnOnce() -> bool) -> (bool, usize) {
        ALLOCATIONS.with(|n| {
            assert_eq!(n.replace(Some(0)), None);
            let result = f();
            (result, n.replace(None).unwrap())
        })
    }

    fn replace_owned(state: &mut State, raw: &[Stream]) -> bool {
        let mut owned = raw.to_vec();
        canonicalize(&mut owned);
        state.replace_local(owned)
    }

    #[test]
    fn borrowed_labels_match_owned_normalization() {
        let samples = [
            String::new(),
            "A\tB\nC\u{007f}D\u{0085}".into(),
            format!("{}éx", "a".repeat(39)),
            format!("{}🦀tail", "a".repeat(63)),
            format!("{}\t🦀", "a".repeat(36)),
            format!("{}\u{0000}suffix", "a".repeat(65)),
            "é🦀\r".repeat(128),
        ];
        for raw in &samples {
            for limit in 0..=66 {
                let mut normalized = raw.clone();
                bounded(&mut normalized, limit);
                assert!(
                    bounded_label_eq(raw, &normalized, limit),
                    "{raw:?} at {limit}"
                );
                assert!(!bounded_label_eq(raw, &(normalized + "!"), limit));
            }
        }
    }

    #[test]
    fn borrowed_refresh_preserves_replacement_and_rebind() {
        let old = Mixer::default();
        let new = Mixer::default();
        let mut rows: Vec<_> = (0..(LIMIT as u32 + 3)).map(row).collect();
        rows[0].app = format!("{}\r🦀tail", "a".repeat(37));
        rows[1].title = format!("{}\u{0000}éother", "b".repeat(64));
        rows[1].volume = Some(200);
        old.bind(Some([1; 16]));
        new.bind(Some([1; 16]));
        let publish = |raw: &[Stream]| {
            let mut previous = old.0.lock().unwrap();
            let mut current = new.0.lock().unwrap();
            let cap = &raw[..raw.len().min(LIMIT)];
            assert_eq!(
                replace_owned(&mut previous, raw),
                current.replace_local_ref(cap)
            );
            assert_eq!(previous.local, current.local);
            assert_eq!(previous.token, current.token);
            assert_eq!(previous.revision, current.revision);
            assert_eq!(previous.page, current.page);
            assert_eq!(previous.incoming, current.incoming);
            assert_eq!(previous.applied, current.applied);
            assert_eq!(previous.due.is_some(), current.due.is_some());
        };
        publish(&rows);
        publish(&rows);
        rows[0].app = "a".repeat(37);
        rows[1].title = "b".repeat(64);
        rows[1].volume = Some(150);
        rows[LIMIT].muted ^= true;
        publish(&rows);
        for mixer in [&old, &new] {
            let mut state = mixer.0.lock().unwrap();
            state.page = 3;
            state.incoming.insert(2, 42);
            state.applied.insert(2, 55);
        }
        publish(&rows);
        rows[2].muted ^= true;
        publish(&rows);
        rows[2].app = "Replacement".into();
        publish(&rows);
        assert!(!new.0.lock().unwrap().incoming.contains_key(&2));
        rows[3].id = rows[2].id;
        publish(&rows);
        publish(&rows);
        rows.swap(0, 1);
        publish(&rows);
        for mixer in [&old, &new] {
            mixer.bind(Some([2; 16]));
            assert!(mixer.0.lock().unwrap().local.is_empty());
        }
        publish(&rows);
        publish(&[]);
    }

    #[test]
    fn borrowed_unchanged_refresh_allocates_nothing() {
        let rows: Vec<_> = (0..LIMIT as u32).map(row).collect();
        let mut state = State::default();
        assert!(replace_owned(&mut state, &rows));
        let revision = state.revision;
        let due = state.due;
        let owned = count_allocations(|| replace_owned(&mut state, &rows));
        let borrowed = count_allocations(|| state.replace_local_ref(&rows));
        eprintln!(
            "unchanged refresh allocation/reallocation calls: owned={} borrowed={}",
            owned.1, borrowed.1
        );
        assert!(!owned.0 && !borrowed.0);
        assert!(owned.1 >= 1 + 2 * LIMIT);
        assert_eq!(borrowed.1, 0);
        assert_eq!(state.revision, revision);
        assert_eq!(state.due, due);
    }

    fn inventory_pages(rows: &[Stream], now: Instant) -> Vec<Vec<u8>> {
        let mut sender = State::default();
        sender.capable = true;
        assert!(replace_owned(&mut sender, rows));
        // replace_local uses the real clock; fix only the test fixture's
        // first scheduling deadline before generating actual wire pages.
        sender.due = Some(now);
        (0..rows.len().div_ceil(PAGE).max(1))
            .map(|i| {
                let (kind, data) = sender
                    .packet(now + Duration::from_millis(5 * i as u64))
                    .unwrap();
                assert!(matches!(kind, Kind::StreamPage));
                data
            })
            .collect()
    }

    fn receive_pages(mixer: &Mixer, epoch: [u8; 16], pages: &[Vec<u8>], now: Instant) {
        for page in pages {
            mixer.receive(epoch, Kind::StreamPage, page, now);
        }
    }

    #[test]
    fn unchanged_complete_remote_refresh_does_not_reclone_all_rows() {
        let rows: Vec<_> = (0..LIMIT as u32).map(row).collect();
        let now = Instant::now();
        let epoch = [3; 16];
        let pages = inventory_pages(&rows, now);
        assert_eq!(pages.len(), LIMIT / PAGE);
        let receiver = Mixer::default();
        receiver.bind(Some(epoch));
        assert!(receiver.advertise(epoch, now));
        receive_pages(&receiver, epoch, &pages, now);
        {
            let mut state = receiver.0.lock().unwrap();
            assert_eq!(state.remote.iter().map(|e| &e.stream).collect::<Vec<_>>(),
                rows.iter().collect::<Vec<_>>());
            let token = state.remote[1].token;
            state.pending.insert(1, Request { token, percent: 12, seq: 5, remaining: 2, due: now });
        }
        let refreshed = now + REFRESH;
        REMOTE_WORK.with(|work| assert_eq!(work.replace(Some((0, 0))), None));
        let (_, allocations) = count_allocations(|| {
            receive_pages(&receiver, epoch, &pages, refreshed);
            true
        });
        let (decoded, cloned) = REMOTE_WORK.with(|work| work.replace(None).unwrap());
        eprintln!("unchanged remote refresh: decoded={decoded} full_list_clones={cloned} allocation_calls={allocations}");
        // Exact retained refresh does not allocate or parse owned rows.
        assert_eq!(decoded, 0);
        assert_eq!(cloned, 0);
        assert_eq!(allocations, 0);
        let state = receiver.0.lock().unwrap();
        assert_eq!(state.received, Some(refreshed));
        assert_eq!(state.remote.iter().map(|e| &e.stream).collect::<Vec<_>>(),
            rows.iter().collect::<Vec<_>>());
        let pending = &state.pending[&1];
        assert_eq!((pending.percent, pending.seq, pending.remaining, pending.due),
            (12, 5, 2, now));
        assert!(state.fresh(refreshed + STALE - Duration::from_millis(1)));
        assert!(!state.fresh(refreshed + STALE));
    }

    #[test]
    fn duplicate_remote_pages_renew_only_an_exact_valid_published_set() {
        let rows: Vec<_> = (0..(PAGE + 1) as u32).map(row).collect();
        let now = Instant::now();
        let epoch = [4; 16];
        let original = inventory_pages(&rows, now);
        assert_eq!(original.len(), 2);
        let receiver = Mixer::default();
        receiver.bind(Some(epoch));
        assert!(receiver.advertise(epoch, now));
        // Reordered partial and repeated partial are not publications.
        receiver.receive(epoch, Kind::StreamPage, &original[1], now);
        receiver.receive(epoch, Kind::StreamPage, &original[1], now + REFRESH);
        assert_eq!(receiver.0.lock().unwrap().received, None);
        receiver.receive(epoch, Kind::StreamPage, &original[0], now + REFRESH);
        let published = now + REFRESH;
        let renewed = published + REFRESH;
        // Same valid published page renews the same way as the old path.
        receiver.receive(epoch, Kind::StreamPage, &original[1], renewed);
        assert_eq!(receiver.0.lock().unwrap().received, Some(renewed));
        // Same revision changed page: duplicate ID makes the complete set invalid.
        let mut conflict = original[1].clone();
        conflict[HEADER..HEADER + 4].copy_from_slice(&0_u32.to_le_bytes());
        receiver.receive(epoch, Kind::StreamPage, &conflict, renewed + REFRESH);
        receiver.receive(epoch, Kind::StreamPage, &original[0], renewed + REFRESH);
        receiver.receive(epoch, Kind::StreamPage, &conflict, renewed + REFRESH);
        assert_eq!(receiver.0.lock().unwrap().received, Some(renewed));
        assert!(!receiver.0.lock().unwrap().fresh(renewed + STALE));
        // Exact changed page repairs the invalid set even at the same revision.
        let repaired = renewed + STALE;
        receiver.receive(epoch, Kind::StreamPage, &original[1], repaired);
        assert_eq!(receiver.0.lock().unwrap().received, Some(repaired));
        let mut second = original.clone();
        let revision = u64::from_le_bytes(second[0][..8].try_into().unwrap()) + 1;
        for page in &mut second {
            page[..8].copy_from_slice(&revision.to_le_bytes());
        }
        // New partial revision cannot renew the older publication's freshness.
        receiver.receive(epoch, Kind::StreamPage, &second[0], repaired + REFRESH);
        receiver.receive(epoch, Kind::StreamPage, &second[0], repaired + REFRESH);
        receiver.receive(epoch, Kind::StreamPage, &original[1], repaired + REFRESH);
        assert_eq!(receiver.0.lock().unwrap().received, Some(repaired));
        receiver.receive(epoch, Kind::StreamPage, &second[1], repaired + REFRESH);
        let newer = repaired + REFRESH;
        assert_eq!(receiver.0.lock().unwrap().received, Some(newer));
        // Valid same-revision changed content still publishes (old compatibility).
        second[0][HEADER + 12 + "Music 🎧".len() + "Window 0".len() + 8] = 99;
        receiver.receive(epoch, Kind::StreamPage, &second[0], newer + REFRESH);
        {
            let state = receiver.0.lock().unwrap();
            assert_eq!(state.received, Some(newer + REFRESH));
            assert_eq!(state.remote[1].stream.volume, Some(99));
        }
        receiver.bind(Some([5; 16]));
        assert!(receiver.advertise([5; 16], newer));
        receiver.receive(epoch, Kind::StreamPage, &second[1], newer);
        assert_eq!(receiver.0.lock().unwrap().received, None);
        assert!(receiver.0.lock().unwrap().remote.is_empty());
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
        host.set_local_streams_ref(&rows);
        host.set_local_streams_ref(&rows);
        wait(|| peer.remote_streams() == rows);
        // The oversized input path delegates to the existing owned API.
        let mut oversized = rows.clone();
        oversized[0].title = "x".repeat(FAST_LABEL_BYTES + 1);
        host.set_local_streams_ref(&oversized);
        canonicalize(&mut oversized);
        wait(|| peer.remote_streams() == oversized);
        host.set_local_streams_ref(&rows);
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
    fn remote_visit_has_exact_freshness_order_and_never_republishes() {
        let rows: Vec<_> = (0..LIMIT as u32).map(row).collect();
        let now = Instant::now();
        let epoch = [4; 16];
        let original = inventory_pages(&rows, now);
        let receiver = Mixer::default();
        receiver.bind(Some(epoch));
        assert!(receiver.advertise(epoch, now));
        receiver.receive(epoch, Kind::StreamPage, &original[0], now);
        {
            let state = receiver.0.lock().unwrap();
            state.visit_remote_at(now, |_| panic!("partial pages are not a fresh inventory"));
            assert_eq!(state.received, None);
        }
        for page in &original[1..] {
            receiver.receive(epoch, Kind::StreamPage, page, now);
        }
        {
            let state = receiver.0.lock().unwrap();
            let mut i = 0;
            state.visit_remote_at(now + STALE - Duration::from_millis(1), |stream| {
                assert_eq!(stream, &rows[i]);
                i += 1;
            });
            assert_eq!(i, LIMIT);
            state.visit_remote_at(now + STALE, |_| panic!("expired inventory was visited"));
            assert_eq!(state.received, Some(now));
        }
        receiver.bind(Some([9; 16]));
        let state = receiver.0.lock().unwrap();
        state.visit_remote_at(now, |_| panic!("old epoch inventory was visited"));
    }

    #[test]
    fn actual_session_remote_visit_avoids_owned_snapshot_allocations() {
        let key = PairingKey::generate().unwrap();
        let host = Session::start(Config {
            bind: "127.0.0.1:0".parse().unwrap(),
            mode: Mode::Host,
            key: key.clone(),
        }).unwrap();
        let peer = Session::start(Config {
            bind: "127.0.0.1:0".parse().unwrap(),
            mode: Mode::Join(host.local_addr()),
            key,
        }).unwrap();
        let rows: Vec<_> = (0..LIMIT as u32).map(row).collect();
        host.set_local_streams_ref(&rows);
        wait(|| peer.remote_streams() == rows);

        let rounds = 16;
        let mut old_call_time = Duration::ZERO;
        let (same, old_allocations) = count_allocations(|| {
            for _ in 0..rounds {
                let began = Instant::now();
                let owned = peer.remote_streams();
                old_call_time += began.elapsed();
                if std::hint::black_box(&owned) != &rows { return false; }
            }
            true
        });
        assert!(same);
        let mut new_call_time = Duration::ZERO;
        let (same, new_allocations) = count_allocations(|| {
            for _ in 0..rounds {
                let mut n = 0;
                let mut equal = true;
                let began = Instant::now();
                peer.visit_remote_streams(|stream| {
                    equal &= rows.get(n) == Some(std::hint::black_box(stream));
                    n += 1;
                });
                new_call_time += began.elapsed();
                if !equal || n != LIMIT { return false; }
            }
            true
        });
        assert!(same);
        assert!(old_allocations >= rounds * LIMIT * 2);
        assert_eq!(new_allocations, 0);
        println!("ACTUAL_MIXER_REMOTE_VISIT rounds={rounds} rows={LIMIT} owned_allocations={old_allocations} borrowed_allocations={new_allocations} owned_call_ns={} borrowed_call_ns={}",
            old_call_time.as_nanos(), new_call_time.as_nanos());
        assert!(peer.set_remote_stream_volume(127, 150));
        wait(|| host.take_stream_volume() == Some((127, 150)));
        host.set_local_streams(vec![]);
        wait(|| peer.remote_streams().is_empty());
        peer.visit_remote_streams(|_| panic!("empty current inventory visited"));
        peer.shutdown();
        peer.visit_remote_streams(|_| panic!("retired inventory visited"));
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

#[cfg(test)]
mod repeat_page_tests;
