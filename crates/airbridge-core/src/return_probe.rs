//! After the ordinary three-second absence, a fresh, successfully handed audible
//! primary can fund one return probe on the same binding and capture route.
//! The established media state remains live. One regular Ping is advanced, then
//! the normal cadence continues. Only an accepted post-entry Ping and its exact
//! authenticated echo restore ordinary status. The original absence bounds the
//! probe at 4.05 seconds even when local terminal writes continue succeeding.
//!
//! An authenticated current-binding non-handshake packet admitted by replay
//! restores the ordinary three-second receive timer, including control and
//! reordered traffic. This does not restore return confirmation or rearm grace.
//! The normal bounded receive-queue drain applies at the ordinary deadline.
use super::{AgeStamp, EvidenceTime, HEARTBEAT, LINK_TIMEOUT};
use std::{
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex,
    },
    time::{Duration, Instant},
};

pub(super) fn now() -> EvidenceTime {
    #[cfg(test)]
    if let Some(at) = crate::tests::primary_return_blackout::control_time() {
        return EvidenceTime::model(at);
    }
    EvidenceTime::capture()
}

const FINAL: Duration = LINK_TIMEOUT.saturating_add(HEARTBEAT.saturating_mul(3));

pub(super) fn control_now() -> Instant {
    #[cfg(test)]
    if let Some(at) = crate::tests::primary_return_blackout::control_time() {
        return at;
    }
    Instant::now()
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Scope {
    pub generation: u64,
    pub source: u64,
    pub route: u64,
    pub cutoff: u64,
}
#[derive(Default)]
pub(super) struct Tx {
    primary: Mutex<Option<(Scope, AgeStamp)>>,
    unconfirmed: AtomicU64,
    nudge: AtomicU64,
    nudge_scope: Mutex<Option<Episode>>,
    #[cfg(test)]
    legacy: std::sync::atomic::AtomicBool,
}
impl Tx {
    #[cfg(test)]
    pub fn legacy(&self) {
        self.legacy.store(true, Ordering::Release);
    }
    pub fn primary(&self, scope: Scope, at: EvidenceTime) {
        if let (Some(age), Ok(mut slot)) = (at.age, self.primary.try_lock()) {
            *slot = Some((scope, age));
        }
    }
    pub fn qualifies(&self, scope: Scope, now: EvidenceTime) -> bool {
        #[cfg(test)]
        if self.legacy.load(Ordering::Acquire) {
            return false;
        }
        self.primary
            .try_lock()
            .ok()
            .and_then(|slot| *slot)
            .is_some_and(|(s, at)| s == scope && now.deadline_since(at).is_some_and(|age| age < HEARTBEAT))
    }
    pub fn enter(&self, episode: Episode) {
        let generation = episode.scope.generation;
        let mut pending = self.nudge_scope.lock().unwrap();
        *pending = Some(episode);
        self.unconfirmed.store(generation, Ordering::Release);
        self.nudge.store(generation, Ordering::Release);
    }
    // A nudge can arrive between the heartbeat turn and an optional Opus
    // handoff. Yield the copy on contention, leaving the nudge for the worker.
    pub fn nudge_pending(&self, scope: Scope, now: impl FnOnce() -> EvidenceTime) -> bool {
        if scope.generation == 0 || self.nudge.load(Ordering::Acquire) != scope.generation {
            return false;
        }
        self.nudge_scope.try_lock().map_or(true, |pending| {
            pending.is_some_and(|episode| episode.scope == scope && !episode.expired(now()))
        })
    }
    pub fn take_nudge(&self, scope: Scope, now: impl FnOnce() -> EvidenceTime) -> bool {
        let generation = scope.generation;
        if generation == 0 || self.nudge.load(Ordering::Acquire) != generation {
            return false;
        }
        let Ok(mut pending) = self.nudge_scope.try_lock() else {
            return false;
        };
        if !pending.is_some_and(|e| e.scope == scope && !e.expired(now()))
            || self
                .nudge
                .compare_exchange(generation, 0, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
        {
            return false;
        }
        *pending = None;
        true
    }
    pub fn unconfirmed(&self) -> bool {
        self.unconfirmed.load(Ordering::Acquire) != 0
    }
    pub fn cancel_nudge(&self) {
        self.nudge.store(0, Ordering::Release);
    }
    pub fn clear(&self) {
        self.cancel_nudge();
        self.unconfirmed.store(0, Ordering::Release);
    }
}
#[derive(Clone, Copy)]
pub(super) struct Episode {
    pub scope: Scope,
    pub fence: u64,
    pub entered: AgeStamp,
    pub original_entry: EvidenceTime,
    anchor: EvidenceTime,
    recovered: Option<Instant>,
}
impl Episode {
    pub fn new(scope: Scope, fence: u64, anchor: EvidenceTime, now: EvidenceTime) -> Option<Self> {
        let age = now.deadline_since(anchor.age?)?;
        let active = now.active.checked_duration_since(anchor.active)?;
        if active < LINK_TIMEOUT || active >= FINAL || age < LINK_TIMEOUT || age >= FINAL {
            return None;
        }
        Some(Self {
            scope,
            fence,
            entered: now.deadline_age?,
            original_entry: now,
            anchor,
            recovered: None,
        })
    }
    pub fn has_recovered(self) -> bool {
        self.recovered.is_some()
    }
    pub fn expired(self, now: EvidenceTime) -> bool {
        if let Some(last_seen) = self.recovered {
            return now.active.saturating_duration_since(last_seen) >= LINK_TIMEOUT;
        }
        now.active
            .checked_duration_since(self.anchor.active)
            .is_none_or(|age| age >= FINAL)
            || self.anchor.age
                .and_then(|stamp| now.deadline_since(stamp))
                .is_none_or(|age| age >= FINAL)
    }
}
#[derive(Default)]
pub(super) struct State {
    pub generation: u64,
    pub last: Option<EvidenceTime>,
    pub episode: Option<Episode>,
}
impl State {
    // A replay-admitted current-peer datagram owns the ordinary receive timer.
    // Only the first grace has a strict cutoff before the normal bounded drain.
    pub fn ordinary(&mut self, ingress: EvidenceTime, handled: EvidenceTime) -> bool {
        let Some(episode) = &mut self.episode else {
            self.last = Some(handled);
            return true;
        };
        if let Some(previous) = episode.recovered {
            // Stock receive liveness uses the active handling instant. A missed age
            // bracket or suspend cannot turn an ordinary packet into a timeout.
            if handled.active < previous {
                return false;
            }
        } else if ingress.active < episode.original_entry.active
            || ingress.active > handled.active
            || episode.expired(handled)
            || ingress.age.is_some_and(|stamp| {
                episode.original_entry.age.is_some_and(|entry| stamp < entry)
                    || handled.deadline_age.is_some_and(|end| stamp > end)
            })
        {
            return false;
        }
        episode.recovered = Some(handled.active);
        self.last = Some(handled);
        true
    }
    pub fn poll_before_drain(&self, now: EvidenceTime) -> bool {
        self.episode
            .is_some_and(|e| !e.has_recovered() || !e.expired(now))
    }
    pub fn due(&self, active: Instant) -> Option<bool> {
        self.episode.map(|e| {
            #[cfg(test)]
            if let Some(at) = crate::tests::primary_return_blackout::control_time() {
                return e.expired(EvidenceTime::model(at));
            }
            if let Some(last) = e.recovered {
                return active.saturating_duration_since(last) >= LINK_TIMEOUT;
            }
            e.expired(EvidenceTime::live(active))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn scope() -> Scope {
        Scope {
            generation: 3,
            source: 4,
            route: 5,
            cutoff: 6,
        }
    }
    #[test]
    fn original_receipt_and_single_nudge_are_scoped_and_age_out_through_suspend() {
        let tx = Tx::default();
        let t = EvidenceTime::model(Instant::now());
        let good = scope();
        tx.primary(good, t);
        assert!(tx.qualifies(good, t));
        for other in [
            Scope {
                generation: 4,
                ..good
            },
            Scope { source: 7, ..good },
            Scope { route: 8, ..good },
            Scope { cutoff: 9, ..good },
        ] {
            assert!(!tx.qualifies(other, t));
        }
        let late = EvidenceTime::model(t.active + HEARTBEAT);
        assert!(!tx.qualifies(good, late));
        assert!(!tx.qualifies(good, t.with_age(late.age.unwrap())));
        let entered = EvidenceTime::model(t.active + LINK_TIMEOUT);
        let episode = Episode::new(good, 0, t, entered).unwrap();
        tx.enter(episode);
        assert!(tx.unconfirmed());
        assert!(!tx.nudge_pending(Scope { source: 0, ..good }, || entered));
        assert!(tx.nudge_pending(good, || entered));
        assert!(!tx.take_nudge(Scope { source: 0, ..good }, || entered));
        assert!(tx.take_nudge(good, || entered));
        assert!(!tx.nudge_pending(good, || entered));
        assert!(!tx.take_nudge(good, || entered));
        tx.clear();
        assert!(!tx.unconfirmed());
    }

    #[test]
    fn ordinary_ingress_restores_only_the_spent_timer_and_the_initial_hard_cutoff_is_strict() {
        let base = Instant::now();
        let t = |ms| EvidenceTime::model(base + Duration::from_millis(ms));
        let mut state = State::default();
        state.episode = Episode::new(scope(), 9, t(0), t(3000));
        assert!(!state.ordinary(t(2999), t(3500)));
        assert!(!state.ordinary(t(4049), t(4050)));
        assert!(!state.ordinary(t(4050), t(4050)));
        let no_age = EvidenceTime {
            age: None,
            ..t(3500)
        };
        let unreadable = EvidenceTime { deadline_age: None, ..no_age };
        assert!(!state.ordinary(no_age, unreadable));
        assert!(state.ordinary(no_age, no_age));
        assert!(state.ordinary(t(3499), t(3502)));
        assert!(!state.poll_before_drain(t(6502)));
        let unknown = EvidenceTime {
            age: None,
            ..t(6503)
        };
        assert!(state.ordinary(unknown, unknown));
        let ep = state.episode.unwrap();
        assert_eq!(ep.anchor.active, base);
        assert_eq!(ep.fence, 9);
        assert!(!ep.expired(t(9502)));
        assert!(ep.expired(t(9503)));
        assert!(!ep.expired(t(6504).with_age(t(15000).age.unwrap())));
        assert!(Episode::new(scope(), 9, t(0), t(3000).with_age(t(4050).age.unwrap())).is_none());
        assert!(Episode::new(
            scope(),
            9,
            t(0),
            EvidenceTime {
                age: None,
                deadline_age: None,
                ..t(3000)
            }
        )
        .is_none());
    }
    #[test]
    fn wide_measurement_brackets_do_not_expire_a_known_grace_deadline() {
        let base = Instant::now();
        let t = |ms| EvidenceTime::model(base + Duration::from_millis(ms));
        let unpaired = |ms| EvidenceTime {
            age: None,
            uncertainty: Duration::MAX,
            ..t(ms)
        };
        let sender = Tx::default();
        let delayed_anchor = EvidenceTime {
            deadline_age: t(5000).deadline_age,
            ..unpaired(0)
        };
        // Five seconds suspended and three awake since the original event.
        let resumed = t(3000).with_age(t(8000).age.unwrap());
        assert!(Episode::new(scope(), 9, delayed_anchor, resumed).is_none());
        sender.primary(scope(), unpaired(2990));
        assert!(!sender.qualifies(scope(), unpaired(3000)));
        sender.primary(scope(), t(2990));
        assert!(sender.qualifies(scope(), unpaired(3000)));
        let episode = Episode::new(scope(), 9, t(0), unpaired(3000)).unwrap();

        assert!(!episode.expired(unpaired(4049)));
        assert!(episode.expired(unpaired(4050)));
        assert!(episode.expired(EvidenceTime {
            deadline_age: t(4050).deadline_age,
            ..unpaired(3200)
        }));
        assert!(episode.expired(EvidenceTime {
            deadline_age: None,
            ..unpaired(3200)
        }));
        assert!(episode.expired(EvidenceTime {
            deadline_age: t(4049).deadline_age,
            ..unpaired(4050)
        }));
    }

    #[test]
    fn only_a_unique_exact_echo_with_a_confirmed_post_fence_send_can_restore_return() {
        use crate::rtt_evidence::Evidence;
        let base = Instant::now();
        let t = |ms| EvidenceTime::model(base + Duration::from_millis(ms));
        let ledger = Evidence::default();
        let old = ledger.begin(3, 1, t(0));
        let fence = ledger.fence().unwrap();
        ledger.complete(old, true);
        ledger.pong(3, 1, t(10), 10000);
        let proof = |gen, now| ledger.confirmed_after(gen, fence, t(5).age.unwrap(), t(now));
        assert!(proof(3, 12).is_none());
        let incomplete = ledger.begin(3, 2, t(20));
        ledger.pong(3, 2, t(30), 10000);
        assert!(proof(3, 30).is_none());
        ledger.complete(incomplete, false);
        assert!(proof(3, 30).is_none());
        for (cookie, plain, exact) in [(3, false, true), (4, true, false)] {
            let token = ledger.begin_wire(
                3,
                cookie,
                t(40),
                plain.then_some(crate::rtt_evidence::Echo::Basic),
            );
            ledger.complete(token, true);
            ledger.pong_with_echo(
                3,
                cookie,
                t(50),
                10000,
                exact.then_some(crate::rtt_evidence::Echo::Basic),
            );
            assert!(proof(3, 50).is_none());
        }
        let first = ledger.begin(3, 5, t(60));
        let second = ledger.begin(3, 5, t(61));
        ledger.complete(first, true);
        ledger.complete(second, true);
        ledger.pong(3, 5, t(70), 9000);
        assert!(proof(3, 70).is_none());
        let actual = ledger.begin(3, 6, t(80));
        ledger.pong(3, 6, t(90), 10000);
        assert!(proof(3, 90).is_none());
        ledger.complete(actual, true);
        assert!(proof(4, 90).is_none());
        assert!(proof(3, 89).is_none());
        assert_eq!(proof(3, 100).unwrap().0.active, t(90).active);
        assert!(proof(3, 841).is_none());
    }
}
