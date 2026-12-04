use super::*;
use std::collections::VecDeque;
use std::sync::mpsc::{Sender, Receiver};

struct StopOnDrop<'a>(&'a AtomicBool);

impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

const GUARD: Duration = Duration::from_secs(3);

fn work(
    id: u32,
    owner: &str,
    execute: impl FnOnce() -> MediaControlResult + Send + 'static,
    finished: &Sender<(u32, MediaControlResult)>,
) -> Work<'static> {
    let finished = finished.clone();
    Work {
        key: Key { id, owner: Some(owner.into()) },
        execute: Box::new(execute),
        complete: Box::new(move |result| finished.send((id, result)).unwrap()),
    }
}

fn gated(gate: Receiver<()>) -> impl FnOnce() -> MediaControlResult {
    move || match gate.recv_timeout(GUARD) {
        Ok(()) => MediaControlResult::Applied,
        Err(_) => MediaControlResult::Failed,
    }
}

#[test]
fn healthy_owner_finishes_before_blocked_owner_and_its_next_command() {
    let (finished, done) = mpsc::channel();
    let (release, gate) = mpsc::channel();
    let mut queue = VecDeque::from([
        work(1, "a", gated(gate), &finished),
        work(1, "a", || MediaControlResult::Failed, &finished),
        work(2, "b", || MediaControlResult::Applied, &finished),
    ]);
    let stopped = AtomicBool::new(false);
    thread::scope(|scope| {
        let stop = StopOnDrop(&stopped);
        scope.spawn(move || {
            let _stop = stop;
            assert_eq!(done.recv_timeout(GUARD).unwrap(), (2, MediaControlResult::Applied));
            release.send(()).unwrap();
            assert_eq!(done.recv_timeout(GUARD).unwrap(), (1, MediaControlResult::Applied));
            assert_eq!(done.recv_timeout(GUARD).unwrap(), (1, MediaControlResult::Failed));
        });
        run(&stopped, |busy| {
            let i = queue.iter().position(|work| !busy.iter().any(|key| key.conflicts(&work.key)))?;
            queue.remove(i)
        }, || false);
    });
    assert!(queue.is_empty());
}

#[test]
fn reregistered_owner_claim_race_completes_once_without_invocation() {
    let (finished, done) = mpsc::channel();
    let (release, gate) = mpsc::channel();
    let mut queue = VecDeque::from([
        work(1, "a", gated(gate), &finished),
        work(9, "a", || panic!("overlapping owner invoked"), &finished),
    ]);
    let stopped = AtomicBool::new(false);
    thread::scope(|scope| {
        let stop = StopOnDrop(&stopped);
        scope.spawn(move || {
            let _stop = stop;
            assert_eq!(done.recv_timeout(GUARD).unwrap(), (9, MediaControlResult::Unavailable));
            release.send(()).unwrap();
            assert_eq!(done.recv_timeout(GUARD).unwrap(), (1, MediaControlResult::Applied));
        });
        run(&stopped, |_| queue.pop_front(), || false);
    });
}

#[test]
fn saturated_workers_leave_third_command_unclaimed_until_a_completion() {
    let (finished, done) = mpsc::channel();
    let (release_a, gate_a) = mpsc::channel();
    let (release_b, gate_b) = mpsc::channel();
    let (claimed, claims) = mpsc::channel();
    let mut queue = VecDeque::from([
        work(1, "a", gated(gate_a), &finished),
        work(2, "b", gated(gate_b), &finished),
        work(3, "c", || MediaControlResult::Applied, &finished),
    ]);
    let stopped = AtomicBool::new(false);
    thread::scope(|scope| {
        let stop = StopOnDrop(&stopped);
        scope.spawn(move || {
            let _stop = stop;
            assert_eq!(claims.recv_timeout(GUARD).unwrap(), (1, 0));
            assert_eq!(claims.recv_timeout(GUARD).unwrap(), (2, 1));
            release_a.send(()).unwrap();
            assert_eq!(done.recv_timeout(GUARD).unwrap(), (1, MediaControlResult::Applied));
            assert_eq!(claims.recv_timeout(GUARD).unwrap(), (3, 1));
            assert_eq!(done.recv_timeout(GUARD).unwrap(), (3, MediaControlResult::Applied));
            release_b.send(()).unwrap();
            assert_eq!(done.recv_timeout(GUARD).unwrap(), (2, MediaControlResult::Applied));
        });
        run(&stopped, |busy| {
            let work = queue.pop_front()?;
            claimed.send((work.key.id, busy.len())).unwrap();
            Some(work)
        }, || false);
    });
}

#[test]
fn worker_panic_reports_failure_once_and_preserves_next_action() {
    let (finished, done) = mpsc::channel();
    let mut queue = VecDeque::from([
        work(1, "a", || panic!("provider failed"), &finished),
        work(1, "a", || MediaControlResult::Applied, &finished),
    ]);
    let stopped = AtomicBool::new(false);
    thread::scope(|scope| {
        let stop = StopOnDrop(&stopped);
        scope.spawn(move || {
            let _stop = stop;
            assert_eq!(done.recv_timeout(GUARD).unwrap(), (1, MediaControlResult::Failed));
            assert_eq!(done.recv_timeout(GUARD).unwrap(), (1, MediaControlResult::Applied));
        });
        run(&stopped, |busy| if busy.is_empty() { queue.pop_front() } else { None }, || false);
    });
}

#[test]
fn no_worker_slots_preserves_serial_delivery() {
    let (finished, done) = mpsc::channel();
    let mut work = Some(work(1, "a", || MediaControlResult::Applied, &finished));
    let stopped = AtomicBool::new(false);
    run_with_workers(&stopped, |busy| {
        assert!(busy.is_empty());
        if work.is_none() { stopped.store(true, Ordering::Release); }
        work.take()
    }, || false, 0, |_, _, _| panic!("unexpected worker"));
    assert_eq!(done.try_iter().collect::<Vec<_>>(), [(1, MediaControlResult::Applied)]);
}

#[test]
fn lost_worker_fails_its_claim_and_leaves_other_slot_operational() {
    let (finished, done) = mpsc::channel();
    let (release, gate) = mpsc::channel();
    let mut queue = VecDeque::from([
        work(1, "a", || panic!("lost assignment retried"), &finished),
        work(2, "b", gated(gate), &finished),
    ]);
    let stopped = AtomicBool::new(false);
    thread::scope(|scope| {
        let stop = StopOnDrop(&stopped);
        scope.spawn(move || {
            let _stop = stop;
            assert_eq!(done.recv_timeout(GUARD).unwrap(), (1, MediaControlResult::Failed));
            release.send(()).unwrap();
            assert_eq!(done.recv_timeout(GUARD).unwrap(), (2, MediaControlResult::Applied));
        });
        run_with_workers(&stopped, |_| queue.pop_front(), || false, SLOTS,
            |slot, jobs, report| {
                if slot == 0 {
                    let _ = jobs.recv();
                    return;
                }
                for job in jobs { report(execute_job(job)); }
            });
    });
}

#[test]
fn shutdown_drains_already_running_action() {
    let (finished, done) = mpsc::channel();
    let (release, gate) = mpsc::channel();
    let (started, running) = mpsc::channel();
    let mut work = Some(work(1, "a", move || {
        started.send(()).unwrap();
        gated(gate)()
    }, &finished));
    let stopped = AtomicBool::new(false);
    thread::scope(|scope| {
        let stop = StopOnDrop(&stopped);
        scope.spawn(move || {
            running.recv_timeout(GUARD).unwrap();
            drop(stop);
            assert!(done.try_recv().is_err());
            release.send(()).unwrap();
            assert_eq!(done.recv_timeout(GUARD).unwrap(), (1, MediaControlResult::Applied));
        });
        run(&stopped, |_| work.take(), || false);
    });
}

#[test]
fn logically_expired_request_reserves_owner_until_provider_returns() {
    let (finished, done) = mpsc::channel();
    let (release, gate) = mpsc::channel();
    let mut before_expiry = Some(work(1, "a", gated(gate), &finished));
    let mut after_expiry = Some(work(1, "a", || MediaControlResult::Applied, &finished));
    let (saw_exclusion, still_reserved) = mpsc::channel();
    let stopped = AtomicBool::new(false);
    thread::scope(|scope| {
        let stop = StopOnDrop(&stopped);
        scope.spawn(move || {
            let _stop = stop;
            still_reserved.recv_timeout(GUARD).unwrap();
            release.send(()).unwrap();
            for _ in 0..2 {
                assert_eq!(done.recv_timeout(GUARD).unwrap(), (1, MediaControlResult::Applied));
            }
        });
        let mut seen = false;
        run(&stopped, |busy| {
            if let Some(first) = before_expiry.take() { return Some(first); }
            // The fake core now considers the next request for A claimable.
            // Only the dispatcher's occupied slot can still exclude it.
            if busy.iter().any(|k| k.id == 1) {
                if !seen { saw_exclusion.send(()).unwrap(); seen = true; }
                return None;
            }
            assert!(seen);
            after_expiry.take()
        }, || false);
    });
}
