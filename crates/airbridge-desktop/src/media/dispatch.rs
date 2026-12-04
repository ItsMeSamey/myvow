//! Keep provider I/O for distinct owners independent without claiming a backlog.
use airbridge_core::MediaControlResult;
use std::{
    panic::{catch_unwind, AssertUnwindSafe},
    sync::{atomic::{AtomicBool, Ordering}, mpsc},
    thread,
    time::Duration,
};

const SLOTS: usize = 2;
const BUSY_RECHECK: Duration = Duration::from_millis(10);

pub(super) struct Key {
    pub id: u32,
    pub owner: Option<String>,
}

impl Key {
    fn conflicts(&self, other: &Self) -> bool {
        self.id == other.id || (self.owner.is_some() && self.owner == other.owner)
    }
}

type Execute<'a> = Box<dyn FnOnce() -> MediaControlResult + Send + 'a>;
type Complete<'a> = Box<dyn FnOnce(MediaControlResult) + 'a>;

pub(super) struct Work<'a> {
    pub key: Key,
    pub execute: Execute<'a>,
    pub complete: Complete<'a>,
}

pub(super) fn run<'a>(
    stopped: &AtomicBool,
    claim: impl FnMut(&[&Key]) -> Option<Work<'a>>,
    gone: impl Fn() -> bool,
) {
    run_with_workers(stopped, claim, gone, SLOTS, |_, jobs, report| {
        for job in jobs {
            report(execute_job(job));
        }
    });
}

fn execute_job(job: Execute<'_>) -> MediaControlResult {
    catch_unwind(AssertUnwindSafe(job)).unwrap_or(MediaControlResult::Failed)
}

enum Event {
    Finished(usize, MediaControlResult),
    Exited(usize),
}

fn run_with_workers<'a>(
    stopped: &AtomicBool,
    mut claim: impl FnMut(&[&Key]) -> Option<Work<'a>>,
    gone: impl Fn() -> bool,
    slots: usize,
    worker: impl Fn(usize, mpsc::Receiver<Execute<'a>>, &dyn Fn(MediaControlResult)) + Sync,
) {
    thread::scope(|scope| {
        let (finished, events) = mpsc::channel();
        let mut workers = Vec::with_capacity(slots);
        for slot in 0..slots {
            let (assign, jobs) = mpsc::sync_channel(1);
            let finished = finished.clone();
            let worker = &worker;
            let started = thread::Builder::new().name(format!("vow-mpris-{slot}"))
                .spawn_scoped(scope, move || {
                    let report = |result| { let _ = finished.send(Event::Finished(slot, result)); };
                    let _ = catch_unwind(AssertUnwindSafe(|| worker(slot, jobs, &report)));
                    let _ = finished.send(Event::Exited(slot));
                });
            workers.push(started.ok().map(|_| assign));
        }
        drop(finished);
        let mut active: Vec<Option<(Key, Complete<'a>)>> = (0..slots).map(|_| None).collect();
        loop {
            // Settle completed work before looking at another incoming command.
            let pending = events.try_recv().ok();
            let stopping = stopped.load(Ordering::Acquire) || gone();
            if pending.is_none() && workers.iter().all(Option::is_none) {
                if stopping { break; }
                // Preserve serial service on the existing dispatcher when no
                // worker thread could be started or all workers have exited.
                if let Some(work) = claim(&[]) {
                    let result = if stopped.load(Ordering::Acquire) {
                        MediaControlResult::Unavailable
                    } else {
                        execute_job(work.execute)
                    };
                    (work.complete)(result);
                }
                continue;
            }
            let idle = workers.iter().enumerate().position(|(slot, sender)| {
                sender.is_some() && active[slot].is_none()
            });
            if let Some(slot) = idle.filter(|_| !stopping && pending.is_none()) {
                let busy: Vec<_> = active.iter().flatten().map(|(key, _)| key).collect();
                if let Some(work) = claim(&busy) {
                    if stopped.load(Ordering::Acquire) || busy.iter().any(|key| key.conflicts(&work.key)) {
                        (work.complete)(MediaControlResult::Unavailable);
                    } else if workers[slot].as_ref().unwrap().send(work.execute).is_ok() {
                        active[slot] = Some((work.key, work.complete));
                    } else {
                        workers[slot] = None;
                        (work.complete)(MediaControlResult::Failed);
                    }
                    continue;
                }
            }
            if pending.is_none() && active.iter().all(Option::is_none) {
                if stopping { break; }
                continue;
            }
            let event = if pending.is_some() {
                pending
            } else if stopping || idle.is_none() {
                events.recv().ok()
            } else {
                match events.recv_timeout(BUSY_RECHECK) {
                    Ok(event) => Some(event),
                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(mpsc::RecvTimeoutError::Disconnected) => None,
                }
            };
            let (slot, result) = match event {
                Some(Event::Finished(slot, result)) => (slot, result),
                Some(Event::Exited(slot)) => {
                    workers[slot] = None;
                    (slot, MediaControlResult::Failed)
                }
                None => break,
            };
            if let Some((_, complete)) = active[slot].take() { complete(result); }
        }
        for (_, complete) in active.into_iter().flatten() { complete(MediaControlResult::Failed); }
    });
}

#[cfg(test)]
mod tests;
