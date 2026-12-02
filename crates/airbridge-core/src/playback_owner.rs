use std::sync::{
    atomic::{AtomicU64, AtomicU8, Ordering},
    Arc, Mutex, MutexGuard, Weak,
};

use std::time::Instant;

use super::{EvidenceTime, Shared, LINK_TIMEOUT};

const READING: u8 = 1;
const CLOSED: u8 = 2;
const OLD_READER: u8 = 4;

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum ReadBlocked {
    Busy,
    Transition,
}

fn read_blocked(state: u8) -> ReadBlocked {
    if state & (CLOSED | OLD_READER) != 0 {
        ReadBlocked::Transition
    } else {
        ReadBlocked::Busy
    }
}

/// Native ownership of a selected playback instance, including its startup.
pub struct PlaybackOwner {
    session: Weak<Shared>,
    id: u64,
}

impl PlaybackOwner {
    pub(super) fn prepare(session: &Arc<Shared>) -> Option<Self> {
        let id = session.playback_owner.next
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |id| id.checked_add(4)).ok()? + 4;
        session.playback_owner.output.fetch_max(id, Ordering::AcqRel);
        Some(Self { session: Arc::downgrade(session), id })
    }

    /// Mark the selected output running. A stopped or superseded owner cannot return.
    pub fn activate(&self) {
        if let Some(s) = self.session.upgrade() {
            let _ = s.playback_owner.output.compare_exchange(
                self.id, self.id + 1, Ordering::AcqRel, Ordering::Acquire,
            );
        }
    }

    /// Check that this instance still owns a native PCM handoff.
    pub fn allows_handoff(&self) -> bool {
        self.session.upgrade().is_some_and(|s| {
            let state = s.playback_owner.output.load(Ordering::Acquire);
            !s.stopped.load(Ordering::Acquire) && (state == self.id || state == self.id + 1)
                && (!s.playback_owner.retained() || s.retained_playback_live())
        })
    }

    /// Check both native ownership and the route that rendered this buffer.
    #[cfg(feature = "audio-latency")]
    pub fn allows_timed_handoff(&self, timing: crate::PlaybackTiming) -> bool {
        if timing.samples == 0 {
            return self.allows_handoff();
        }
        self.allows_handoff() && self.session.upgrade().is_some_and(|s| {
            timing.session == s.timing_session && timing.route_epoch == s.playout.recovery_epoch()
        })
    }

    /// Fence this output even if a device stop or join has yet to finish.
    pub fn revoke(&self) {
        if let Some(s) = self.session.upgrade() {
            s.playback_owner.output.fetch_max(self.id + 2, Ordering::AcqRel);
        }
    }
}

impl Drop for PlaybackOwner {
    fn drop(&mut self) {
        self.revoke();
    }
}

#[derive(Default)]
pub(super) struct State {
    // Each instance owns four values. Its revocation outranks its own
    // activation and cannot overwrite a later instance's state.
    next: AtomicU64,
    output: AtomicU64,
    retained: AtomicU64,
    retained_route: AtomicU64,
    retained_active_limit: AtomicU64,
    retained_age_limit: AtomicU64,
    reader: AtomicU8,
    conflict: Mutex<()>,
}

impl State {
    pub(super) fn try_conflict(&self) -> Option<MutexGuard<'_, ()>> {
        self.conflict.try_lock().ok()
    }

    pub(super) fn fence_conflict(&self) -> MutexGuard<'_, ()> {
        self.conflict.lock().unwrap()
    }

    pub(super) fn has_owner_history(&self) -> bool {
        self.next.load(Ordering::Acquire) != 0
    }

    pub(super) fn try_enter_reader(&self) -> Result<(), ReadBlocked> {
        self.reader.compare_exchange(0, READING, Ordering::AcqRel, Ordering::Acquire)
            .map(|_| ())
            .map_err(read_blocked)
    }

    pub(super) fn read_blocked(&self) -> ReadBlocked {
        read_blocked(self.reader.load(Ordering::Acquire))
    }

    pub(super) fn leave_reader(&self) {
        self.reader.fetch_and(!(READING | OLD_READER), Ordering::Release);
    }

    pub(super) fn close_readers(&self) {
        // Atomically identify the callback, if any, that passed admission.
        // While CLOSED is set no successor can acquire this old-reader bit.
        let prior = self.reader.fetch_or(CLOSED | OLD_READER, Ordering::AcqRel);
        if prior & READING == 0 {
            self.reader.fetch_and(!OLD_READER, Ordering::Release);
        }
    }

    pub(super) fn open_readers(&self) {
        self.reader.fetch_and(!CLOSED, Ordering::Release);
    }

    pub(super) fn publication_ready(&self) -> bool {
        self.reader.load(Ordering::Acquire) & (CLOSED | OLD_READER) == 0
    }

    pub(super) fn active(&self) -> Option<u64> {
        let state = self.output.load(Ordering::Acquire);
        (state % 4 == 1).then_some(state)
    }

    pub(super) fn retain(&self, native: NativeOriginal, start: Instant) {
        self.refresh(native.received, start);
        self.retained_route.store(native.route, Ordering::Relaxed);
        self.retained.store(native.owner, Ordering::Release);
    }

    pub(super) fn refresh(&self, received: EvidenceTime, start: Instant) {
        let active_limit = active_ns(received.active, start)
            .saturating_add(LINK_TIMEOUT.as_nanos() as u64);
        let age_limit = received.age.map_or(0, |at| {
            at.ns().saturating_add(LINK_TIMEOUT.as_nanos() as u64)
        });
        self.retained_active_limit.store(active_limit, Ordering::Relaxed);
        self.retained_age_limit.store(age_limit, Ordering::Release);
    }

    pub(super) fn clear_retained(&self) {
        self.retained.store(0, Ordering::Release);
    }

    pub(super) fn retained_id(&self) -> u64 {
        self.retained.load(Ordering::Acquire)
    }

    pub(super) fn retained(&self) -> bool {
        self.retained_id() != 0
    }

    pub(super) fn retained_live(&self, route: u64, start: Instant, now: EvidenceTime) -> bool {
        let owner = self.retained_id();
        owner != 0 && self.active() == Some(owner)
            && self.retained_route.load(Ordering::Relaxed) == route
            && now.deadline_age.is_some_and(|age| age.ns() < self.retained_age_limit.load(Ordering::Acquire))
            && active_ns(now.active, start) < self.retained_active_limit.load(Ordering::Relaxed)
            && self.retained_id() == owner
    }
}

fn active_ns(at: Instant, start: Instant) -> u64 {
    u64::try_from(at.saturating_duration_since(start).as_nanos()).unwrap_or(u64::MAX)
}

#[derive(Clone, Copy)]
pub(super) struct NativeOriginal {
    pub owner: u64,
    pub route: u64,
    pub received: EvidenceTime,
}

impl NativeOriginal {
    pub(super) fn fresh(self, now: EvidenceTime) -> bool {
        self.received.age.and_then(|age| now.deadline_since(age))
            .is_some_and(|age| age < LINK_TIMEOUT)
            && now.active.checked_duration_since(self.received.active)
                .is_some_and(|age| age < LINK_TIMEOUT)
    }
}
