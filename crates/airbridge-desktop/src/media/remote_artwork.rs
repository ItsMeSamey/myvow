//! Only the worker owns cached files. The daemon exchanges identities and URIs.
use crate::media_art::{cache_remote_artwork, CachedArtwork};
use airbridge_core::{MediaPlayer, MAX_MEDIA_ARTWORK_BYTES, MAX_MEDIA_PLAYERS};
use std::{
    sync::{Arc, Condvar, Mutex},
    thread,
    time::{Duration, Instant},
};

#[derive(Clone, Eq, PartialEq)]
struct Item {
    owner: u64,
    player: u32,
    title: Option<String>,
    artist: Option<String>,
    seek_token: Option<u32>,
}

impl Item {
    fn new(owner: u64, player: &MediaPlayer) -> Self {
        Self {
            owner,
            player: player.id,
            title: player.title.clone(),
            artist: player.artist.clone(),
            seek_token: player.seek_token,
        }
    }

    fn matches(&self, owner: u64, player: &MediaPlayer) -> bool {
        self.owner == owner
            && self.player == player.id
            && self.title == player.title
            && self.artist == player.artist
            && self.seek_token == player.seek_token
    }
}

#[derive(Clone)]
pub(crate) struct Source {
    item: Item,
    bytes: Arc<[u8]>,
}

impl Source {
    pub(crate) fn new(owner: u64, player: &MediaPlayer, bytes: Arc<[u8]>) -> Self {
        Self {
            item: Item::new(owner, player),
            bytes,
        }
    }

    // A fresh session lookup can validate the same image across a seek-token
    // update. Keep its disk resource, while current item admission stays exact.
    fn same_content(&self, other: &Self) -> bool {
        self.item.owner == other.item.owner
            && self.item.player == other.item.player
            && self.item.title == other.item.title
            && self.item.artist == other.item.artist
            && Arc::ptr_eq(&self.bytes, &other.bytes)
    }
}

impl PartialEq for Source {
    fn eq(&self, other: &Self) -> bool {
        self.item == other.item && Arc::ptr_eq(&self.bytes, &other.bytes)
    }
}

#[derive(Clone)]
struct Ready {
    source: Source,
    uri: String,
}

#[derive(Default)]
struct Mailbox {
    desired: Vec<Source>,
    leased: Vec<String>,
    ready: Vec<Ready>,
    revision: u64,
    closed: bool,
    done: bool,
}

#[derive(Default)]
struct Shared {
    mailbox: Mutex<Mailbox>,
    changed: Condvar,
}

/// One cache belongs to the Engine and survives replacement of a live peer.
/// Leases preserve the helper's last successfully submitted presentation.
pub(crate) struct ArtworkCache {
    shared: Arc<Shared>,
    desired: Vec<Source>,
    leased: Vec<String>,
    ready: Vec<Ready>,
    start: Option<Box<dyn FnOnce(Arc<Shared>) + Send>>,
}

impl Default for ArtworkCache {
    fn default() -> Self {
        Self::with_backend(Factory(cache_remote_artwork))
    }
}

impl ArtworkCache {
    fn with_backend<B: Backend>(backend: B) -> Self {
        let shared = Arc::new(Shared::default());
        let start = Box::new(move |shared: Arc<Shared>| {
            let worker_shared = Arc::clone(&shared);
            if thread::Builder::new()
                .name("vow-artwork".into())
                .spawn(move || run(worker_shared, backend))
                .is_err()
            {
                // Optional artwork must never fall back to caller-side file work.
                let mut mailbox = shared.mailbox.lock().unwrap();
                mailbox.closed = true;
                mailbox.done = true;
            }
        });
        Self {
            shared,
            desired: Vec::new(),
            leased: Vec::new(),
            ready: Vec::new(),
            start: Some(start),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_cache(
        factory: impl FnMut(&[u8]) -> Option<CachedArtwork> + Send + 'static,
    ) -> Self {
        Self::with_backend(Factory(factory))
    }

    pub(crate) fn update(&mut self, sources: Vec<Source>, leased_uris: Vec<String>) {
        self.desired.clear();
        for source in sources {
            if self.desired.len() == MAX_MEDIA_PLAYERS {
                break;
            }
            if source.bytes.len() > MAX_MEDIA_ARTWORK_BYTES
                || self.desired.iter().any(|old| {
                    old.item.owner == source.item.owner && old.item.player == source.item.player
                })
            {
                continue;
            }
            self.desired.push(source);
        }
        self.set_leases(leased_uris);
        if !self.desired.is_empty() {
            // One attempt per Engine, started only when there is real artwork.
            // A blocked worker is never replaced on a later peer generation.
            if let Some(start) = self.start.take() {
                start(Arc::clone(&self.shared));
            }
        }
    }

    pub(crate) fn set_leases(&mut self, mut leased_uris: Vec<String>) {
        leased_uris.sort_unstable();
        leased_uris.dedup();
        leased_uris.truncate(MAX_MEDIA_PLAYERS);
        self.leased = leased_uris;
        let changed = {
            let mut mailbox = self.shared.mailbox.lock().unwrap();
            if mailbox.closed {
                self.ready.clear();
                return;
            }
            let changed = mailbox.desired != self.desired || mailbox.leased != self.leased;
            if changed {
                mailbox.desired = self.desired.clone();
                mailbox.leased = self.leased.clone();
                mailbox.revision = mailbox.revision.wrapping_add(1);
            }
            self.ready = mailbox.ready.clone();
            changed
        };
        if changed {
            self.shared.changed.notify_all();
        }
    }

    /// Called only after the daemon loop has ended; live updates never wait
    /// for storage. False reports that cleanup is still blocked at the budget.
    pub(crate) fn shutdown(&mut self, timeout: Duration) -> bool {
        let unstarted = self.start.take().is_some();
        let mut mailbox = self.shared.mailbox.lock().unwrap();
        mailbox.closed = true;
        mailbox.done |= unstarted;
        mailbox.desired.clear();
        mailbox.leased.clear();
        mailbox.ready.clear();
        self.desired.clear();
        self.leased.clear();
        self.ready.clear();
        self.shared.changed.notify_all();
        let (mailbox, _) = self.shared.changed
            .wait_timeout_while(mailbox, timeout, |mailbox| !mailbox.done).unwrap();
        mailbox.done
    }

    pub(crate) fn uri(&self, owner: u64, player: &MediaPlayer) -> Option<&str> {
        let current = self
            .desired
            .iter()
            .find(|source| source.item.matches(owner, player))?;
        self.ready
            .iter()
            .find(|ready| ready.source.same_content(current))
            .map(|ready| ready.uri.as_str())
    }
}

impl Drop for ArtworkCache {
    fn drop(&mut self) {
        {
            let mut mailbox = self.shared.mailbox.lock().unwrap();
            mailbox.closed = true;
            mailbox.desired.clear();
            mailbox.leased.clear();
            mailbox.ready.clear();
        }
        self.shared.changed.notify_all();
        // No join: the worker cleans up after its in-flight storage call returns.
    }
}

trait Artifact {
    fn uri(&self) -> &str;
}

impl Artifact for CachedArtwork {
    fn uri(&self) -> &str {
        CachedArtwork::uri(self)
    }
}

trait Backend: Send + 'static {
    type File: Artifact;
    fn cache(&mut self, bytes: &[u8]) -> Option<Self::File>;
    fn now(&self) -> Instant {
        Instant::now()
    }
}

struct Factory<F>(F);

impl<F> Backend for Factory<F>
where
    F: FnMut(&[u8]) -> Option<CachedArtwork> + Send + 'static,
{
    type File = CachedArtwork;
    fn cache(&mut self, bytes: &[u8]) -> Option<Self::File> {
        self.0(bytes)
    }
}

struct Entry<F> {
    source: Source,
    file: F,
}

struct Failure {
    source: Source,
    attempts: u8,
    retry_at: Instant,
}

fn failed(failures: &mut Vec<Failure>, source: Source, now: Instant) {
    let attempts = failures
        .iter()
        .find(|failure| failure.source.same_content(&source))
        .map_or(0, |failure| failure.attempts.saturating_add(1));
    failures.retain(|failure| !failure.source.same_content(&source));
    let seconds = (1u64 << attempts.min(5)).min(30);
    failures.push(Failure {
        source,
        attempts,
        retry_at: now + Duration::from_secs(seconds),
    });
}

enum Work {
    Create(Source),
    Wait { revision: u64, until: Option<Instant> },
    Stop,
}

fn run<B: Backend>(shared: Arc<Shared>, mut backend: B) {
    // These file-owning values never enter the shared mailbox.
    let mut files: Vec<Entry<B::File>> = Vec::new();
    let mut failures: Vec<Failure> = Vec::new();
    loop {
        let now = backend.now();
        let (work, retired) = {
            let mut mailbox = shared.mailbox.lock().unwrap();
            let mut retired = Vec::new();
            for index in (0..files.len()).rev() {
                let entry = &files[index];
                let keep = !mailbox.closed
                    && (mailbox.desired.iter().any(|source| source.same_content(&entry.source))
                        || mailbox.leased.iter().any(|uri| uri == entry.file.uri()));
                if !keep {
                    // Move without dropping: deletion can also block on storage.
                    retired.push(files.swap_remove(index));
                }
            }
            failures.retain(|failure| mailbox.desired.iter().any(|source| source.same_content(&failure.source)));
            mailbox.ready = mailbox.desired
                .iter()
                .filter_map(|source| files.iter()
                    .find(|entry| entry.source.same_content(source))
                    .map(|entry| Ready {
                        source: source.clone(),
                        uri: entry.file.uri().to_owned(),
                    }))
                .collect();
            let work = if mailbox.closed {
                Work::Stop
            } else if let Some(source) = mailbox.desired.iter().find(|source| {
                !files.iter().any(|entry| entry.source.same_content(source))
                    && failures
                        .iter()
                        .find(|failure| failure.source.same_content(source))
                        .is_none_or(|failure| now >= failure.retry_at)
            }) {
                Work::Create(source.clone())
            } else {
                Work::Wait {
                    revision: mailbox.revision,
                    until: failures.iter().map(|failure| failure.retry_at).min(),
                }
            };
            (work, retired)
        };
        shared.changed.notify_all();
        // All file destructors run after releasing the mailbox lock.
        drop(retired);
        match work {
            Work::Stop => {
                drop(files);
                drop(failures);
                drop(backend);
                shared.mailbox.lock().unwrap().done = true;
                shared.changed.notify_all();
                return;
            }
            Work::Create(source) => {
                let current = {
                    let mailbox = shared.mailbox.lock().unwrap();
                    !mailbox.closed && mailbox.desired.iter().any(|desired| desired.same_content(&source))
                };
                if !current {
                    continue;
                }
                let file = backend.cache(&source.bytes);
                let current = {
                    let mailbox = shared.mailbox.lock().unwrap();
                    !mailbox.closed && mailbox.desired.iter().any(|desired| desired.same_content(&source))
                };
                if current {
                    if let Some(file) = file {
                        failures.retain(|failure| !failure.source.same_content(&source));
                        files.push(Entry { source, file });
                    } else {
                        failed(&mut failures, source, backend.now());
                    }
                }
                // An obsolete completion is dropped here, on the worker.
            }
            Work::Wait { revision, until } => {
                let mailbox = shared.mailbox.lock().unwrap();
                if mailbox.closed || mailbox.revision != revision {
                    continue;
                }
                if let Some(until) = until {
                    let delay = until.saturating_duration_since(backend.now());
                    drop(shared.changed.wait_timeout(mailbox, delay).unwrap());
                } else {
                    drop(shared.changed.wait(mailbox).unwrap());
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use airbridge_core::MediaPlayback;
    use std::sync::{
        atomic::{AtomicU64, Ordering},
        mpsc::{self, Receiver, Sender},
    };

    const WAIT: Duration = Duration::from_secs(5);

    #[derive(Default)]
    struct Gate {
        open: Mutex<bool>,
        changed: Condvar,
    }

    impl Gate {
        fn wait(&self) {
            drop(self.changed.wait_while(self.open.lock().unwrap(), |open| !*open).unwrap());
        }

        fn release(&self) {
            *self.open.lock().unwrap() = true;
            self.changed.notify_all();
        }
    }

    struct Release(Arc<Gate>);

    impl Drop for Release {
        fn drop(&mut self) {
            self.0.release();
        }
    }

    #[derive(Debug, PartialEq)]
    enum Event {
        Create(u8, thread::ThreadId),
        Retire(u8, thread::ThreadId),
        Removed(u8, thread::ThreadId),
    }

    struct File {
        id: u8,
        uri: String,
        events: Sender<Event>,
        cleanup: Option<Arc<Gate>>,
    }

    impl Artifact for File {
        fn uri(&self) -> &str {
            &self.uri
        }
    }

    impl Drop for File {
        fn drop(&mut self) {
            let thread = thread::current().id();
            let _ = self.events.send(Event::Retire(self.id, thread));
            if let Some(gate) = &self.cleanup {
                gate.wait();
            }
            let _ = self.events.send(Event::Removed(self.id, thread));
        }
    }

    struct TestBackend {
        events: Sender<Event>,
        create: Option<(u8, Arc<Gate>)>,
        cleanup: Option<(u8, Arc<Gate>)>,
        fail_once: Option<u8>,
        origin: Instant,
        elapsed_ms: Arc<AtomicU64>,
    }

    impl Backend for TestBackend {
        type File = File;

        fn cache(&mut self, bytes: &[u8]) -> Option<File> {
            let id = bytes[0];
            let _ = self.events.send(Event::Create(id, thread::current().id()));
            if let Some((blocked, gate)) = &self.create {
                if *blocked == id {
                    gate.wait();
                }
            }
            if self.fail_once == Some(id) {
                self.fail_once = None;
                return None;
            }
            Some(File {
                id,
                uri: format!("file:///test/{id}"),
                events: self.events.clone(),
                cleanup: self.cleanup.as_ref().and_then(|(blocked, gate)| {
                    (*blocked == id).then(|| Arc::clone(gate))
                }),
            })
        }

        fn now(&self) -> Instant {
            self.origin + Duration::from_millis(self.elapsed_ms.load(Ordering::Acquire))
        }
    }

    fn backend() -> (TestBackend, Receiver<Event>) {
        let (events, receive) = mpsc::channel();
        (
            TestBackend {
                events,
                create: None,
                cleanup: None,
                fail_once: None,
                origin: Instant::now(),
                elapsed_ms: Arc::new(AtomicU64::new(0)),
            },
            receive,
        )
    }

    fn player(id: u32) -> MediaPlayer {
        MediaPlayer {
            id,
            name: "Player".into(),
            title: Some("Track".into()),
            artist: None,
            playback: MediaPlayback::Playing,
            can_play: true,
            can_pause: true,
            can_next: false,
            can_previous: false,
            can_seek_backward: false,
            can_seek_forward: false,
            can_rewind: false,
            can_fast_forward: false,
            position_ms: Some(0),
            duration_ms: Some(60_000),
            seek_token: Some(1),
        }
    }

    fn source(owner: u64, player: &MediaPlayer, id: u8) -> Source {
        Source::new(owner, player, Arc::from([id]))
    }

    fn published(cache: &mut ArtworkCache, source: &Source) {
        let mailbox = cache.shared.mailbox.lock().unwrap();
        let (mailbox, timed) = cache
            .shared
            .changed
            .wait_timeout_while(mailbox, WAIT, |mailbox| {
                !mailbox.ready.iter().any(|ready| ready.source == *source)
            })
            .unwrap();
        assert!(!timed.timed_out(), "cache did not publish the requested identity");
        drop(mailbox);
        cache.set_leases(cache.leased.clone());
    }

    fn event(events: &Receiver<Event>) -> Event {
        events.recv_timeout(WAIT).expect("worker event")
    }

    fn created(events: &Receiver<Event>, id: u8) -> thread::ThreadId {
        let Event::Create(actual, worker) = event(events) else {
            panic!("expected creation");
        };
        assert_eq!(actual, id);
        assert_ne!(worker, thread::current().id());
        worker
    }

    #[test]
    fn blocked_creation_coalesces_to_latest_owner_and_source() {
        let (mut backend, events) = backend();
        let gate = Arc::new(Gate::default());
        let _release = Release(Arc::clone(&gate));
        backend.create = Some((1, Arc::clone(&gate)));
        let mut cache = ArtworkCache::with_backend(backend);
        let player = player(7);
        let first = source(1, &player, 1);
        cache.update(vec![first], vec![]);
        let worker = created(&events, 1);
        cache.update(vec![source(1, &player, 2)], vec![]);
        let latest = source(2, &player, 3);
        cache.update(vec![latest.clone()], vec![]);
        assert!(cache.uri(1, &player).is_none());
        assert!(cache.uri(2, &player).is_none());
        assert_eq!(cache.shared.mailbox.lock().unwrap().desired.len(), 1);
        gate.release();
        assert_eq!(event(&events), Event::Retire(1, worker));
        assert_eq!(event(&events), Event::Removed(1, worker));
        assert_eq!(created(&events, 3), worker);
        published(&mut cache, &latest);
        assert_eq!(cache.uri(2, &player), Some("file:///test/3"));
        assert!(cache.uri(1, &player).is_none());
        drop(cache);
        assert_eq!(event(&events), Event::Retire(3, worker));
        assert_eq!(event(&events), Event::Removed(3, worker));
    }

    #[test]
    fn unchanged_playhead_does_not_supersede_blocked_creation() {
        let (mut backend, events) = backend();
        let gate = Arc::new(Gate::default());
        let _release = Release(Arc::clone(&gate));
        backend.create = Some((1, Arc::clone(&gate)));
        let mut cache = ArtworkCache::with_backend(backend);
        let mut player = player(7);
        let first = source(1, &player, 1);
        cache.update(vec![first.clone()], vec![]);
        let worker = created(&events, 1);
        let revision = cache.shared.mailbox.lock().unwrap().revision;
        for position in [10, 20, 30] {
            player.position_ms = Some(position);
            cache.update(vec![Source::new(1, &player, Arc::clone(&first.bytes))], vec![]);
        }
        assert_eq!(cache.shared.mailbox.lock().unwrap().revision, revision);
        gate.release();
        published(&mut cache, &first);
        assert_eq!(cache.uri(1, &player), Some("file:///test/1"));
        player.seek_token = Some(2);
        assert!(cache.uri(1, &player).is_none());
        drop(cache);
        assert_eq!(event(&events), Event::Retire(1, worker));
        assert_eq!(event(&events), Event::Removed(1, worker));
    }

    #[test]
    fn current_seek_token_reuses_the_completed_cover_without_new_file_work() {
        let (backend, events) = backend();
        let mut cache = ArtworkCache::with_backend(backend);
        let old_player = player(7);
        let first = source(1, &old_player, 1);
        cache.update(vec![first.clone()], vec![]);
        let worker = created(&events, 1);
        published(&mut cache, &first);
        let uri = cache.uri(1, &old_player).unwrap().to_owned();
        let mut current = old_player.clone();
        current.seek_token = Some(2);
        current.position_ms = Some(20_000);
        let next = Source::new(1, &current, Arc::clone(&first.bytes));
        cache.update(vec![next.clone()], vec![]);
        // A fresh source lookup validates reuse immediately, without another write.
        assert_eq!(cache.uri(1, &current), Some(uri.as_str()));
        assert!(cache.uri(1, &old_player).is_none());
        published(&mut cache, &next);
        assert_eq!(cache.uri(1, &current), Some(uri.as_str()));
        assert!(events.try_recv().is_err());
        assert!(cache.shutdown(WAIT));
        assert_eq!(event(&events), Event::Retire(1, worker));
        assert_eq!(event(&events), Event::Removed(1, worker));
    }

    #[test]
    fn displayed_uri_survives_failed_send_and_cleanup_never_holds_mailbox() {
        let (mut backend, events) = backend();
        let gate = Arc::new(Gate::default());
        let _release = Release(Arc::clone(&gate));
        backend.cleanup = Some((1, Arc::clone(&gate)));
        let mut cache = ArtworkCache::with_backend(backend);
        let player = player(7);
        let first = source(1, &player, 1);
        cache.update(vec![first.clone()], vec![]);
        let worker = created(&events, 1);
        published(&mut cache, &first);
        let old_uri = cache.uri(1, &player).unwrap().to_owned();
        let next = source(1, &player, 2);
        cache.update(vec![next.clone()], vec![old_uri.clone()]);
        assert_eq!(created(&events, 2), worker);
        published(&mut cache, &next);
        // A failed helper send keeps its last presentation's lease.
        cache.set_leases(vec![old_uri]);
        assert!(events.try_recv().is_err());
        cache.set_leases(vec!["file:///test/2".into()]);
        assert_eq!(event(&events), Event::Retire(1, worker));
        // Removal is blocked; new requests and shutdown still acquire the mailbox.
        cache.update(vec![], vec![]);
        assert!(cache.uri(1, &player).is_none());
        drop(cache);
        gate.release();
        assert_eq!(event(&events), Event::Removed(1, worker));
        assert_eq!(event(&events), Event::Retire(2, worker));
        assert_eq!(event(&events), Event::Removed(2, worker));
    }

    #[test]
    fn failed_source_has_backoff_and_other_sources_can_progress() {
        let (mut backend, events) = backend();
        backend.fail_once = Some(1);
        let clock = Arc::clone(&backend.elapsed_ms);
        let mut cache = ArtworkCache::with_backend(backend);
        let mut first_player = player(1);
        let mut first = source(1, &first_player, 1);
        let second = source(1, &player(2), 2);
        cache.update(vec![first.clone(), second.clone()], vec![]);
        let worker = created(&events, 1);
        assert_eq!(created(&events, 2), worker);
        published(&mut cache, &second);
        assert!(cache.uri(1, &first_player).is_none());
        clock.store(999, Ordering::Release);
        first_player.seek_token = Some(2);
        first = Source::new(1, &first_player, Arc::clone(&first.bytes));
        let third = source(1, &player(3), 3);
        cache.update(vec![first.clone(), second.clone(), third.clone()], vec![]);
        assert_eq!(created(&events, 3), worker);
        published(&mut cache, &third);
        assert!(cache.uri(1, &first_player).is_none());
        clock.store(1000, Ordering::Release);
        {
            let mut mailbox = cache.shared.mailbox.lock().unwrap();
            mailbox.revision = mailbox.revision.wrapping_add(1);
        }
        cache.shared.changed.notify_all();
        assert_eq!(created(&events, 1), worker);
        published(&mut cache, &first);
        assert_eq!(cache.uri(1, &first_player), Some("file:///test/1"));
        drop(cache);
    }

    #[test]
    fn final_shutdown_acknowledges_completed_worker_cleanup() {
        let (backend, events) = backend();
        let mut cache = ArtworkCache::with_backend(backend);
        let cover = source(1, &player(1), 1);
        cache.update(vec![cover.clone()], vec![]);
        let worker = created(&events, 1);
        published(&mut cache, &cover);
        assert!(cache.shutdown(WAIT));
        assert_eq!(event(&events), Event::Retire(1, worker));
        assert_eq!(event(&events), Event::Removed(1, worker));
    }

    #[test]
    fn empty_cache_never_starts_a_worker_and_shutdown_is_complete() {
        let mut cache = ArtworkCache::default();
        assert!(cache.start.is_some());
        cache.update(vec![], vec![]);
        assert!(cache.start.is_some());
        assert!(cache.shutdown(Duration::ZERO));
    }

    #[test]
    fn source_and_lease_mailboxes_have_the_protocol_player_bound() {
        let (mut backend, events) = backend();
        let gate = Arc::new(Gate::default());
        let _release = Release(Arc::clone(&gate));
        backend.create = Some((1, Arc::clone(&gate)));
        let mut cache = ArtworkCache::with_backend(backend);
        cache.update(vec![source(1, &player(1), 1)], vec![]);
        created(&events, 1);
        cache.update(
            (1..100).map(|id| source(1, &player(id), id as u8)).collect(),
            (1..100).map(|id| format!("file:///test/{id}")).collect(),
        );
        let mailbox = cache.shared.mailbox.lock().unwrap();
        assert_eq!(mailbox.desired.len(), MAX_MEDIA_PLAYERS);
        assert_eq!(mailbox.leased.len(), MAX_MEDIA_PLAYERS);
        drop(mailbox);
        drop(cache);
        gate.release();
    }
}
