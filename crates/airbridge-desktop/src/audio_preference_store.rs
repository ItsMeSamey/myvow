//! Bounded persistence for the per-peer audio preferences.
//!
//! The daemon owns `desired` and `persisted`. A single lazy worker receives an
//! immutable map and performs file I/O; it never calls into a Session or the UI.
//! `poll` is driven by the daemon's existing tick. A successful completion is a
//! durability receipt, not permission to apply it to an old peer/session.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError},
        Arc,
    },
    thread,
};

use serde::{de::DeserializeOwned, Serialize};

pub(crate) const MAX_PREFERENCE_BYTES: usize = 64 * 1024;

type Values<T> = BTreeMap<String, T>;
type WriteMap<T> = dyn Fn(&Values<T>) -> io::Result<()> + Send + Sync + 'static;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StoreStatus {
    Idle,
    Pending,
    Failed,
}

/// A completed persistence attempt. `generation` identifies desired state;
/// `attempt` distinguishes explicit retries of that same state.
pub(crate) struct WriteCompletion<T> {
    pub(crate) generation: u64,
    pub(crate) attempt: u64,
    pub(crate) values: Arc<Values<T>>,
    pub(crate) result: io::Result<()>,
}

struct WriteRequest<T> {
    generation: u64,
    attempt: u64,
    values: Arc<Values<T>>,
}

impl<T> Clone for WriteRequest<T> {
    fn clone(&self) -> Self {
        Self {
            generation: self.generation,
            attempt: self.attempt,
            values: Arc::clone(&self.values),
        }
    }
}

impl<T> WriteRequest<T> {
    fn complete(self, result: io::Result<()>) -> WriteCompletion<T> {
        WriteCompletion {
            generation: self.generation,
            attempt: self.attempt,
            values: self.values,
            result,
        }
    }
}

struct Worker<T> {
    requests: SyncSender<WriteRequest<T>>,
    completions: Receiver<WriteCompletion<T>>,
}

impl<T: Send + Sync + 'static> Worker<T> {
    fn start(write: Arc<WriteMap<T>>) -> io::Result<Self> {
        let (requests, incoming) = mpsc::sync_channel::<WriteRequest<T>>(1);
        let (completed, completions) = mpsc::sync_channel(1);
        thread::Builder::new()
            .name("vow-audio-pref-save".into())
            .spawn(move || {
                for request in incoming {
                    let result = write(&request.values);
                    if completed.send(request.complete(result)).is_err() {
                        return;
                    }
                }
            })?;
        Ok(Self {
            requests,
            completions,
        })
    }
}

pub(crate) struct PreferenceStore<T> {
    persisted: Arc<Values<T>>,
    backing_confirmed: bool,
    uncertain_peers: BTreeSet<String>,
    receipt_mismatch: bool,
    desired: Arc<Values<T>>,
    persisted_generation: u64,
    desired_generation: u64,
    last_attempt: u64,
    in_flight: Option<WriteRequest<T>>,
    pending_completion: Option<WriteCompletion<T>>,
    failed_generation: Option<u64>,
    worker: Option<Worker<T>>,
    write: Arc<WriteMap<T>>,
}

impl<T: Clone + Eq + Serialize + Send + Sync + 'static> Default for PreferenceStore<T> {
    fn default() -> Self {
        Self::from_values(None, BTreeMap::new())
    }
}

impl<T: Clone + Eq + Serialize + Send + Sync + 'static> PreferenceStore<T> {
    /// An absent path is useful for an in-memory daemon/test. Its state still
    /// advances only through `poll`, just like an on-disk completion.
    pub(crate) fn from_values(path: Option<PathBuf>, values: Values<T>) -> Self {
        let write: Arc<WriteMap<T>> = match path {
            Some(path) => Arc::new(move |values| write_atomic(&path, values)),
            None => Arc::new(|_| Ok(())),
        };
        Self::with_writer(values, write)
    }

    fn with_writer(values: Values<T>, write: Arc<WriteMap<T>>) -> Self {
        let values = Arc::new(values);
        Self {
            persisted: Arc::clone(&values),
            backing_confirmed: true,
            uncertain_peers: BTreeSet::new(),
            receipt_mismatch: false,
            desired: values,
            persisted_generation: 0,
            desired_generation: 0,
            last_attempt: 0,
            in_flight: None,
            pending_completion: None,
            failed_generation: None,
            worker: None,
            write,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_test_writer(
        values: BTreeMap<String, T>,
        write: Arc<dyn Fn(&BTreeMap<String, T>) -> io::Result<()> + Send + Sync>,
    ) -> Self {
        Self::with_writer(values, write)
    }

    pub(crate) fn load(path: PathBuf) -> io::Result<Self>
    where
        T: DeserializeOwned,
    {
        let values = read_values(&path)?;
        Ok(Self::from_values(Some(path), values))
    }

    pub(crate) fn persisted(&self) -> &Values<T> {
        &self.persisted
    }

    /// A failed attempt can have replaced the file before directory fsync
    /// failed. `persisted` then means the last successful receipt, not proof
    /// that those bytes are still the file's current durable contents.
    pub(crate) fn backing_confirmed(&self) -> bool {
        self.backing_confirmed
    }

    /// A whole-map write can leave either the old or new snapshot on disk.
    /// A peer's entry remains confirmed if both snapshots have the same entry,
    /// including its presence, and no earlier unconfirmed write changed it.
    pub(crate) fn peer_backing_confirmed(&self, peer_id: &str) -> bool {
        !self.receipt_mismatch && !self.uncertain_peers.contains(peer_id)
    }

    pub(crate) fn desired(&self) -> &Values<T> {
        &self.desired
    }

    pub(crate) fn desired_generation(&self) -> u64 {
        self.desired_generation
    }

    #[cfg(test)]
    pub(crate) fn persisted_generation(&self) -> u64 {
        self.persisted_generation
    }

    pub(crate) fn status(&self) -> StoreStatus {
        if self.in_flight.is_some() {
            StoreStatus::Pending
        } else if self.failed_generation == Some(self.desired_generation) {
            StoreStatus::Failed
        } else {
            StoreStatus::Idle
        }
    }

    /// Coalesce changes while a prior immutable snapshot is being written.
    /// Removing a peer here remains a deletion even when an older save completes.
    pub(crate) fn stage(&mut self, values: Values<T>) -> io::Result<u64> {
        if *self.desired != values {
            let generation = self.desired_generation.checked_add(1).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Preference revision is exhausted.",
                )
            })?;
            self.desired = Arc::new(values);
            self.desired_generation = generation;
            self.start_ready();
        }
        Ok(self.desired_generation)
    }

    /// Retry only after an explicit caller decision. No failed generation spins
    /// in the daemon tick. Newer desired state may supersede a failed generation.
    pub(crate) fn retry(&mut self) {
        self.failed_generation = None;
        self.start_ready();
    }

    /// This is only the store-generation fence. Callers must also check the
    /// current saved peer, live session and native request token before applying
    /// or acknowledging a completion.
    pub(crate) fn is_current_completion(&self, completion: &WriteCompletion<T>) -> bool {
        completion.result.is_ok()
            && self.backing_confirmed
            && completion.generation == self.desired_generation
            && completion.values.as_ref() == self.desired.as_ref()
            && completion.values.as_ref() == self.persisted.as_ref()
    }

    /// Never waits for I/O or a worker. At most one result is consumed per tick.
    pub(crate) fn poll(&mut self) -> Option<WriteCompletion<T>> {
        let mut completion = if let Some(completion) = self.pending_completion.take() {
            completion
        } else {
            match self.worker.as_ref()?.completions.try_recv() {
                Ok(completion) => completion,
                Err(TryRecvError::Empty) => return None,
                Err(TryRecvError::Disconnected) => {
                    self.worker = None;
                    self.in_flight
                        .as_ref()?
                        .clone()
                        .complete(Err(io::Error::new(
                            io::ErrorKind::BrokenPipe,
                            "The preference save worker stopped before confirming the save.",
                        )))
                }
            }
        };
        let matches = self.in_flight.take().is_some_and(|request| {
            request.generation == completion.generation
                && request.attempt == completion.attempt
                && request.values.as_ref() == completion.values.as_ref()
        });
        if !matches {
            self.backing_confirmed = false;
            self.receipt_mismatch = true;
            self.worker = None;
            completion.result = Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "The preference save result did not match its pending snapshot.",
            ));
            self.failed_generation = Some(self.desired_generation);
        } else if completion.result.is_ok() {
            self.persisted = Arc::clone(&completion.values);
            self.uncertain_peers.clear();
            self.receipt_mismatch = false;
            self.backing_confirmed = true;
            self.persisted_generation = completion.generation;
            self.failed_generation = None;
        } else {
            self.backing_confirmed = false;
            self.failed_generation = Some(completion.generation);
        }
        self.start_ready();
        Some(completion)
    }

    fn start_ready(&mut self) {
        if self.in_flight.is_some()
            || self.pending_completion.is_some()
            || self.failed_generation == Some(self.desired_generation)
            || (self.backing_confirmed && self.persisted_generation == self.desired_generation)
        {
            return;
        }
        let Some(attempt) = self.last_attempt.checked_add(1) else {
            // There can be no previous outstanding result here. Preserve a
            // visible failure instead of wrapping the attempt identity.
            let request = WriteRequest {
                generation: self.desired_generation,
                attempt: self.last_attempt,
                values: Arc::clone(&self.desired),
            };
            self.in_flight = Some(request.clone());
            self.pending_completion = Some(request.complete(Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Preference save attempts are exhausted.",
            ))));
            return;
        };
        self.last_attempt = attempt;
        let request = WriteRequest {
            generation: self.desired_generation,
            attempt,
            values: Arc::clone(&self.desired),
        };
        self.in_flight = Some(request.clone());
        if self.backing_confirmed && self.desired.as_ref() == self.persisted.as_ref() {
            // The desired bytes already have a successful durability receipt.
            // Report this on poll, never synchronously from stage.
            self.pending_completion = Some(request.complete(Ok(())));
            return;
        }
        // Once an actual write is admitted, old receipts cannot describe the
        // backing file until the worker confirms which whole snapshot won.
        self.backing_confirmed = false;
        for id in self.persisted.keys().chain(request.values.keys()) {
            if self.persisted.get(id) != request.values.get(id) {
                self.uncertain_peers.insert(id.clone());
            }
        }
        if self.worker.is_none() {
            match Worker::start(Arc::clone(&self.write)) {
                Ok(worker) => self.worker = Some(worker),
                Err(error) => {
                    self.pending_completion = Some(request.complete(Err(error)));
                    return;
                }
            }
        }
        if let Err(error) = self.worker.as_ref().unwrap().requests.try_send(request) {
            let (request, error) = match error {
                TrySendError::Full(request) => (
                    request,
                    io::Error::new(
                        io::ErrorKind::WouldBlock,
                        "The preference save queue is busy.",
                    ),
                ),
                TrySendError::Disconnected(request) => {
                    self.worker = None;
                    (
                        request,
                        io::Error::new(
                            io::ErrorKind::BrokenPipe,
                            "The preference save worker stopped.",
                        ),
                    )
                }
            };
            self.pending_completion = Some(request.complete(Err(error)));
        }
    }
}

fn read_values<T: DeserializeOwned>(path: &Path) -> io::Result<Values<T>> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(error) => return Err(error),
    };
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Saved preferences are not a regular file.",
        ));
    }
    let mut data = Vec::new();
    file.take((MAX_PREFERENCE_BYTES + 1) as u64)
        .read_to_end(&mut data)?;
    if data.len() > MAX_PREFERENCE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Saved preferences are too large.",
        ));
    }
    Ok(serde_json::from_slice(&data)?)
}

struct BoundedJson(Vec<u8>);

impl Write for BoundedJson {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > MAX_PREFERENCE_BYTES.saturating_sub(self.0.len()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Saved preferences are too large.",
            ));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn write_atomic<T: Serialize>(path: &Path, values: &Values<T>) -> io::Result<()> {
    static NEXT_FILE: AtomicU64 = AtomicU64::new(0);
    let mut data = BoundedJson(Vec::new());
    serde_json::to_writer(&mut data, values)?;
    let data = data.0;
    let serial = NEXT_FILE.fetch_add(1, Ordering::Relaxed);
    let temporary = path.with_extension(format!("{}.{}.tmp", std::process::id(), serial));
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)?;
    let result = (|| {
        output.write_all(&data)?;
        output.sync_all()?;
        fs::rename(&temporary, path)?;
        // An error after rename leaves durability unconfirmed. The caller must
        // not acknowledge it merely because new bytes may be readable already.
        let directory = path
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        File::open(directory)?.sync_all()
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        os::unix::fs::PermissionsExt,
        sync::{atomic::AtomicUsize, Mutex},
        time::{Duration, Instant, SystemTime, UNIX_EPOCH},
    };

    fn values(value: u8) -> Values<u8> {
        BTreeMap::from([("phone".to_owned(), value)])
    }

    fn finish<T: Clone + Eq + Serialize + Send + Sync + 'static>(
        store: &mut PreferenceStore<T>,
    ) -> WriteCompletion<T> {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if let Some(completion) = store.poll() {
                return completion;
            }
            assert!(
                Instant::now() < deadline,
                "preference save did not complete"
            );
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn memory_store_is_lazy_and_only_publishes_durability_when_polled() {
        let mut store = PreferenceStore::<u8>::default();
        assert!(store.worker.is_none());
        assert_eq!(store.status(), StoreStatus::Idle);
        let generation = store.stage(values(40)).unwrap();
        assert_eq!(generation, 1);
        assert!(store.persisted().is_empty());
        assert!(!store.backing_confirmed());
        assert_eq!(store.desired(), &values(40));
        assert_eq!(store.status(), StoreStatus::Pending);
        let done = finish(&mut store);
        assert!(done.result.is_ok());
        assert!(store.is_current_completion(&done));
        assert_eq!(store.persisted(), &values(40));
        assert_eq!(store.persisted_generation(), generation);
        assert_eq!(store.stage(values(40)).unwrap(), generation);
        assert_eq!(store.status(), StoreStatus::Idle);
    }

    #[test]
    fn slow_writer_coalesces_intermediate_maps_without_blocking_stage() {
        let writes = Arc::new(Mutex::new(Vec::new()));
        let observed = Arc::clone(&writes);
        let (entered, entering) = mpsc::sync_channel(1);
        let (release, released) = mpsc::sync_channel(1);
        let released = Mutex::new(released);
        let calls = AtomicUsize::new(0);
        let mut store = PreferenceStore::with_writer(
            values(10),
            Arc::new(move |map| {
                if calls.fetch_add(1, Ordering::Relaxed) == 0 {
                    entered.send(()).unwrap();
                    released
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(2))
                        .unwrap();
                }
                observed.lock().unwrap().push(map.clone());
                Ok(())
            }),
        );
        assert_eq!(store.stage(values(20)).unwrap(), 1);
        entering.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(store.stage(values(30)).unwrap(), 2);
        assert_eq!(store.stage(values(40)).unwrap(), 3);
        assert_eq!(store.persisted(), &values(10));
        release.send(()).unwrap();
        let first = finish(&mut store);
        assert_eq!(first.values.as_ref(), &values(20));
        assert!(!store.is_current_completion(&first));
        let latest = finish(&mut store);
        assert!(store.is_current_completion(&latest));
        assert_eq!(store.persisted(), &values(40));
        assert_eq!(*writes.lock().unwrap(), vec![values(20), values(40)]);
    }

    #[test]
    fn failed_generation_requires_retry_and_retry_has_a_new_attempt() {
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&calls);
        let mut store = PreferenceStore::with_writer(
            values(10),
            Arc::new(move |_| {
                if observed.fetch_add(1, Ordering::Relaxed) == 0 {
                    Err(io::Error::other("fixture save failed"))
                } else {
                    Ok(())
                }
            }),
        );
        let generation = store.stage(values(20)).unwrap();
        let failed = finish(&mut store);
        assert_eq!(
            failed.result.unwrap_err().to_string(),
            "fixture save failed"
        );
        assert_eq!(store.persisted(), &values(10));
        assert_eq!(store.status(), StoreStatus::Failed);
        for _ in 0..10 {
            assert!(store.poll().is_none());
        }
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        store.retry();
        let retried = finish(&mut store);
        assert!(retried.result.is_ok());
        assert_eq!(retried.generation, generation);
        assert_ne!(retried.attempt, failed.attempt);
        assert_eq!(store.persisted(), &values(20));
        assert_eq!(store.status(), StoreStatus::Idle);
    }

    #[test]
    fn forgetting_during_a_save_keeps_the_old_completion_stale_and_deletes_last() {
        let saved = Arc::new(Mutex::new(values(10)));
        let observed = Arc::clone(&saved);
        let (entered, entering) = mpsc::sync_channel(1);
        let (release, released) = mpsc::sync_channel(1);
        let released = Mutex::new(released);
        let calls = AtomicUsize::new(0);
        let mut store = PreferenceStore::with_writer(
            values(10),
            Arc::new(move |map| {
                if calls.fetch_add(1, Ordering::Relaxed) == 0 {
                    entered.send(()).unwrap();
                    released
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(2))
                        .unwrap();
                }
                *observed.lock().unwrap() = map.clone();
                Ok(())
            }),
        );
        store.stage(values(20)).unwrap();
        entering.recv_timeout(Duration::from_secs(2)).unwrap();
        let deletion = store.stage(BTreeMap::new()).unwrap();
        release.send(()).unwrap();
        let old = finish(&mut store);
        assert!(old.result.is_ok());
        assert!(!store.is_current_completion(&old));
        assert!(store.desired().is_empty());
        let deleted = finish(&mut store);
        assert!(deleted.result.is_ok());
        assert_eq!(deleted.generation, deletion);
        assert!(store.is_current_completion(&deleted));
        assert!(store.persisted().is_empty());
        assert!(saved.lock().unwrap().is_empty());
    }

    #[test]
    fn mutation_then_failure_requires_a_real_rewrite_before_revert_is_confirmed() {
        let disk = Arc::new(Mutex::new(values(10)));
        let observed = Arc::clone(&disk);
        let writes = Arc::new(AtomicUsize::new(0));
        let calls = Arc::clone(&writes);
        let mut store = PreferenceStore::with_writer(
            values(10),
            Arc::new(move |map| {
                *observed.lock().unwrap() = map.clone();
                if calls.fetch_add(1, Ordering::Relaxed) == 0 {
                    Err(io::Error::other(
                        "fixture directory sync failure after rename",
                    ))
                } else {
                    Ok(())
                }
            }),
        );
        store.stage(values(20)).unwrap();
        assert!(finish(&mut store).result.is_err());
        assert_eq!(*disk.lock().unwrap(), values(20));
        assert_eq!(store.persisted(), &values(10));
        assert!(!store.backing_confirmed());
        let generation = store.stage(values(10)).unwrap();
        assert_ne!(store.persisted_generation(), generation);
        let reverted = finish(&mut store);
        assert!(reverted.result.is_ok());
        assert!(store.is_current_completion(&reverted));
        assert!(store.backing_confirmed());
        assert_eq!(*disk.lock().unwrap(), values(10));
        assert_eq!(writes.load(Ordering::Relaxed), 2);
        assert_eq!(store.persisted_generation(), generation);
        assert_eq!(store.status(), StoreStatus::Idle);
    }

    #[test]
    fn peer_receipts_survive_unrelated_writes_but_not_a_failed_revert() {
        let attempts = AtomicUsize::new(0);
        let mut store = PreferenceStore::with_test_writer(
            BTreeMap::from([("a".into(), 10u8), ("b".into(), 20u8)]),
            Arc::new(move |_| {
                if attempts.fetch_add(1, Ordering::Relaxed) < 2 {
                    Err(io::Error::other("Synthetic directory sync failure"))
                } else {
                    Ok(())
                }
            }),
        );
        store
            .stage(BTreeMap::from([("a".into(), 30), ("b".into(), 20)]))
            .unwrap();
        assert!(!store.peer_backing_confirmed("a"));
        assert!(store.peer_backing_confirmed("b"));
        assert!(finish(&mut store).result.is_err());

        store
            .stage(BTreeMap::from([("a".into(), 10), ("b".into(), 40)]))
            .unwrap();
        assert!(!store.peer_backing_confirmed("a"));
        assert!(!store.peer_backing_confirmed("b"));
        assert!(finish(&mut store).result.is_err());
        assert!(!store.peer_backing_confirmed("a"));
        assert!(!store.peer_backing_confirmed("b"));

        store.retry();
        assert!(finish(&mut store).result.is_ok());
        assert!(store.peer_backing_confirmed("a"));
        assert!(store.peer_backing_confirmed("b"));
    }

    #[test]
    fn generation_and_attempt_overflow_fail_without_wrapping() {
        let mut store = PreferenceStore::<u8>::default();
        store.desired_generation = u64::MAX;
        store.persisted_generation = u64::MAX;
        assert_eq!(
            store.stage(values(10)).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert!(store.desired().is_empty());
        store.desired_generation = 0;
        store.persisted_generation = 0;
        store.last_attempt = u64::MAX;
        store.stage(values(20)).unwrap();
        let failed = store.poll().unwrap();
        assert!(failed.result.is_err());
        assert!(store.worker.is_none());
        assert!(store.persisted().is_empty());
        assert_eq!(store.status(), StoreStatus::Failed);
    }

    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let serial = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "vow-preference-store-{}-{now}-{serial}",
                std::process::id(),
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn file_roundtrip_is_private_and_forget_persists_an_empty_map() {
        let directory = TestDirectory::new();
        let path = directory.0.join("peer-preferences.json");
        let mut store = PreferenceStore::<u8>::load(path.clone()).unwrap();
        store.stage(values(70)).unwrap();
        assert!(finish(&mut store).result.is_ok());
        assert!(store.backing_confirmed());
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            PreferenceStore::<u8>::load(path.clone())
                .unwrap()
                .persisted(),
            &values(70)
        );
        store.stage(BTreeMap::new()).unwrap();
        assert!(finish(&mut store).result.is_ok());
        assert!(PreferenceStore::<u8>::load(path)
            .unwrap()
            .persisted()
            .is_empty());
        assert_eq!(fs::read_dir(&directory.0).unwrap().count(), 1);
    }

    #[test]
    fn oversized_writes_stop_before_creating_a_file_and_oversized_reads_fail() {
        let directory = TestDirectory::new();
        let path = directory.0.join("peer-preferences.json");
        let mut store = PreferenceStore::<String>::load(path.clone()).unwrap();
        store
            .stage(BTreeMap::from([(
                "phone".to_owned(),
                "x".repeat(MAX_PREFERENCE_BYTES),
            )]))
            .unwrap();
        let failed = finish(&mut store);
        assert!(failed.result.is_err());
        assert_eq!(store.status(), StoreStatus::Failed);
        assert!(store.persisted().is_empty());
        assert!(!path.exists());
        assert_eq!(fs::read_dir(&directory.0).unwrap().count(), 0);
        fs::write(&path, vec![b' '; MAX_PREFERENCE_BYTES + 1]).unwrap();
        assert!(PreferenceStore::<String>::load(path).is_err());
    }

    #[test]
    fn a_failed_older_attempt_does_not_block_a_newer_staged_map() {
        let (entered, entering) = mpsc::sync_channel(1);
        let (release, released) = mpsc::sync_channel(1);
        let released = Mutex::new(released);
        let calls = AtomicUsize::new(0);
        let mut store = PreferenceStore::with_writer(
            values(10),
            Arc::new(move |_| {
                if calls.fetch_add(1, Ordering::Relaxed) == 0 {
                    entered.send(()).unwrap();
                    released
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(2))
                        .unwrap();
                    Err(io::Error::other("old attempt failed"))
                } else {
                    Ok(())
                }
            }),
        );
        store.stage(values(20)).unwrap();
        entering.recv_timeout(Duration::from_secs(2)).unwrap();
        let newest = store.stage(values(30)).unwrap();
        release.send(()).unwrap();
        let failed = finish(&mut store);
        assert!(failed.result.is_err());
        assert!(!store.is_current_completion(&failed));
        assert_eq!(store.status(), StoreStatus::Pending);
        let done = finish(&mut store);
        assert!(done.result.is_ok());
        assert_eq!(done.generation, newest);
        assert_eq!(store.persisted(), &values(30));
        assert!(store.backing_confirmed());
    }
}
