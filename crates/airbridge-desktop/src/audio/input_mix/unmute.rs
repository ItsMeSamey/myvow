use airbridge_core::{CHANNELS, CaptureTiming};

// Allow the normal capture window and several timing polls before replacing a
// stream whose queued audio still cannot be dated.
const RETRY_NS: u64 = 300_000_000;

#[derive(Clone, Copy)]
struct Boundary {
    confirmed_ns: u64,
    first_blocked_ns: Option<u64>,
    last_blocked_ns: Option<u64>,
}

#[derive(Default)]
pub(super) struct UnmuteFrontier {
    channels: [Option<Boundary>; CHANNELS],
}

impl UnmuteFrontier {
    pub(super) fn is_pending(&self) -> bool {
        self.channels.iter().any(Option::is_some)
    }

    pub(super) fn arm(&mut self, reopened: [bool; CHANNELS], now_ns: u64) {
        for (channel, reopened) in self.channels.iter_mut().zip(reopened) {
            if reopened {
                *channel = Some(Boundary {
                    confirmed_ns: now_ns,
                    first_blocked_ns: None,
                    last_blocked_ns: None,
                });
            }
        }
    }

    pub(super) fn mask(&mut self, samples: &mut [i16], timing: Option<CaptureTiming>, now_ns: u64) {
        if samples.len() < CHANNELS {
            return;
        }
        // The stamp belongs to the first frame of this FIFO packet. Keep the
        // whole affected channel quiet when the interval crosses the boundary.
        let earliest = timing.and_then(|stamp| stamp.time_ns.checked_sub(stamp.uncertainty_ns));
        for (index, channel) in self.channels.iter_mut().enumerate() {
            let Some(boundary) = channel else { continue };
            if earliest.is_some_and(|time| time > boundary.confirmed_ns && time <= now_ns) {
                *channel = None;
                continue;
            }
            let mut audible = false;
            for frame in samples.chunks_exact_mut(CHANNELS) {
                audible |= frame[index] != 0;
                frame[index] = 0;
            }
            if audible {
                boundary.first_blocked_ns.get_or_insert(now_ns);
                boundary.last_blocked_ns = Some(now_ns);
            }
        }
    }

    pub(super) fn needs_fresh_stream(&self, now_ns: u64) -> bool {
        self.channels.iter().flatten().any(|boundary| {
            boundary.last_blocked_ns == Some(now_ns)
                && boundary
                    .first_blocked_ns
                    .is_some_and(|first| now_ns.saturating_sub(first) >= RETRY_NS)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stamp(time_ns: u64, uncertainty_ns: u64) -> Option<CaptureTiming> {
        Some(CaptureTiming {
            time_ns,
            uncertainty_ns,
        })
    }

    #[test]
    fn channels_reopen_only_after_their_own_confirmed_time() {
        let mut guard = UnmuteFrontier::default();
        guard.arm([true, false], 100);
        let mut pcm = [1, 2, 3, 4];
        guard.mask(&mut pcm, stamp(110, 10), 120);
        assert_eq!(pcm, [0, 2, 0, 4]);
        guard.arm([false, true], 120);
        let mut pcm = [1, 2, 3, 4];
        guard.mask(&mut pcm, stamp(125, 10), 130);
        assert_eq!(pcm, [1, 0, 3, 0]);
        let mut pcm = [1, 2, 3, 4];
        guard.mask(&mut pcm, None, 140);
        assert_eq!(pcm, [1, 0, 3, 0]);
        let mut pcm = [1, 2, 3, 4];
        guard.mask(&mut pcm, stamp(150, 10), 160);
        assert_eq!(pcm, [1, 2, 3, 4]);
    }

    #[test]
    fn missing_timing_reopens_only_when_audible_data_is_being_blocked() {
        let mut guard = UnmuteFrontier::default();
        guard.arm([false, true], 5);
        let now = RETRY_NS * 10;
        guard.mask(&mut [7, 0], None, now);
        assert!(!guard.needs_fresh_stream(now));
        guard.mask(&mut [7, 8], None, now + 1);
        assert!(!guard.needs_fresh_stream(now + RETRY_NS + 1));
        guard.mask(&mut [7, 8], None, now + RETRY_NS + 1);
        assert!(guard.needs_fresh_stream(now + RETRY_NS + 1));
    }
}
