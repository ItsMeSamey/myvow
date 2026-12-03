// A sustained change of route can leave RTT higher. Cut immediately on the
// first step, then distinguish a stable elevated delay from a growing queue.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Delay {
    Unmeasured,
    Clear,
    Holding,
    Rising,
}

const PLATEAU_SPREAD_US: u64 = 4_000;

struct Plateau {
    first_us: u64,
    low_us: u64,
    high_us: u64,
    first_ms: u64,
    last_ms: u64,
    samples: u8,
    can_measure_trough: bool,
    rise_anchor_us: u64,
    consecutive_rises: u8,
}

impl Plateau {
    fn start(at_ms: u64, rtt_us: u64, can_measure_trough: bool) -> Self {
        Self {
            first_us: rtt_us,
            low_us: rtt_us,
            high_us: rtt_us,
            first_ms: at_ms,
            last_ms: at_ms,
            samples: 1,
            can_measure_trough,
            rise_anchor_us: rtt_us,
            consecutive_rises: 0,
        }
    }
}

struct PaidExcursion {
    high_us: u64,
    trough_us: Option<u64>,
    consecutive_rises: u8,
}

#[derive(Default)]
pub(super) struct RttFloor {
    floor_us: Option<u64>,
    last_sample: Option<(u64, u64)>,
    plateau: Option<Plateau>,
    paid: Option<PaidExcursion>,
}

impl RttFloor {
    fn clear_limit(floor_us: u64) -> u64 {
        floor_us.saturating_add(15_000.max(floor_us / 2))
    }

    #[cfg(target_os = "linux")]
    pub(super) fn clear_limit_us(&self) -> Option<u64> {
        self.floor_us.map(Self::clear_limit)
    }

    fn reset_excursion(&mut self) {
        self.plateau = None;
        self.paid = None;
    }

    fn observe_rise(
        &mut self,
        rtt_us: u64,
        trough_us: Option<u64>,
        consecutive_rises: u8,
    ) -> Delay {
        let Some(paid) = &mut self.paid else {
            self.paid = Some(PaidExcursion {
                high_us: rtt_us,
                trough_us,
                consecutive_rises,
            });
            return Delay::Rising;
        };
        let raised_trough = trough_us
            .zip(paid.trough_us)
            .is_some_and(|(trough, previous)| trough.saturating_sub(previous) > PLATEAU_SPREAD_US);
        if paid.trough_us.is_none() || raised_trough {
            paid.trough_us = trough_us;
        }
        // An isolated peak does not account for a later sustained RTT climb.
        // Charge each new climb length once to bound cuts on a recurring wave.
        let longer_climb = consecutive_rises >= 2 && consecutive_rises > paid.consecutive_rises;
        if longer_climb {
            paid.consecutive_rises = consecutive_rises;
        }
        let raised_peak = rtt_us.saturating_sub(paid.high_us) > PLATEAU_SPREAD_US;
        if longer_climb || raised_trough || raised_peak {
            paid.high_us = paid.high_us.max(rtt_us);
            Delay::Rising
        } else {
            Delay::Holding
        }
    }

    pub(super) fn observe(&mut self, sample: Option<(u64, u64)>, clean: bool) -> Delay {
        let Some((at_ms, rtt_us)) = sample else {
            // Only measured delay can advance a plateau. The next real sample
            // checks elapsed time against the last observation.
            if !clean {
                self.reset_excursion();
            }
            return Delay::Unmeasured;
        };
        let repeated = sample == self.last_sample;
        if !repeated {
            if self
                .last_sample
                .is_some_and(|(last_ms, _)| at_ms <= last_ms)
            {
                return Delay::Unmeasured;
            }
            self.last_sample = sample;
        }
        let floor = self.floor_us.get_or_insert(rtt_us);
        if rtt_us <= Self::clear_limit(*floor) {
            *floor = (*floor).min(rtt_us);
            self.reset_excursion();
            return Delay::Clear;
        }
        if !clean {
            self.reset_excursion();
            return Delay::Rising;
        }
        if repeated {
            return Delay::Holding;
        }

        let Some(candidate) = &mut self.plateau else {
            self.plateau = Some(Plateau::start(at_ms, rtt_us, true));
            return self.observe_rise(rtt_us, None, 0);
        };
        let high_us = candidate.high_us.max(rtt_us);
        let low_us = candidate.low_us.min(rtt_us);
        let continuous = at_ms - candidate.last_ms <= super::RTT_FRESHNESS_MS;
        if !continuous || high_us - low_us > PLATEAU_SPREAD_US {
            let increased = rtt_us > candidate.high_us;
            // A fresh downward reset starts a new trough. Time gaps restart
            // measurement while retaining the rate already paid for this delay.
            let trough = (continuous && candidate.can_measure_trough).then_some(candidate.low_us);
            let starts_trough = continuous && rtt_us < candidate.low_us;
            let mut next = Plateau::start(at_ms, rtt_us, starts_trough);
            if continuous && increased {
                // Peak jitter can restart a plateau with very little net
                // growth. Count only material advances above the last step.
                let material = rtt_us.saturating_sub(candidate.rise_anchor_us) > PLATEAU_SPREAD_US;
                next.consecutive_rises = candidate
                    .consecutive_rises
                    .saturating_add(u8::from(material));
                if !material {
                    next.rise_anchor_us = candidate.rise_anchor_us;
                }
            }
            let consecutive_rises = next.consecutive_rises;
            *candidate = next;
            return if increased {
                self.observe_rise(rtt_us, trough, consecutive_rises)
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
                self.reset_excursion();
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
