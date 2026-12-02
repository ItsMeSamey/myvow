use super::{FEEDBACK_INTERVAL, FRAMES_PER_MS, LATE_HOLD_WINDOW};
use std::time::Instant;

const CAP: usize = 30 * FRAMES_PER_MS;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct MissedOriginal {
    pub(super) route: u64,
    pub(super) deadline: Instant,
    pub(super) applied: usize,
}

#[derive(Clone, Copy)]
struct Episode {
    sequence: u64,
    received: Instant,
    target: usize,
}

#[derive(Default)]
pub(super) struct MeasuredHold {
    pub(super) route: Option<u64>,
    pub(super) target: usize,
    pub(super) timely: Option<(u64, Instant)>,
    episode: Option<Episode>,
    corroborated_at: Option<Instant>,
}

impl MeasuredHold {
    pub(super) fn timely(&mut self, sequence: u64, received: Instant) {
        if self.timely.is_none()
            && self
                .episode
                .is_some_and(|episode| sequence > episode.sequence && received > episode.received)
        {
            self.timely = Some((sequence, received));
        }
    }

    pub(super) fn observe(
        &mut self,
        sequence: u64,
        received: Instant,
        miss: MissedOriginal,
    ) -> bool {
        let Some(lateness) = received.checked_duration_since(miss.deadline) else {
            return false;
        };
        if lateness.is_zero() {
            return false;
        }
        let late_frames = (lateness.as_nanos() * FRAMES_PER_MS as u128).div_ceil(1_000_000);
        let target = (miss.applied as u128 + late_frames).min(CAP as u128) as usize;
        let episode = Episode {
            sequence,
            received,
            target,
        };
        let Some(prior) = self.episode else {
            self.episode = Some(episode);
            return false;
        };
        if sequence <= prior.sequence || received <= prior.received {
            return false;
        }
        let age = received - prior.received;
        if age > LATE_HOLD_WINDOW {
            self.episode = Some(episode);
            self.timely = None;
            return false;
        }
        if age < FEEDBACK_INTERVAL
            || !self.timely.is_some_and(|(source, at)| {
                prior.sequence < source
                    && source < sequence
                    && prior.received < at
                    && at <= received
            })
        {
            return false;
        }
        self.episode = Some(episode);
        self.timely = None;
        let supported = prior.target.min(target);
        if supported < self.target {
            return false;
        }
        self.corroborated_at = Some(received);
        let previous = self.target;
        self.target = supported;
        self.target != previous
    }

    pub(super) fn target_after_decay(&self, now: Instant) -> usize {
        if self
            .corroborated_at
            .is_some_and(|at| now >= at + LATE_HOLD_WINDOW)
        {
            self.target.saturating_sub(FRAMES_PER_MS)
        } else {
            self.target
        }
    }
}

// Applied learned frames describe PCM this route actually accepted. On a
// physical route change keep the decoder's gradual cadence correction, but
// the replacement FIFO cannot owe repayment for discarded PCM.
#[derive(Default)]
pub(super) struct MeasuredPcm {
    route: Option<u64>,
    active: usize,
    retired: usize,
    timing: usize,
}

#[derive(Clone, Copy)]
pub(super) struct MeasuredRelease {
    retired: usize,
    active: usize,
    pub(super) timing: usize,
    pub(super) tagged: Option<(u64, usize)>,
}

impl MeasuredPcm {
    pub(super) fn set_route(&mut self, route: u64) {
        if self.route != Some(route) {
            self.retired += std::mem::take(&mut self.active);
            self.route = Some(route);
        }
    }

    // A fresh clock can start later without inserting PCM. Its later release
    // becomes physical debt only when a source commits the faster cadence.
    pub(super) fn seed_timing(&mut self, frames: usize) {
        self.timing = frames;
    }

    pub(super) fn grow(&mut self, frames: usize) {
        self.active += frames;
    }

    pub(super) fn release(&self, frames: usize) -> MeasuredRelease {
        let retired = self.retired.min(frames);
        let active = self.active.min(frames - retired);
        let timing = self.timing.min(frames - retired - active);
        MeasuredRelease {
            retired,
            active,
            timing,
            tagged: self.route.filter(|_| active != 0).map(|route| (route, active)),
        }
    }

    pub(super) fn settle(&mut self, release: MeasuredRelease) {
        self.retired -= release.retired;
        self.active -= release.active;
        self.timing -= release.timing;
    }
}

impl MeasuredRelease {
    pub(super) fn physical(self, frames: usize) -> usize {
        frames - self.retired
    }

    pub(super) fn measured(self) -> usize {
        self.retired + self.active + self.timing
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn observe(hold: &mut MeasuredHold, sequence: u64, receipt: Instant, late_ms: u64) -> bool {
        hold.observe(
            sequence,
            receipt,
            MissedOriginal {
                route: 1,
                deadline: receipt - Duration::from_millis(late_ms),
                applied: 0,
            },
        )
    }

    #[test]
    fn requires_independent_episodes_with_timely_native_between() {
        let start = Instant::now();
        let next = start + FEEDBACK_INTERVAL;
        let mut hold = MeasuredHold::default();
        assert!(!observe(&mut hold, 1, start, 0));
        assert!(!observe(&mut hold, 1, start, 27));
        assert!(!observe(&mut hold, 3, next, 29));
        hold.timely = Some((2, start - Duration::from_millis(10)));
        assert!(!observe(&mut hold, 3, next, 29));
        hold.timely = Some((2, start + Duration::from_millis(10)));
        assert!(!observe(&mut hold, 1, next, 28));
        assert!(!observe(
            &mut hold,
            3,
            start + Duration::from_millis(35),
            29
        ));
        assert_eq!(hold.target, 0);
        assert!(observe(&mut hold, 3, next, 32));
        assert_eq!(hold.target, 27 * FRAMES_PER_MS);
    }

    #[test]
    fn caps_growth_and_mild_episodes_do_not_extend_severe_hold() {
        let start = Instant::now();
        let second = start + FEEDBACK_INTERVAL;
        let third = second + FEEDBACK_INTERVAL;
        let fourth = third + FEEDBACK_INTERVAL;
        let mut hold = MeasuredHold::default();
        assert!(!observe(&mut hold, 1, start, 39));
        hold.timely = Some((2, second));
        assert!(observe(&mut hold, 3, second, 35));
        assert_eq!(hold.target, CAP);
        hold.timely = Some((4, third));
        assert!(!observe(&mut hold, 5, third, 6));
        hold.timely = Some((6, fourth));
        assert!(!observe(&mut hold, 7, fourth, 7));
        assert_eq!(
            hold.target_after_decay(second + LATE_HOLD_WINDOW),
            CAP - FRAMES_PER_MS,
        );
    }

    #[test]
    fn older_episode_cannot_corroborate_after_window() {
        let start = Instant::now();
        let receipt = start + LATE_HOLD_WINDOW + FEEDBACK_INTERVAL;
        let mut hold = MeasuredHold::default();
        assert!(!observe(&mut hold, 1, start, 27));
        hold.timely = Some((2, receipt));
        assert!(!observe(&mut hold, 3, receipt, 27));
        assert_eq!(hold.target, 0);
    }
}
