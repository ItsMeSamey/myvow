//! One Engine-owned worker owns every desktop media helper process.
use std::{
    io,
    net::Shutdown,
    os::{fd::{FromRawFd, OwnedFd}, unix::net::UnixDatagram},
    process::{Child, Command, Stdio},
    sync::{atomic::{AtomicBool, Ordering}, Arc, Condvar, Mutex},
    thread,
    time::{Duration, Instant},
};

const RETRY: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(100);
const RETIRE_GRACE: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Scope { owner: u64, generation: u64 }
#[derive(Clone)]
struct Ready { scope: Scope, channel: Arc<UnixDatagram> }
#[derive(Clone)]
struct Invalidated { channel: Arc<UnixDatagram>, retry_scope: Scope }
#[derive(Default)]
struct Mailbox {
    desired: Option<Scope>,
    ready: Option<Ready>,
    invalidated: Option<Invalidated>,
    generation: u64,
    revision: u64,
    done: bool,
}
impl Mailbox {
    fn next_scope(&mut self, owner: u64) -> Scope {
        self.generation = self.generation.wrapping_add(1);
        Scope { owner, generation: self.generation }
    }
}
#[derive(Default)]
struct Shared {
    mailbox: Mutex<Mailbox>,
    changed: Condvar,
    closing: AtomicBool,
}

pub(crate) struct HelperLifecycle {
    shared: Arc<Shared>,
    start: Option<Box<dyn FnOnce(Arc<Shared>) + Send>>,
}
impl Default for HelperLifecycle {
    fn default() -> Self { Self::with_backend(Factory(open)) }
}
impl HelperLifecycle {
    fn with_backend<B: Backend>(backend: B) -> Self {
        let start = Box::new(move |shared: Arc<Shared>| {
            let worker_shared = Arc::clone(&shared);
            if thread::Builder::new().name("vow-media-helper".into())
                .spawn(move || run(worker_shared, backend)).is_err()
            {
                shared.closing.store(true, Ordering::Release);
                shared.mailbox.lock().unwrap().done = true;
                shared.changed.notify_all();
            }
        });
        Self { shared: Arc::new(Shared::default()), start: Some(start) }
    }
    #[cfg(test)]
    pub(crate) fn with_start(
        start: impl FnMut() -> io::Result<(Child, UnixDatagram)> + Send + 'static,
    ) -> Self { Self::with_backend(Factory(start)) }

    /// Unchanged polling preserves pending startup, invalidation, and backoff.
    pub(crate) fn request(&mut self, owner: Option<u64>) -> Option<Arc<UnixDatagram>> {
        if self.shared.closing.load(Ordering::Acquire) { return None; }
        let (channel, changed) = {
            let mut mailbox = self.shared.mailbox.lock().unwrap();
            let changed = mailbox.desired.map(|scope| scope.owner) != owner;
            if changed {
                mailbox.desired = owner.map(|owner| mailbox.next_scope(owner));
                mailbox.ready = None;
                mailbox.invalidated = None;
                mailbox.revision = mailbox.revision.wrapping_add(1);
            }
            let channel = mailbox.ready.as_ref()
                .filter(|ready| Some(ready.scope) == mailbox.desired)
                .map(|ready| Arc::clone(&ready.channel));
            (channel, changed)
        };
        if changed { self.shared.changed.notify_all(); }
        if owner.is_some() {
            if let Some(start) = self.start.take() { start(Arc::clone(&self.shared)); }
        }
        channel
    }

    pub(crate) fn is_current(&self, owner: u64, channel: &Arc<UnixDatagram>) -> bool {
        let mailbox = self.shared.mailbox.lock().unwrap();
        !self.shared.closing.load(Ordering::Acquire)
            && mailbox.ready.as_ref().is_some_and(|ready| {
                Some(ready.scope) == mailbox.desired && ready.scope.owner == owner
                    && Arc::ptr_eq(&ready.channel, channel)
            })
    }

    pub(crate) fn invalidate(&mut self, owner: u64, channel: &Arc<UnixDatagram>) {
        {
            let mut mailbox = self.shared.mailbox.lock().unwrap();
            let current = mailbox.ready.as_ref().is_some_and(|ready| {
                ready.scope.owner == owner && Arc::ptr_eq(&ready.channel, channel)
            });
            if !current { return; }
            let retry_scope = mailbox.next_scope(owner);
            mailbox.desired = Some(retry_scope);
            mailbox.invalidated = Some(Invalidated {
                channel: Arc::clone(channel), retry_scope,
            });
            mailbox.ready = None;
            mailbox.revision = mailbox.revision.wrapping_add(1);
        }
        self.shared.changed.notify_all();
    }
    fn close(&mut self) {
        let unstarted = self.start.take().is_some();
        self.shared.closing.store(true, Ordering::Release);
        {
            let mut mailbox = self.shared.mailbox.lock().unwrap();
            mailbox.desired = None;
            mailbox.ready = None;
            mailbox.invalidated = None;
            mailbox.done |= unstarted;
            mailbox.revision = mailbox.revision.wrapping_add(1);
        }
        self.shared.changed.notify_all();
    }
    /// Final daemon exit only; an unfinished OS operation reports a timeout.
    pub(crate) fn shutdown(&mut self, timeout: Duration) -> bool {
        self.close();
        let mailbox = self.shared.mailbox.lock().unwrap();
        let (mailbox, _) = self.shared.changed
            .wait_timeout_while(mailbox, timeout, |mailbox| !mailbox.done).unwrap();
        mailbox.done
    }
}
impl Drop for HelperLifecycle {
    fn drop(&mut self) { self.close(); }
}

fn open() -> io::Result<(Child, UnixDatagram)> {
    let mut fds = [-1; 2];
    if unsafe {
        libc::socketpair(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC,
            0, fds.as_mut_ptr())
    } < 0 { return Err(io::Error::last_os_error()); }
    let channel = unsafe { UnixDatagram::from_raw_fd(fds[0]) };
    let input = unsafe { OwnedFd::from_raw_fd(fds[1]) };
    channel.set_nonblocking(true)?;
    let child = Command::new(std::env::current_exe()?)
        .arg("--desktop-media-session").stdin(input).stdout(Stdio::null()).spawn()?;
    Ok((child, channel))
}

/// Worker-local guard: Child::drop alone does not terminate or reap a helper.
struct ManagedChild {
    child: Option<Child>,
    retire_deadline: Option<Instant>,
}
impl Drop for ManagedChild {
    fn drop(&mut self) {
        if let Some(child) = &mut self.child {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}
trait Backend: Send + 'static {
    type Process;
    fn start(&mut self, owner: u64) -> io::Result<(Self::Process, UnixDatagram)>;
    fn exited(&mut self, process: &mut Self::Process) -> bool;
    /// False retains ownership and prevents any replacement from starting.
    fn retire(&mut self, process: &mut Self::Process, channel: &UnixDatagram,
        closing: &AtomicBool) -> bool;
    fn now(&self) -> Instant { Instant::now() }
}
struct Factory<F>(F);
impl<F> Backend for Factory<F>
where F: FnMut() -> io::Result<(Child, UnixDatagram)> + Send + 'static,
{
    type Process = ManagedChild;
    fn start(&mut self, _: u64) -> io::Result<(ManagedChild, UnixDatagram)> {
        let (child, channel) = self.0()?;
        Ok((ManagedChild { child: Some(child), retire_deadline: None }, channel))
    }
    fn exited(&mut self, process: &mut ManagedChild) -> bool {
        !matches!(process.child.as_mut().unwrap().try_wait(), Ok(None))
    }
    fn retire(&mut self, process: &mut ManagedChild, channel: &UnixDatagram,
        closing: &AtomicBool) -> bool
    {
        // Daemon clones may remain alive. Dropping a single Arc is not EOF.
        let _ = channel.shutdown(Shutdown::Write);
        let deadline = *process.retire_deadline.get_or_insert_with(|| Instant::now() + RETIRE_GRACE);
        let child = process.child.as_mut().unwrap();
        loop {
            match child.try_wait() {
                Ok(Some(_)) => { process.child.take(); return true; }
                _ if closing.load(Ordering::Acquire) || Instant::now() >= deadline => break,
                _ => thread::sleep(Duration::from_millis(20)),
            }
        }
        // Shutdown interrupts the grace; all process calls still stay here.
        let _ = child.kill();
        if child.wait().is_ok() {
            process.child.take();
            true
        } else {
            // Keep the handle after an indeterminate reap; do not start another.
            false
        }
    }
}
struct Active<P> {
    scope: Scope,
    process: P,
    channel: Arc<UnixDatagram>,
    retiring: bool,
    retry_scope: Option<Scope>,
}
fn withdraw(shared: &Shared, channel: &Arc<UnixDatagram>) -> Option<Scope> {
    let mut mailbox = shared.mailbox.lock().unwrap();
    if mailbox.ready.as_ref().is_some_and(|ready| Arc::ptr_eq(&ready.channel, channel)) {
        mailbox.ready = None;
    }
    if mailbox.invalidated.as_ref().is_some_and(|bad| Arc::ptr_eq(&bad.channel, channel)) {
        mailbox.invalidated.take().map(|bad| bad.retry_scope)
    } else { None }
}
fn wait(shared: &Shared, revision: u64, delay: Option<Duration>) {
    let mailbox = shared.mailbox.lock().unwrap();
    if shared.closing.load(Ordering::Acquire) || mailbox.revision != revision { return; }
    if let Some(delay) = delay {
        drop(shared.changed.wait_timeout(mailbox, delay).unwrap());
    } else {
        drop(shared.changed.wait(mailbox).unwrap());
    }
}
fn run<B: Backend>(shared: Arc<Shared>, mut backend: B) {
    let mut active: Option<Active<B::Process>> = None;
    let mut retry: Option<(Scope, Instant)> = None;
    loop {
        let (desired, revision, invalidated) = {
            let mailbox = shared.mailbox.lock().unwrap();
            (mailbox.desired, mailbox.revision, mailbox.invalidated.clone())
        };
        let closing = shared.closing.load(Ordering::Acquire);
        if let Some(current) = &mut active {
            if !current.retiring {
                let invalidated = invalidated.filter(|bad| Arc::ptr_eq(&bad.channel, &current.channel));
                let expired = !closing && Some(current.scope) == desired && invalidated.is_none()
                    && backend.exited(&mut current.process);
                if closing || Some(current.scope) != desired || invalidated.is_some() || expired {
                    current.retiring = true;
                    current.retry_scope = invalidated.map(|bad| bad.retry_scope)
                        .or_else(|| expired.then_some(current.scope));
                    current.retry_scope = withdraw(&shared, &current.channel).or(current.retry_scope);
                }
            }
            if current.retiring {
                if backend.retire(&mut current.process, &current.channel, &shared.closing) {
                    let current = active.take().unwrap();
                    retry = current.retry_scope.map(|scope| (scope, backend.now() + RETRY));
                    drop(current);
                } else {
                    // A failed reap must neither spin nor release process ownership.
                    let mailbox = shared.mailbox.lock().unwrap();
                    drop(shared.changed.wait_timeout(mailbox, POLL).unwrap());
                }
            } else {
                wait(&shared, revision, Some(POLL));
            }
            continue;
        }
        if closing {
            drop(backend);
            shared.mailbox.lock().unwrap().done = true;
            shared.changed.notify_all();
            return;
        }
        let Some(scope) = desired else {
            retry = None;
            wait(&shared, revision, None);
            continue;
        };
        if let Some((failed, until)) = retry {
            if failed == scope && backend.now() < until {
                wait(&shared, revision, Some(until.saturating_duration_since(backend.now())));
                continue;
            }
        }
        match backend.start(scope.owner) {
            Ok((process, channel)) => {
                let usable = channel.set_nonblocking(true).is_ok();
                let channel = Arc::new(channel);
                active = Some(Active {
                    scope, process, channel: Arc::clone(&channel),
                    retiring: !usable, retry_scope: (!usable).then_some(scope),
                });
                {
                    let mut mailbox = shared.mailbox.lock().unwrap();
                    if usable && !shared.closing.load(Ordering::Acquire)
                        && mailbox.desired == Some(scope)
                    {
                        mailbox.ready = Some(Ready { scope, channel });
                    }
                }
                retry = None;
                shared.changed.notify_all();
            }
            Err(_) => {
                // Time spent launching does not consume the failure backoff.
                retry = Some((scope, backend.now() + RETRY));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{atomic::{AtomicU64, AtomicUsize}, mpsc::{self, Receiver, Sender}};
    const WAIT: Duration = Duration::from_secs(5);
    #[derive(Default)]
    struct Gate { open: Mutex<bool>, wake: Condvar }
    impl Gate {
        fn wait(&self) { drop(self.wake.wait_while(self.open.lock().unwrap(), |open| !*open).unwrap()); }
        fn release(&self) { *self.open.lock().unwrap() = true; self.wake.notify_all(); }
    }
    struct Release(Arc<Gate>);
    impl Drop for Release { fn drop(&mut self) { self.0.release(); } }
    #[derive(Debug, PartialEq)]
    enum Event { Start(u64, thread::ThreadId), Retire(u64, thread::ThreadId), Dropped(u64, thread::ThreadId) }
    struct Process {
        owner: u64,
        events: Sender<Event>,
        live: Arc<AtomicUsize>,
        retirement_reported: bool,
        _peer: UnixDatagram,
    }
    impl Drop for Process {
        fn drop(&mut self) {
            self.live.fetch_sub(1, Ordering::AcqRel);
            let _ = self.events.send(Event::Dropped(self.owner, thread::current().id()));
        }
    }
    struct Fake {
        events: Sender<Event>,
        launch_gate: Option<(u64, Arc<Gate>)>,
        retire_gate: Option<(u64, Arc<Gate>)>,
        allow_retire: Arc<AtomicBool>,
        exit_owner: Arc<AtomicU64>,
        live: Arc<AtomicUsize>,
        peak: Arc<AtomicUsize>,
        clock: Arc<AtomicU64>,
        origin: Instant,
    }
    impl Backend for Fake {
        type Process = Process;
        fn start(&mut self, owner: u64) -> io::Result<(Process, UnixDatagram)> {
            let _ = self.events.send(Event::Start(owner, thread::current().id()));
            if let Some((blocked, gate)) = &self.launch_gate {
                if *blocked == owner { gate.wait(); }
            }
            let (channel, peer) = UnixDatagram::pair()?;
            let live = self.live.fetch_add(1, Ordering::AcqRel) + 1;
            self.peak.fetch_max(live, Ordering::AcqRel);
            Ok((Process { owner, events: self.events.clone(), live: Arc::clone(&self.live),
                retirement_reported: false, _peer: peer }, channel))
        }
        fn exited(&mut self, process: &mut Process) -> bool {
            self.exit_owner.load(Ordering::Acquire) == process.owner
        }
        fn retire(&mut self, process: &mut Process, channel: &UnixDatagram, _: &AtomicBool) -> bool {
            let _ = channel.shutdown(Shutdown::Write);
            if !process.retirement_reported {
                process.retirement_reported = true;
                let _ = self.events.send(Event::Retire(process.owner, thread::current().id()));
                if let Some((blocked, gate)) = &self.retire_gate {
                    if *blocked == process.owner { gate.wait(); }
                }
            }
            self.allow_retire.load(Ordering::Acquire)
        }
        fn now(&self) -> Instant {
            self.origin + Duration::from_millis(self.clock.load(Ordering::Acquire))
        }
    }
    fn fake() -> (Fake, Receiver<Event>) {
        let (events, receive) = mpsc::channel();
        (Fake {
            events, launch_gate: None, retire_gate: None,
            allow_retire: Arc::new(AtomicBool::new(true)), exit_owner: Arc::new(AtomicU64::new(0)),
            live: Arc::new(AtomicUsize::new(0)), peak: Arc::new(AtomicUsize::new(0)),
            clock: Arc::new(AtomicU64::new(0)), origin: Instant::now(),
        }, receive)
    }
    fn event(events: &Receiver<Event>) -> Event { events.recv_timeout(WAIT).expect("worker event") }
    fn started(events: &Receiver<Event>, owner: u64) -> thread::ThreadId {
        let Event::Start(actual, worker) = event(events) else { panic!("expected startup"); };
        assert_eq!(actual, owner);
        assert_ne!(worker, thread::current().id());
        worker
    }
    fn ready(lifecycle: &mut HelperLifecycle, owner: u64) -> Arc<UnixDatagram> {
        let mailbox = lifecycle.shared.mailbox.lock().unwrap();
        let (mailbox, timed) = lifecycle.shared.changed.wait_timeout_while(mailbox, WAIT, |mailbox| {
            !mailbox.ready.as_ref().is_some_and(|ready| ready.scope.owner == owner
                && Some(ready.scope) == mailbox.desired)
        }).unwrap();
        assert!(!timed.timed_out(), "requested helper was not published");
        drop(mailbox);
        let channel = lifecycle.request(Some(owner)).unwrap();
        assert_eq!(channel.recv(&mut [0; 1]).unwrap_err().kind(), io::ErrorKind::WouldBlock);
        channel
    }
    fn advance(lifecycle: &HelperLifecycle, clock: &AtomicU64, millis: u64) {
        clock.store(millis, Ordering::Release);
        {
            let mut mailbox = lifecycle.shared.mailbox.lock().unwrap();
            mailbox.revision = mailbox.revision.wrapping_add(1);
        }
        lifecycle.shared.changed.notify_all();
    }

    #[test]
    fn startup_withdrawal_and_same_owner_return_retires_the_obsolete_process() {
        let (mut backend, events) = fake();
        let gate = Arc::new(Gate::default());
        let _release = Release(Arc::clone(&gate));
        backend.launch_gate = Some((1, Arc::clone(&gate)));
        let peak = Arc::clone(&backend.peak);
        let mut lifecycle = HelperLifecycle::with_backend(backend);
        assert!(lifecycle.request(Some(1)).is_none());
        let worker = started(&events, 1);
        let original = lifecycle.shared.mailbox.lock().unwrap().desired;
        for _ in 0..4 { assert!(lifecycle.request(Some(1)).is_none()); }
        assert_eq!(lifecycle.shared.mailbox.lock().unwrap().desired, original);
        lifecycle.request(None);
        lifecycle.request(Some(1));
        assert_ne!(lifecycle.shared.mailbox.lock().unwrap().desired, original);
        gate.release();
        assert_eq!(event(&events), Event::Retire(1, worker));
        assert_eq!(event(&events), Event::Dropped(1, worker));
        assert_eq!(started(&events, 1), worker);
        let channel = ready(&mut lifecycle, 1);
        assert!(lifecycle.is_current(1, &channel));
        assert_eq!(peak.load(Ordering::Acquire), 1);
        assert!(lifecycle.shutdown(WAIT));
        assert!(!lifecycle.is_current(1, &channel));
        assert_eq!(event(&events), Event::Retire(1, worker));
        assert_eq!(event(&events), Event::Dropped(1, worker));
    }

    #[test]
    fn blocked_retirement_coalesces_replacements_and_rejects_an_old_handle_error() {
        let (mut backend, events) = fake();
        let gate = Arc::new(Gate::default());
        let _release = Release(Arc::clone(&gate));
        backend.retire_gate = Some((1, Arc::clone(&gate)));
        let peak = Arc::clone(&backend.peak);
        let mut lifecycle = HelperLifecycle::with_backend(backend);
        lifecycle.request(Some(1));
        let worker = started(&events, 1);
        let old = ready(&mut lifecycle, 1);
        assert!(lifecycle.request(Some(2)).is_none());
        assert!(!lifecycle.is_current(1, &old));
        assert_eq!(event(&events), Event::Retire(1, worker));
        assert!(lifecycle.request(Some(4)).is_none());
        assert!(lifecycle.request(Some(3)).is_none());
        gate.release();
        assert_eq!(event(&events), Event::Dropped(1, worker));
        assert_eq!(started(&events, 3), worker);
        let current = ready(&mut lifecycle, 3);
        lifecycle.invalidate(1, &old);
        assert!(lifecycle.is_current(3, &current));
        assert!(Arc::ptr_eq(&lifecycle.request(Some(3)).unwrap(), &current));
        assert_eq!(peak.load(Ordering::Acquire), 1);
        assert!(lifecycle.shutdown(WAIT));
        assert_eq!(event(&events), Event::Retire(3, worker));
        assert_eq!(event(&events), Event::Dropped(3, worker));
    }

    #[test]
    fn indeterminate_retirement_keeps_ownership_until_exit_is_confirmed() {
        let (backend, events) = fake();
        let allow = Arc::clone(&backend.allow_retire);
        allow.store(false, Ordering::Release);
        let peak = Arc::clone(&backend.peak);
        let live = Arc::clone(&backend.live);
        let mut lifecycle = HelperLifecycle::with_backend(backend);
        lifecycle.request(Some(1));
        let worker = started(&events, 1);
        ready(&mut lifecycle, 1);
        lifecycle.request(Some(2));
        assert_eq!(event(&events), Event::Retire(1, worker));
        for _ in 0..4 { assert!(lifecycle.request(Some(2)).is_none()); }
        assert_eq!(live.load(Ordering::Acquire), 1);
        allow.store(true, Ordering::Release);
        lifecycle.shared.changed.notify_all();
        assert_eq!(event(&events), Event::Dropped(1, worker));
        assert_eq!(started(&events, 2), worker);
        ready(&mut lifecycle, 2);
        assert_eq!(peak.load(Ordering::Acquire), 1);
        assert!(lifecycle.shutdown(WAIT));
    }

    #[test]
    fn shutdown_during_blocked_start_waits_for_worker_retirement_acknowledgment() {
        let (mut backend, events) = fake();
        let gate = Arc::new(Gate::default());
        let _release = Release(Arc::clone(&gate));
        backend.launch_gate = Some((1, Arc::clone(&gate)));
        let live = Arc::clone(&backend.live);
        let mut lifecycle = HelperLifecycle::with_backend(backend);
        lifecycle.request(Some(1));
        let worker = started(&events, 1);
        assert!(!lifecycle.shutdown(Duration::ZERO));
        assert!(lifecycle.request(Some(2)).is_none());
        gate.release();
        assert_eq!(event(&events), Event::Retire(1, worker));
        assert_eq!(event(&events), Event::Dropped(1, worker));
        assert!(lifecycle.shutdown(WAIT));
        assert_eq!(live.load(Ordering::Acquire), 0);
    }

    #[test]
    fn shutdown_during_blocked_retirement_does_not_acknowledge_early() {
        let (mut backend, events) = fake();
        let gate = Arc::new(Gate::default());
        let _release = Release(Arc::clone(&gate));
        backend.retire_gate = Some((1, Arc::clone(&gate)));
        let mut lifecycle = HelperLifecycle::with_backend(backend);
        lifecycle.request(Some(1));
        let worker = started(&events, 1);
        let old = ready(&mut lifecycle, 1);
        lifecycle.request(None);
        assert!(!lifecycle.is_current(1, &old));
        assert_eq!(event(&events), Event::Retire(1, worker));
        assert!(!lifecycle.shutdown(Duration::ZERO));
        gate.release();
        assert_eq!(event(&events), Event::Dropped(1, worker));
        assert!(lifecycle.shutdown(WAIT));
    }

    #[test]
    fn invalidation_preserves_backoff_and_old_same_owner_handle_cannot_retire_replacement() {
        let (backend, events) = fake();
        let clock = Arc::clone(&backend.clock);
        let mut lifecycle = HelperLifecycle::with_backend(backend);
        lifecycle.request(Some(1));
        let worker = started(&events, 1);
        let old = ready(&mut lifecycle, 1);
        lifecycle.invalidate(1, &old);
        assert!(!lifecycle.is_current(1, &old));
        let retry_scope = lifecycle.shared.mailbox.lock().unwrap().desired;
        assert_eq!(event(&events), Event::Retire(1, worker));
        assert_eq!(event(&events), Event::Dropped(1, worker));
        for _ in 0..4 { assert!(lifecycle.request(Some(1)).is_none()); }
        assert_eq!(lifecycle.shared.mailbox.lock().unwrap().desired, retry_scope);
        advance(&lifecycle, &clock, 10_000);
        assert_eq!(started(&events, 1), worker);
        let current = ready(&mut lifecycle, 1);
        assert!(!Arc::ptr_eq(&old, &current));
        lifecycle.invalidate(1, &old);
        assert!(lifecycle.is_current(1, &current));
        assert!(lifecycle.shutdown(WAIT));
    }

    #[test]
    fn stable_owner_exit_is_observed_without_another_request() {
        let (backend, events) = fake();
        let exit_owner = Arc::clone(&backend.exit_owner);
        let mut lifecycle = HelperLifecycle::with_backend(backend);
        lifecycle.request(Some(1));
        let worker = started(&events, 1);
        let old = ready(&mut lifecycle, 1);
        exit_owner.store(1, Ordering::Release);
        // The worker's bounded timer, not another UI request, detects this exit.
        assert_eq!(event(&events), Event::Retire(1, worker));
        assert_eq!(event(&events), Event::Dropped(1, worker));
        assert!(!lifecycle.is_current(1, &old));
        assert!(lifecycle.shutdown(WAIT));
    }

    #[test]
    fn withdrawal_consumes_invalidation_arriving_after_an_exit_sample() {
        let mut lifecycle = HelperLifecycle::default();
        let (channel, _peer) = UnixDatagram::pair().unwrap();
        let channel = Arc::new(channel);
        let old_scope = {
            let mut mailbox = lifecycle.shared.mailbox.lock().unwrap();
            let scope = mailbox.next_scope(1);
            mailbox.desired = Some(scope);
            mailbox.ready = Some(Ready { scope, channel: Arc::clone(&channel) });
            scope
        };
        // The worker has already sampled a spontaneous exit under old_scope.
        lifecycle.invalidate(1, &channel);
        let new_scope = lifecycle.shared.mailbox.lock().unwrap().desired.unwrap();
        assert_ne!(old_scope, new_scope);
        let retry = withdraw(&lifecycle.shared, &channel).or(Some(old_scope));
        assert_eq!(retry, Some(new_scope));
        assert!(!lifecycle.is_current(1, &channel));
        assert!(lifecycle.shutdown(Duration::ZERO));
    }

    #[test]
    fn empty_lifecycle_never_launches_and_shutdown_is_already_complete() {
        let mut lifecycle = HelperLifecycle::default();
        assert!(lifecycle.request(None).is_none());
        assert!(lifecycle.start.is_some());
        assert!(lifecycle.shutdown(Duration::ZERO));
    }
}
