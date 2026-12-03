// A sustained change of route can leave RTT higher. Cut immediately on the
// first step, then distinguish a stable elevated delay from a growing queue.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Delay {
    Unmeasured,
    Clear,
    Holding,
    Rising,
}

struct Plateau {
    first_us: u64,
    low_us: u64,
    high_us: u64,
    first_ms: u64,
    last_ms: u64,
    samples: u8,
}

impl Plateau {
    fn start(at_ms: u64, rtt_us: u64) -> Self {
        Self {
            first_us: rtt_us,
            low_us: rtt_us,
            high_us: rtt_us,
            first_ms: at_ms,
            last_ms: at_ms,
            samples: 1,
        }
    }
}

#[derive(Default)]
pub(super) struct RttFloor {
    floor_us: Option<u64>,
    plateau: Option<Plateau>,
}

impl RttFloor {
    fn clear_limit(floor_us: u64) -> u64 {
        floor_us.saturating_add(15_000.max(floor_us / 2))
    }

    #[cfg(target_os = "linux")]
    pub(super) fn clear_limit_us(&self) -> Option<u64> {
        self.floor_us.map(Self::clear_limit)
    }

    pub(super) fn observe(&mut self, sample: Option<(u64, u64)>, clean: bool) -> Delay {
        let Some((at_ms, rtt_us)) = sample else {
            // Only measured delay can advance a plateau. The next real sample
            // checks elapsed time against the last observation.
            if !clean {
                self.plateau = None;
            }
            return Delay::Unmeasured;
        };
        let floor = self.floor_us.get_or_insert(rtt_us);
        if rtt_us <= Self::clear_limit(*floor) {
            *floor = (*floor).min(rtt_us);
            self.plateau = None;
            return Delay::Clear;
        }
        if !clean {
            self.plateau = None;
            return Delay::Rising;
        }

        let Some(candidate) = &mut self.plateau else {
            self.plateau = Some(Plateau::start(at_ms, rtt_us));
            return Delay::Rising;
        };
        if at_ms <= candidate.last_ms {
            return Delay::Holding;
        }
        let high_us = candidate.high_us.max(rtt_us);
        let low_us = candidate.low_us.min(rtt_us);
        if at_ms - candidate.last_ms > super::RTT_FRESHNESS_MS || high_us - low_us > 4_000 {
            let increased = rtt_us > candidate.high_us;
            *candidate = Plateau::start(at_ms, rtt_us);
            return if increased {
                Delay::Rising
            } else {
                Delay::Holding
            };
        }

        candidate.last_ms = at_ms;
        candidate.high_us = high_us;
        candidate.low_us = low_us;
        candidate.samples = candidate.samples.saturating_add(1);
        // Within a bounded spread, compare both ends of a six-probe trend.
        // Keep the spread across windows so a slow queue rise still costs rate.
        if candidate.samples >= 6 && at_ms - candidate.first_ms >= 1_500 {
            if rtt_us <= candidate.first_us {
                self.floor_us = Some(low_us);
                self.plateau = None;
                return Delay::Clear;
            }
            // The first reading may have undershot the lasting plateau.
            candidate.first_ms = at_ms;
            candidate.first_us = rtt_us;
            candidate.samples = 1;
        }
        Delay::Holding
    }
}
