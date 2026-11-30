//! Local monotonic evidence for the existing link transition journal.
use crate::{wire::Kind, TransitionAges};
use std::time::{Duration, Instant};

#[derive(Default)]
pub(super) struct ReceiveActivity {
    audio: Option<Instant>,
    control: Option<Instant>,
    iteration: Option<Instant>,
    last_iteration_gap: Option<Duration>,
}

impl ReceiveActivity {
    pub(super) fn reset(&mut self) {
        *self = Self::default();
    }

    pub(super) fn step(&mut self, now: Instant) {
        self.last_iteration_gap = self
            .iteration
            .and_then(|last| now.checked_duration_since(last));
        self.iteration = Some(now);
    }

    // The caller already authenticated and bound this input to the active peer.
    // Observe it in the worker before codec admission.
    pub(super) fn handled(&mut self, kind: Kind, now: Instant) {
        match kind {
            Kind::Lc3Audio
            | Kind::Lc3Repeat
            | Kind::SilenceSpan
            | Kind::AfterSilence
            | Kind::AfterSilenceRepeat => self.audio = Some(now),
            #[cfg(feature = "audio-latency")]
            Kind::TaggedLc3 | Kind::TaggedLc3Repeat => self.audio = Some(now),
            _ => self.control = Some(now),
        }
    }

    pub(super) fn snapshot(&self, now: Instant) -> TransitionAges {
        let since = |when: Option<Instant>| when.and_then(|t| now.checked_duration_since(t));
        let ms = |elapsed: Duration| elapsed.as_millis() as u64;
        // A pause can straddle the iteration boundary, or occur in the current read.
        // Keep the longer observed interval without adding the two.
        let gap = self.last_iteration_gap.max(since(self.iteration));
        TransitionAges {
            tx_audio_submit_age_ms: None,
            rx_authenticated_audio_age_ms: since(self.audio).map(ms),
            rx_liveness_control_age_ms: since(self.control).map(ms),
            rx_worker_iteration_gap_ms: gap.map(ms),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::AudioEvidenceCounters;

    #[test]
    fn stopped_audio_and_fresh_control_stay_distinct() {
        let base = Instant::now();
        let mut input = ReceiveActivity::default();
        assert_eq!(input.snapshot(base), TransitionAges::default());
        input.handled(Kind::Lc3Audio, base);
        input.handled(Kind::Pong, base + Duration::from_millis(3000));
        let loss = input.snapshot(base + Duration::from_millis(3010));
        assert_eq!(loss.rx_authenticated_audio_age_ms, Some(3010));
        assert_eq!(loss.rx_liveness_control_age_ms, Some(10));
        input.handled(Kind::Lc3Repeat, base + Duration::from_millis(5999));
        let fresh = input.snapshot(base + Duration::from_millis(6000));
        assert_eq!(fresh.rx_authenticated_audio_age_ms, Some(1));
        assert_eq!(fresh.rx_liveness_control_age_ms, Some(3000));
        input.step(base + Duration::from_millis(6000));
        input.reset();
        assert_eq!(
            input.snapshot(base + Duration::from_millis(6001)),
            TransitionAges::default()
        );
    }

    #[test]
    fn worker_gap_covers_an_idle_iteration_and_a_blocked_current_read() {
        let base = Instant::now();
        let mut input = ReceiveActivity::default();
        input.step(base);
        input.step(base + Duration::from_secs(3));
        assert_eq!(
            input
                .snapshot(base + Duration::from_millis(3007))
                .rx_worker_iteration_gap_ms,
            Some(3000)
        );
        input.step(base + Duration::from_millis(3040));
        assert_eq!(
            input
                .snapshot(base + Duration::from_millis(6540))
                .rx_worker_iteration_gap_ms,
            Some(3500)
        );
    }

    #[test]
    fn retirement_evidence_publishes_with_the_close_and_clears_on_next_authentication() {
        let mut address = crate::PeerAddress::default();
        let peer = crate::Peer {
            addr: ([127, 0, 0, 1], 3000).into(),
            epoch: [0; 16],
        };
        let empty = TransitionAges::default();
        address.bind(Some(peer), empty);
        // Simulate a poll after the remote-close marker but before native retirement.
        assert_eq!(address.status(true), (Some(peer.addr), false, empty));
        let retired = TransitionAges {
            rx_worker_iteration_gap_ms: Some(3000),
            ..empty
        };
        address.bind(None, retired);
        assert_eq!(address.status(true), (None, true, retired));
        address.bind(None, empty);
        assert_eq!(address.status(true), (None, true, retired));
        address.bind(Some(peer), empty);
        assert_eq!(address.status(false), (Some(peer.addr), false, empty));
    }

    #[test]
    fn submit_after_the_frozen_cutoff_makes_its_age_unavailable() {
        let start = Instant::now();
        let cutoff = start + Duration::from_millis(10);
        let tx = AudioEvidenceCounters::default();
        tx.reset_transmit_stages(1);
        tx.record_submit(start, start);
        assert_eq!(tx.submit_age(start, cutoff, 1), Some(10));

        // A concurrent completion displaced the earlier marker after the loss decision.
        tx.record_submit(start, cutoff + Duration::from_micros(1));
        assert_eq!(tx.submit_age(start, cutoff, 1), None);
    }

    #[test]
    fn submit_age_is_scoped_and_zero_time_is_measured() {
        let base = Instant::now();
        let tx = AudioEvidenceCounters::default();
        tx.reset_transmit_stages(1);
        assert_eq!(tx.submit_age(base, base, 1), None);
        tx.record_submit(base, base);
        assert_eq!(tx.submit_age(base, base, 1), Some(0));
        assert_eq!(
            tx.submit_age(base, base + Duration::from_secs(3), 1),
            Some(3000)
        );
        assert_eq!(tx.submit_age(base, base + Duration::from_secs(3), 2), None);
        tx.reset_transmit_stages(2);
        assert_eq!(tx.submit_age(base, base + Duration::from_secs(3), 2), None);
    }
}
