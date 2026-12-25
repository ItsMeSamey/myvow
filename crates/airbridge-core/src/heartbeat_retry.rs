use std::time::{Duration, Instant};

// A successful UDP write says nothing about delivery. If three heartbeat
// intervals pass without authenticated ingress, probe more frequently until
// the ordinary deadline. These sends never renew the receive deadline or
// extend an existing recovery episode.
pub(super) fn interval(quiet: Duration, ordinary: bool) -> Duration {
    if ordinary && (super::HEARTBEAT * 3..super::LINK_TIMEOUT).contains(&quiet) {
        Duration::from_millis(100)
    } else {
        super::HEARTBEAT
    }
}

const RETRY_DELAY: Duration = Duration::from_millis(25);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PingHandoff {
    Sent,
    Failed,
    Skipped,
}

impl PingHandoff {
    pub(super) fn from_attempt(sent: bool) -> Self {
        if sent {
            Self::Sent
        } else {
            Self::Failed
        }
    }
}

/// One delayed local retry between ordinary heartbeat deadlines.
pub(super) struct HeartbeatRetry<Scope> {
    pending: Option<(Scope, Instant)>,
}

impl<Scope> Default for HeartbeatRetry<Scope> {
    fn default() -> Self {
        Self { pending: None }
    }
}

impl<Scope: Copy + PartialEq> HeartbeatRetry<Scope> {
    pub(super) fn clear(&mut self) {
        self.pending = None;
    }

    pub(super) fn retain_scope(&mut self, current: Option<Scope>) {
        if self.pending.is_some_and(|(scope, _)| Some(scope) != current) {
            self.clear();
        }
    }

    pub(super) fn record_regular(
        &mut self,
        scope: Option<Scope>,
        next_regular: Instant,
        handoff: PingHandoff,
        finished_at: impl FnOnce() -> Instant,
    ) {
        self.pending = match (scope, handoff) {
            (Some(scope), PingHandoff::Failed) => {
                let due = finished_at() + RETRY_DELAY;
                (due < next_regular).then_some((scope, due))
            }
            _ => None,
        };
    }

    pub(super) fn take_due(
        &mut self,
        next_regular: Instant,
        clock: impl FnOnce() -> Instant,
    ) -> bool {
        let Some((_, due)) = self.pending else {
            return false;
        };
        let now = clock();
        if now >= next_regular {
            self.clear();
            return false;
        }
        if now < due {
            return false;
        }
        self.clear();
        true
    }

    pub(super) fn next_wake(&self, next_regular: Instant) -> Instant {
        self.pending.map_or(next_regular, |(_, due)| due.min(next_regular))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lost_returns_only_accelerate_probes_before_expiry() {
        let normal = super::super::HEARTBEAT;
        let expiry = super::super::LINK_TIMEOUT;
        assert_eq!(interval(Duration::ZERO, true), normal);
        assert_eq!(interval(normal * 2, true), normal);
        assert_eq!(interval(normal * 3, true), Duration::from_millis(100));
        assert_eq!(interval(normal * 3, false), normal);
        assert_eq!(interval(expiry, true), normal);
        assert_eq!(interval(expiry + normal, true), normal);
    }

    const REGULAR_INTERVAL: Duration = Duration::from_millis(350);

    #[test]
    fn success_keeps_the_regular_cadence() {
        let start = Instant::now();
        let mut retry = HeartbeatRetry::default();
        for index in 1..=4 {
            let regular = start + REGULAR_INTERVAL * index;
            retry.record_regular(Some(1), regular, PingHandoff::from_attempt(true), || {
                panic!("success needs no retry clock")
            });
            assert_eq!(retry.next_wake(regular), regular);
            assert!(!retry.take_due(regular, || panic!("there is no pending retry")));
        }
    }

    #[test]
    fn failed_handoff_earns_one_delayed_retry() {
        let start = Instant::now();
        let regular = start + REGULAR_INTERVAL;
        let due = start + RETRY_DELAY;
        let mut retry = HeartbeatRetry::default();
        retry.record_regular(Some(1), regular, PingHandoff::from_attempt(false), || start);
        assert_eq!(retry.next_wake(regular), due);
        assert!(!retry.take_due(regular, || start));
        assert!(retry.take_due(regular, || due));
        // A result from this retry cannot arm another opportunity.
        assert!(!retry.take_due(regular, || due + RETRY_DELAY));
        assert_eq!(retry.next_wake(regular), regular);
    }

    #[test]
    fn late_wake_yields_to_the_regular_deadline() {
        let start = Instant::now();
        let regular = start + REGULAR_INTERVAL;
        let mut retry = HeartbeatRetry::default();
        for wake in [regular, regular + RETRY_DELAY] {
            retry.record_regular(Some(1), regular, PingHandoff::Failed, || start);
            assert!(!retry.take_due(regular, || wake));
            let following = regular + REGULAR_INTERVAL;
            assert_eq!(retry.next_wake(following), following);
        }
    }

    #[test]
    fn skip_scope_change_and_reset_discard_pending_retries() {
        let start = Instant::now();
        let regular = start + REGULAR_INTERVAL;
        let mut retry = HeartbeatRetry::default();
        retry.record_regular(Some(1), regular, PingHandoff::Failed, || start);
        retry.record_regular(Some(1), regular, PingHandoff::Skipped, || panic!("skipped"));
        assert_eq!(retry.next_wake(regular), regular);

        for current in [Some(2), None] {
            retry.record_regular(Some(1), regular, PingHandoff::Failed, || start);
            retry.retain_scope(Some(1));
            assert_eq!(retry.next_wake(regular), start + RETRY_DELAY);
            retry.retain_scope(current);
            assert_eq!(retry.next_wake(regular), regular);
        }
        retry.record_regular(Some(1), regular, PingHandoff::Failed, || start);
        retry.clear();
        assert!(!retry.take_due(regular, || panic!("reset cleared the retry")));
    }

    #[test]
    fn delayed_failure_leaves_no_retry_at_the_regular_deadline() {
        let start = Instant::now();
        let regular = start + REGULAR_INTERVAL;
        let mut retry = HeartbeatRetry::default();
        retry.record_regular(Some(1), regular, PingHandoff::Failed, || regular - RETRY_DELAY);
        assert_eq!(retry.next_wake(regular), regular);
    }
}
