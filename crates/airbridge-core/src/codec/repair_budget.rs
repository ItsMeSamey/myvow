use std::time::{Duration, Instant};
use crate::evidence_time::{Stamp, Time};

const SLOT: Duration = Duration::from_millis(10);
const MIN_WINDOW: Duration = Duration::from_millis(125);
const MAX_WINDOW: Duration = Duration::from_millis(750);
const REFERENCE_LIFETIME: Duration = Duration::from_secs(5);
fn feedback_is_fresh(now: Time, received_at: Stamp) -> bool { now.fresh(received_at, MAX_WINDOW) }
// One complete maximum-sized carrier, including IPv6 and UDP headers.
const MAX_CREDIT: i64 = (crate::wire::MAX_FRAME + 48) as i64;

#[derive(Clone, Copy)]
struct Report {
    at: Instant,
    received_at: Stamp,
    rtt: Duration,
    loss_permille: u16,
}

/// The measured service used to price a second Opus copy can expire during sealing.
#[derive(Clone, Copy)]
pub(super) struct SecondCopyService {
    severe_report: Stamp,
    capacity: Stamp,
}

impl SecondCopyService {
    pub(super) fn fresh(self, now: Time) -> bool {
        [(self.severe_report, 2 * super::FEEDBACK_INTERVAL), (self.capacity, REFERENCE_LIFETIME)]
            .into_iter()
            .all(|(at, limit)| now.fresh(at, limit)
                && now.deadline_since(at).is_some_and(|age| age < limit))
    }
}

#[derive(Clone, Copy)]
struct Capacity {
    bytes_per_sec: u64,
    rtt: Duration,
    at: Stamp,
}

impl Capacity {
    fn compatible(self, previous: Duration, current: Duration) -> bool {
        let margin = (self.rtt / 4).max(Duration::from_millis(4));
        current <= self.rtt.saturating_add(margin) && current <= previous.saturating_add(margin)
    }
}

#[derive(Default)]
struct ObservedRate {
    report: Option<Report>,
    previous_clean: Option<Capacity>,
    capacity: Option<Capacity>,
    resumed_at: Option<Instant>,
    primary_bytes: u64,
    extra_bytes: u64,
    source_time: Duration,
    usable: bool,
    pressure_until: Option<Instant>,
    credit: i64,
}

impl ObservedRate {
    fn pause(&mut self, now: impl Into<Time>) {
        let now = now.into();
        // An older measurement can be checked again, never replenished by the gap.
        *self = Self {
            capacity: self
                .capacity
                .filter(|c| now.fresh(c.at, REFERENCE_LIFETIME)),
            pressure_until: self.pressure_until.filter(|until| now < *until),
            ..Self::default()
        };
    }

    fn feedback(
        &mut self,
        now: impl Into<Time>,
        received_at: Stamp,
        error_permille: u16,
        rtt: Option<Duration>,
    ) {
        let now = now.into();
        if error_permille > 1000 {
            // An invalid report cannot cancel or extend a recent delay veto.
            *self = Self {
                pressure_until: self.pressure_until.filter(|until| now < *until),
                ..Self::default()
            };
            return;
        }
        // Receipt age is independent of the accumulated-send window below.
        // Neither a stalled worker nor a future local clock may renew evidence.
        if !feedback_is_fresh(now, received_at) {
            self.pause(now);
            return;
        }
        let Some(rtt) = rtt.filter(|rtt| !rtt.is_zero()) else {
            self.pause(now);
            return;
        };
        if self
            .report
            .is_some_and(|r| now.age_since(r.received_at).is_none_or(|age| age > MAX_WINDOW))
        {
            self.pause(now);
        }
        let clean = error_permille == 0;
        let previous = self.report.replace(Report {
            at: now.active,
            received_at,
            rtt,
            loss_permille: error_permille,
        });
        let primary = std::mem::take(&mut self.primary_bytes);
        let extra = std::mem::take(&mut self.extra_bytes);
        let source = std::mem::take(&mut self.source_time);
        self.capacity = self
            .capacity
            .filter(|cap| now.fresh(cap.at, REFERENCE_LIFETIME));
        let Some(previous) = previous else {
            if let Some(cap) = self.capacity {
                if !cap.compatible(cap.rtt, rtt) {
                    self.pressure_until = Some(now + MAX_WINDOW);
                } else if !clean && !self.pressure_until.is_some_and(|until| now < until) {
                    self.usable = true;
                    self.resumed_at = Some(now.active);
                }
            }
            return;
        };
        // A rising queue is visible before enough clean windows exist to
        // estimate capacity. Do not spend banked bytes into that queue.
        let rising_margin = (previous.rtt / 4).max(Duration::from_millis(4));
        if rtt > previous.rtt.saturating_add(rising_margin) {
            self.pressure_until = Some(now + MAX_WINDOW);
            self.previous_clean = None;
            self.usable = false;
            self.credit = 0;
            return;
        }
        let elapsed = now.saturating_duration_since(previous.at);
        let continuous = elapsed >= MIN_WINDOW && source >= elapsed * 3 / 4;
        // Bursty callback delivery cannot inflate a rate measured over source time.
        let span = elapsed.max(source).as_micros().clamp(1, u64::MAX as u128) as u64;
        let primary_rate = primary.saturating_mul(1_000_000) / span;
        let gross_rate = primary.saturating_add(extra).saturating_mul(1_000_000) / span;
        if clean && previous.loss_permille == 0 && continuous {
            let observed = Capacity {
                bytes_per_sec: gross_rate,
                rtt: rtt.min(previous.rtt),
                at: received_at,
            };
            if let Some(prior) = self.previous_clean {
                let measured = Capacity {
                    bytes_per_sec: prior.bytes_per_sec.min(gross_rate) * 9 / 10,
                    rtt: prior.rtt.min(observed.rtt),
                    at: received_at,
                };
                // A lower-rate primary can use a previous clean ceiling for a short time.
                if self.capacity.is_none_or(|old| {
                    measured.bytes_per_sec >= old.bytes_per_sec
                        || !old.compatible(previous.rtt, rtt)
                }) {
                    self.capacity = Some(measured);
                }
            }
            self.previous_clean = Some(observed);
        } else {
            self.previous_clean = None;
        }
        self.usable = self.capacity.as_mut().is_some_and(|cap| {
            // RTT alone cannot establish capacity. A rise vetoes optional bursts.
            if !cap.compatible(previous.rtt, rtt) {
                self.pressure_until = Some(now + MAX_WINDOW);
                return false;
            }
            self.pressure_until = None;
            if continuous
                && self.usable
                && extra != 0
                && error_permille < 1000
                && now.age_since(cap.at).is_some_and(|age| age >= REFERENCE_LIFETIME / 2)
            {
                // Continuing source, fresh peer feedback, and actual protected
                // sends can revalidate only the rate just used. Never raise it.
                cap.bytes_per_sec = cap.bytes_per_sec.min(gross_rate);
                cap.at = received_at;
            }
            !clean || (continuous && primary_rate * 5 <= cap.bytes_per_sec * 4)
        });
        if !self.usable {
            self.credit = 0;
        }
    }

    fn allowance(&self, now: impl Into<Time>, elapsed: Duration) -> Option<i64> {
        let now = now.into();
        let cap = self.capacity?;
        if !self.usable
            || !now.fresh(self.report?.received_at, MAX_WINDOW)
            || !now.fresh(cap.at, REFERENCE_LIFETIME)
        {
            return None;
        }
        // A primary may straddle the first reliable timing sample after a gap.
        let elapsed = self
            .resumed_at
            .map_or(elapsed, |at| elapsed.min(now.saturating_duration_since(at)));
        let earn = cap.bytes_per_sec.saturating_mul(elapsed.as_micros() as u64) / 1_000_000;
        Some(self.credit.saturating_add(earn as i64))
    }
}

/// Optional history consumes either actual savings against the selected codec
/// allocation or a recently demonstrated total wire rate. These allowances never add.
#[derive(Default)]
pub(crate) struct RepairBudget {
    observed: ObservedRate,
    base_credit: i64,
    last_sent: Option<Instant>,
    last_slots: u8,
    last_baseline_bytes: usize,
    active_time_left: Duration,
    measured_time_left: Duration,
    new_measured_rate: bool,
}

struct FrameAllowance {
    base: i64,
    measured: Option<i64>,
    time_left: Duration,
    measured_time_left: Duration,
}

impl RepairBudget {
    pub(crate) fn pause_source(&mut self, now: impl Into<Time>) {
        let now = now.into();
        let mut measured = std::mem::take(&mut self.observed);
        measured.pause(now);
        *self = Self {
            observed: measured,
            ..Self::default()
        };
    }

    pub(crate) fn discard_source(&mut self, now: impl Into<Time>) {
        let now = now.into();
        self.pause_source(now);
        self.observed.capacity = None;
    }

    pub(crate) fn feedback(&mut self, now: impl Into<Time>, error_permille: u16, rtt: Option<Duration>) {
        let now = now.into();
        if let Some(received_at) = now.age {
            self.feedback_received(now, received_at, error_permille, rtt);
        } else {
            self.observed.pause(now);
            self.measured_time_left = Duration::ZERO;
            self.new_measured_rate = true;
        }
    }

    pub(crate) fn feedback_received(
        &mut self,
        now: impl Into<Time>,
        received_at: impl Into<Stamp>,
        error_permille: u16,
        rtt: Option<Duration>,
    ) -> bool {
        let now = now.into();
        let received_at = received_at.into();
        let old_rate = self
            .observed
            .allowance(now, Duration::ZERO)
            .and_then(|_| self.observed.capacity.map(|cap| cap.bytes_per_sec));
        self.observed
            .feedback(now, received_at, error_permille, rtt);
        let new_rate = self
            .observed
            .allowance(now, Duration::ZERO)
            .and_then(|_| self.observed.capacity.map(|cap| cap.bytes_per_sec));
        if new_rate.is_none() || new_rate > old_rate {
            self.measured_time_left = Duration::ZERO;
            self.new_measured_rate = true;
        }
        if self.under_pressure(now) {
            self.base_credit = self.base_credit.min(0);
        }
        error_permille <= 1000 && feedback_is_fresh(now, received_at)
    }

    fn under_pressure(&self, now: impl Into<Time>) -> bool {
        let now = now.into();
        self.observed
            .pressure_until
            .is_some_and(|until| now < until)
    }

    fn allowances(
        &self,
        now: impl Into<Time>,
        slots: u8,
        baseline_wire_bytes: usize,
    ) -> Option<FrameAllowance> {
        let now = now.into();
        if !(1..=2).contains(&slots) {
            return None;
        }
        let elapsed = now.checked_duration_since(self.last_sent?)?;
        if elapsed > SLOT * u32::from(self.last_slots.max(slots)) * 3 {
            return None;
        }
        let duration = SLOT * u32::from(slots);
        // A capture callback may deliver two consecutive primaries at the same
        // instant. Each earns its share of the active interval on successful send.
        let active_time = |left: Duration, carry: bool| {
            if slots == self.last_slots && carry {
                (left + elapsed).min(duration * 2)
            } else {
                // Do not carry earlier time into a more expensive rate or new cadence.
                elapsed.min(duration)
            }
        };
        let available = active_time(
            self.active_time_left,
            baseline_wire_bytes <= self.last_baseline_bytes,
        );
        let measured_time = active_time(self.measured_time_left, !self.new_measured_rate);
        let earned_time = available.min(duration);
        let earn = (baseline_wire_bytes as u128 * earned_time.as_micros() / duration.as_micros())
            .min(i64::MAX as u128) as i64;
        let base = self.base_credit.saturating_add(earn);
        Some(FrameAllowance {
            base,
            measured: self.observed.allowance(now, measured_time.min(duration)),
            time_left: available - earned_time,
            measured_time_left: measured_time.saturating_sub(duration),
        })
    }

    /// Bytes include protocol framing and any timing tag. baseline_wire_bytes is
    /// the selected unprotected primary's nominal wire allocation at this cadence.
    /// The caller also enforces the codec body limit and only offers active content.
    pub(crate) fn admit(
        &self,
        now: impl Into<Time>,
        slots: u8,
        primary_wire_bytes: usize,
        extra_wire_bytes: usize,
        baseline_wire_bytes: usize,
    ) -> bool {
        let now = now.into();
        if extra_wire_bytes == 0
            || extra_wire_bytes > MAX_CREDIT as usize
            || self.under_pressure(now)
        {
            return false;
        }
        let Some(allowance) = self.allowances(now, slots, baseline_wire_bytes) else {
            return false;
        };
        let total =
            i64::try_from(primary_wire_bytes.saturating_add(extra_wire_bytes)).unwrap_or(i64::MAX);
        total
            <= allowance
                .measured
                .unwrap_or(allowance.base)
                .max(allowance.base)
    }

    /// Only successful primary sends earn credit. A second carrier uses the
    /// remaining credit without recording a second source period.
    pub(crate) fn can_repeat(&self, now: impl Into<Time>, wire_bytes: usize) -> bool {
        let now = now.into();
        let Ok(cost) = i64::try_from(wire_bytes) else {
            return false;
        };
        if !(1..=MAX_CREDIT).contains(&cost) || self.under_pressure(now) {
            return false;
        }
        let measured = self.observed.allowance(now, Duration::ZERO);
        self.base_credit >= cost || measured.is_some_and(|limit| limit >= cost)
    }

    /// Both the first copy and the full gross cost of this extra copy have
    /// to fit under recent, demonstrated capacity when severe loss persists.
    pub(crate) fn can_repeat_again(&self, now: impl Into<Time>, wire_bytes: usize) -> bool {
        let now = now.into();
        let Some(report) = self.observed.report else {
            return false;
        };
        let high_loss_is_current = (250..=1000).contains(&report.loss_permille)
            && now
                .age_since(report.received_at)
                .is_some_and(|age| age < 2 * super::FEEDBACK_INTERVAL);
        high_loss_is_current
            && self.can_repeat(now, wire_bytes)
            && self
                .observed
                .allowance(now, Duration::ZERO)
                .is_some_and(|credit| credit >= wire_bytes as i64)
    }

    pub(super) fn opus_second_service(&self, now: Time, wire_bytes: usize) -> Option<SecondCopyService> {
        if !self.can_repeat_again(now, wire_bytes) {
            return None;
        }
        Some(SecondCopyService {
            severe_report: self.observed.report?.received_at,
            capacity: self.observed.capacity?.at,
        })
    }

    pub(crate) fn spend_repeat(
        &mut self,
        now: impl Into<Time>,
        wire_bytes: usize,
        send: impl FnOnce() -> bool,
    ) -> bool {
        let now = now.into();
        if !self.can_repeat(now, wire_bytes) || !send() {
            return false;
        }
        let cost = wire_bytes as i64;
        // Measured headroom can pay the portion above reserved codec bytes.
        // Existing debt for a costly primary must survive the optional send.
        self.base_credit -= cost.min(self.base_credit.max(0));
        if self.observed.allowance(now, Duration::ZERO).is_some() {
            self.observed.credit = self.observed.credit.saturating_sub(cost);
        }
        if self.observed.report.is_some() {
            self.observed.extra_bytes = self.observed.extra_bytes.saturating_add(wire_bytes as u64);
        }
        true
    }

    /// Commit after a successful active primary send. A source change or failed
    /// write resets the budget. Silence pauses measurement and clears credit.
    pub(crate) fn sent(
        &mut self,
        now: impl Into<Time>,
        slots: u8,
        primary_wire_bytes: usize,
        extra_wire_bytes: usize,
        baseline_wire_bytes: usize,
    ) {
        let now = now.into();
        if !(1..=2).contains(&slots) || primary_wire_bytes == 0 {
            self.discard_source(now);
            return;
        }
        let duration = SLOT * u32::from(slots);
        if let Some(FrameAllowance {
            base,
            measured,
            time_left,
            measured_time_left,
        }) = self.allowances(now, slots, baseline_wire_bytes)
        {
            self.active_time_left = time_left;
            self.measured_time_left = if measured.is_some() {
                measured_time_left
            } else {
                Duration::ZERO
            };
            self.new_measured_rate = false;
            let spent = i64::try_from(primary_wire_bytes.saturating_add(extra_wire_bytes))
                .unwrap_or(i64::MAX);
            // A measured-only subsidy is already paid; it cannot become a debt
            // on the separate codec allocation. A costly primary still incurs debt.
            let charged = if extra_wire_bytes != 0
                && spent > base
                && measured.is_some_and(|limit| spent <= limit)
            {
                i64::try_from(primary_wire_bytes)
                    .unwrap_or(i64::MAX)
                    .max(base)
            } else {
                spent
            };
            let cap = if self.under_pressure(now) {
                0
            } else {
                MAX_CREDIT
            };
            self.base_credit = if baseline_wire_bytes == 0 {
                0
            } else {
                base.saturating_sub(charged).min(cap)
            };
            self.observed.credit =
                measured.map_or(0, |limit| limit.saturating_sub(spent).min(MAX_CREDIT));
        } else if self.last_sent.is_some() {
            self.discard_source(now);
        }
        if self.observed.report.is_some() {
            self.observed.primary_bytes = self
                .observed
                .primary_bytes
                .saturating_add(primary_wire_bytes as u64);
            self.observed.extra_bytes = self
                .observed
                .extra_bytes
                .saturating_add(extra_wire_bytes as u64);
            self.observed.source_time = self.observed.source_time.saturating_add(duration);
        }
        self.last_sent = Some(now.active);
        self.last_slots = slots;
        self.last_baseline_bytes = baseline_wire_bytes;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    include!("repair_budget/suspend_tests.rs");

    const RTT: Duration = Duration::from_millis(8);
    fn at(start: Instant, ms: u64) -> Instant {
        start + Duration::from_millis(ms)
    }

    fn clean_source(start: Instant) -> RepairBudget {
        let mut budget = RepairBudget::default();
        budget.feedback(start, 0, Some(RTT));
        for tick in 1..=50 {
            budget.sent(at(start, tick * 10), 1, 160, 0, 0);
            if tick % 25 == 0 {
                budget.feedback(at(start, tick * 10), 0, Some(RTT));
            }
        }
        budget
    }

    fn funded_lower_source(start: Instant) -> RepairBudget {
        let mut budget = clean_source(start);
        budget.feedback(at(start, 510), 750, Some(RTT));
        for tick in 52..=75 {
            budget.sent(at(start, tick * 10), 1, 40, 0, 160);
        }
        assert!(budget.can_repeat_again(at(start, 750), 100));
        budget
    }

    #[test]
    fn queued_feedback_does_not_restart_the_second_copy_or_measured_clock() {
        let start = Instant::now();
        let mut delayed = funded_lower_source(start);
        let mut immediate = funded_lower_source(start);
        delayed.feedback_received(at(start, 1250), at(start, 750), 750, Some(RTT));
        immediate.feedback_received(at(start, 1250), at(start, 1250), 750, Some(RTT));
        assert!(!delayed.can_repeat_again(at(start, 1250), 100));
        assert!(immediate.can_repeat_again(at(start, 1250), 100));
        assert!(delayed
            .observed
            .allowance(at(start, 1499), Duration::ZERO)
            .is_some());
        assert!(delayed
            .observed
            .allowance(at(start, 1500), Duration::ZERO)
            .is_none());
        assert!(immediate
            .observed
            .allowance(at(start, 1500), Duration::ZERO)
            .is_some());
        // Repeated same-loss reports retain their actual newer receipt time.
        delayed.feedback_received(at(start, 1500), at(start, 1490), 750, Some(RTT));
        assert_eq!(
            delayed.observed.report.unwrap().received_at,
            at(start, 1490).into()
        );
    }

    #[test]
    fn stale_or_future_receipt_pauses_measured_permission_but_keeps_paid_savings() {
        let start = Instant::now();
        for received in [750, 1501] {
            let mut budget = funded_lower_source(start);
            let saved = budget.base_credit;
            assert!(saved >= 100);
            budget.feedback_received(at(start, 1500), at(start, received), 750, Some(RTT));
            assert!(budget.observed.report.is_none());
            assert!(budget
                .observed
                .allowance(at(start, 1500), Duration::ZERO)
                .is_none());
            assert!(!budget.can_repeat_again(at(start, 1500), 100));
            assert_eq!(budget.base_credit, saved);
            assert!(budget.can_repeat(at(start, 1500), 100));
        }
    }

    fn renewal_window(start: Instant) -> RepairBudget {
        let mut budget = funded_lower_source(start);
        for tick in 76..=324 {
            budget.sent(at(start, tick * 10), 1, 40, 1, 160);
            if tick % 25 == 0 && tick <= 275 {
                budget.feedback(at(start, tick * 10), 750, Some(RTT));
            }
        }
        budget
    }

    #[test]
    fn delayed_consumption_cannot_rejuvenate_capacity_or_shorten_the_byte_window() {
        let start = Instant::now();
        let mut delayed = renewal_window(start);
        let mut immediate = renewal_window(start);
        assert_eq!(delayed.observed.capacity.unwrap().at, at(start, 500).into());
        delayed.feedback_received(at(start, 3240), at(start, 3000), 750, Some(RTT));
        immediate.feedback_received(at(start, 3240), at(start, 3240), 750, Some(RTT));
        let late = delayed.observed.capacity.unwrap();
        let fresh = immediate.observed.capacity.unwrap();
        assert_eq!(late.at, at(start, 3000).into());
        assert_eq!(fresh.at, at(start, 3240).into());
        assert_eq!(late.bytes_per_sec, fresh.bytes_per_sec);
        assert_eq!(delayed.observed.report.unwrap().at, at(start, 3240));
        delayed.pause_source(at(start, 8000));
        immediate.pause_source(at(start, 8000));
        assert!(delayed.observed.capacity.is_none());
        assert!(immediate.observed.capacity.is_some());
    }

    #[test]
    fn lower_cadence_can_reinvest_measured_bytes_under_recent_loss() {
        let start = Instant::now();
        let mut budget = clean_source(start);
        assert!(!budget.admit(at(start, 510), 1, 100, 20, 0));
        // Finish the last clean interval with the old primary cadence.
        for tick in 51..=75 {
            budget.sent(at(start, tick * 10), 1, 160, 0, 0);
        }
        budget.feedback(at(start, 750), 300, Some(RTT));
        // At most 288 bytes of the former 320 bytes per 20 ms can be spent.
        assert!(!budget.admit(at(start, 750), 2, 155, 80, 0));
        assert!(budget.admit(at(start, 770), 2, 155, 80, 0));
        assert!(!budget.admit(at(start, 770), 2, 155, 134, 0));
        budget.sent(at(start, 770), 2, 155, 80, 0);
        // A burst with no elapsed media time cannot double-spend an allowance.
        assert!(!budget.admit(at(start, 770), 2, 155, 80, 0));
        budget.sent(at(start, 790), 2, 430, 0, 0);
        assert!(!budget.admit(at(start, 810), 2, 155, 80, 0));
        budget.sent(at(start, 810), 2, 155, 0, 0);
        assert!(budget.admit(at(start, 830), 2, 155, 80, 0));
    }

    #[test]
    fn increased_delay_idle_and_stale_evidence_disarm_repair() {
        let start = Instant::now();
        let mut budget = clean_source(start);
        budget.feedback(at(start, 510), 750, Some(Duration::from_millis(15)));
        assert!(!budget.admit(at(start, 520), 2, 155, 80, 0));
        budget.feedback(at(start, 535), 750, Some(RTT));
        assert!(budget.admit(at(start, 540), 2, 155, 80, 0));
        assert!(!budget.admit(at(start, 565), 2, 155, 80, 0));
        budget.sent(at(start, 565), 2, 155, 0, 0);
        assert!(!budget.admit(at(start, 585), 2, 155, 80, 0));

        let mut budget = clean_source(start);
        budget.feedback(at(start, 510), 750, Some(RTT));
        for tick in 26..=63 {
            budget.sent(at(start, tick * 20), 2, 138, 0, 0);
        }
        assert!(!budget.admit(at(start, 1280), 2, 138, 20, 0));
        budget.feedback(at(start, 1280), 500, None);
        assert!(!budget.admit(at(start, 1300), 2, 138, 20, 0));
    }

    #[test]
    fn a_delay_spike_vetoes_saved_carriers_before_capacity_is_known() {
        let start = Instant::now();
        let mut b = RepairBudget::default();
        b.feedback(start, 0, Some(RTT));
        for tick in 0..=20 {
            b.sent(at(start, tick * 10), 1, 150, 0, 160);
        }
        assert!(b.can_repeat(at(start, 200), 150));
        assert!(b.observed.capacity.is_none());
        b.feedback(at(start, 201), 300, Some(Duration::from_millis(22)));
        assert!(!b.spend_repeat(at(start, 202), 150, || unreachable!()));
        assert!(!b.admit(at(start, 210), 1, 60, 50, 160));
        for tick in 21..=114 {
            b.sent(at(start, tick * 10), 1, 150, 0, 160);
        }
        assert!(b.can_repeat(at(start, 1140), 150));
    }

    #[test]
    fn invalid_feedback_preserves_only_the_remaining_delay_veto() {
        let start = Instant::now();
        let mut budget = funded_lower_source(start);
        budget.feedback(at(start, 760), 0, Some(Duration::from_millis(25)));
        budget.sent(at(start, 760), 1, 140, 0, 160);
        // The worker passes this sentinel when a receipt has no usable timestamp.
        budget.feedback(at(start, 770), u16::MAX, None);
        assert!(budget.observed.capacity.is_none());
        assert!(budget.observed.report.is_none());
        for tick in 77..151 {
            let now = at(start, tick * 10);
            budget.sent(now, 1, 140, 0, 160);
            assert!(!budget.can_repeat(now, 140));
        }
        budget.feedback(at(start, 1509), u16::MAX, None);
        assert!(budget.under_pressure(at(start, 1509)));
        assert!(!budget.under_pressure(at(start, 1510)));
        budget.feedback(at(start, 1510), u16::MAX, None);
        assert!(budget.observed.pressure_until.is_none());
        for tick in 151..=157 {
            let now = at(start, tick * 10);
            budget.sent(now, 1, 140, 0, 160);
            assert_eq!(budget.can_repeat(now, 140), tick == 157);
        }
        assert!(!budget.can_repeat_again(at(start, 1570), 140));
    }

    #[test]
    fn sparse_or_unobserved_source_does_not_establish_a_rate() {
        let start = Instant::now();
        let mut budget = RepairBudget::default();
        budget.feedback(start, 0, Some(RTT));
        for tick in 1..=50 {
            if tick % 2 == 0 {
                budget.sent(at(start, tick * 10), 1, 160, 0, 0);
            }
            if tick % 25 == 0 {
                budget.feedback(at(start, tick * 10), 0, Some(RTT));
            }
        }
        budget.feedback(at(start, 510), 300, Some(RTT));
        assert!(!budget.admit(at(start, 520), 2, 138, 16, 0));
    }

    #[test]
    fn short_timing_gap_pauses_measured_protection_and_preserves_only_its_recent_ceiling() {
        let start = Instant::now();
        for loss in [300, 750] {
            let mut budget = clean_source(start);
            budget.feedback(at(start, 500), loss, Some(RTT));
            budget.sent(at(start, 510), 1, 80, 0, 80);
            assert!(budget.can_repeat(at(start, 510), 60));
            budget.feedback(at(start, 515), loss, None);
            for tick in 52..=162 {
                let now = at(start, tick * 10);
                assert!(!budget.admit(now, 1, 80, 1, 80));
                budget.sent(now, 1, 80, 0, 80);
                if tick % 25 == 0 {
                    budget.feedback(now, loss, None);
                }
            }
            let resumed = at(start, 1623);
            budget.feedback(resumed, loss, Some(RTT));
            assert!(!budget.can_repeat(resumed, 1));
            // Seven ms since timing returned at the proven 14,400 bytes/s.
            assert!(!budget.admit(at(start, 1630), 1, 80, 21, 80));
            assert!(budget.admit(at(start, 1630), 1, 80, 20, 80));
            budget.sent(at(start, 1630), 1, 80, 20, 80);
            assert!(budget.admit(at(start, 1640), 1, 80, 64, 80));
        }
    }

    #[test]
    fn resuming_timing_neither_ignores_new_delay_nor_renews_an_old_rate() {
        let start = Instant::now();
        let mut budget = clean_source(start);
        budget.feedback(at(start, 501), 750, None);
        for tick in 51..=560 {
            let now = at(start, tick * 10);
            if tick == 100 {
                budget.feedback(now, 750, Some(RTT * 3));
            }
            assert!(!budget.admit(now, 1, 80, 1, 80));
            budget.sent(now, 1, 80, 0, 80);
            if tick % 25 == 0 {
                budget.feedback(now, 750, None);
            }
        }
        budget.feedback(at(start, 5600), 750, Some(RTT));
        assert!(!budget.admit(at(start, 5610), 1, 80, 1, 80));
    }
    #[test]
    fn baseline_savings_protect_from_start_with_no_peer_sample_and_no_extra_budget() {
        let start = Instant::now();
        let mut budget = RepairBudget::default();
        let mut total = 0;
        let mut repairs = 0;
        for tick in 0..=100 {
            let now = at(start, tick * 10);
            let cost = if budget.admit(now, 1, 150, 80, 160) {
                repairs += 1;
                80
            } else {
                0
            };
            // Trying alternative history sizes does not spend until sent().
            assert_eq!(budget.admit(now, 1, 150, 80, 160), cost != 0);
            budget.sent(now, 1, 150, cost, 160);
            total += 150 + cost;
            assert!(total <= (tick as usize + 1) * 160);
        }
        assert_eq!(repairs, 12);
        assert!(!budget.admit(at(start, 1070), 1, 150, 80, 160));
    }

    #[test]
    fn clean_source_headroom_can_protect_the_first_loss_after_a_profile_change() {
        let start = Instant::now();
        let mut budget = clean_source(start);
        for tick in 26..=38 {
            budget.sent(at(start, tick * 20), 2, 138, 0, 138);
        }
        budget.feedback(at(start, 760), 0, Some(RTT));
        assert!(budget.admit(at(start, 780), 2, 138, 80, 138));
        budget.sent(at(start, 780), 2, 138, 80, 138);
    }

    #[test]
    fn sustained_loss_requires_fresh_evidence_and_can_keep_a_proven_rate() {
        let start = Instant::now();
        let mut budget = clean_source(start);
        budget.feedback(at(start, 510), 750, Some(RTT));
        let mut recovered = 0;
        for tick in 26..=430 {
            let now = at(start, tick * 20);
            let extra = if budget.admit(now, 2, 138, 80, 138) {
                80
            } else {
                0
            };
            if tick > 300 && extra != 0 {
                recovered += 1;
            }
            budget.sent(now, 2, 138, extra, 138);
            if tick % 12 == 0 {
                budget.feedback(now, 750, Some(RTT));
            }
        }
        assert!(recovered > 100);
        // A delay warning immediately clamps both measured and banked bursts.
        budget.feedback(at(start, 8610), 750, Some(Duration::from_millis(25)));
        assert!(!budget.admit(at(start, 8620), 2, 138, 80, 160));
        budget.sent(at(start, 8620), 2, 138, 0, 160);
        assert!(!budget.admit(at(start, 8640), 2, 138, 80, 160));
    }
    #[test]
    fn paired_and_jittered_callbacks_preserve_funded_repairs_and_time_bounds() {
        for gaps in [[10, 10], [0, 20], [20, 0], [8, 12]] {
            let start = Instant::now();
            let mut budget = RepairBudget::default();
            budget.observed.capacity = Some(Capacity {
                at: start.into(),
                bytes_per_sec: 16_000,
                rtt: RTT,
            });
            budget.observed.report = Some(Report {
                at: start,
                received_at: start.into(),
                loss_permille: 300,
                rtt: RTT,
            });
            budget.observed.usable = true;
            budget.sent(start, 1, 150, 0, 160);
            let mut ms = 0;
            let mut earned = [0, 0];
            let mut extras = 0;
            for index in 0..100 {
                ms += gaps[index % 2];
                let now = at(start, ms);
                if ms > 0 && index % 25 == 0 {
                    budget.feedback(now, 300, Some(RTT));
                }
                let allowance = budget.allowances(now, 1, 160).unwrap();
                let tick = [
                    allowance.base - budget.base_credit,
                    allowance.measured.unwrap() - budget.observed.credit,
                ];
                for (sum, step) in earned.iter_mut().zip(tick) {
                    assert!((0..=160).contains(&step));
                    *sum += step;
                    assert!(*sum <= ms as i64 * 16 && *sum <= (index as i64 + 1) * 160);
                }
                let cost = if budget.admit(now, 1, 150, 80, 160) {
                    80
                } else {
                    0
                };
                budget.sent(now, 1, 150, cost, 160);
                extras += cost;
            }
            assert!(extras >= 8 * 80, "{gaps:?}, {extras}");
            assert!(earned.into_iter().all(|sum| sum >= (ms as i64 - 10) * 16));
        }
    }

    #[test]
    fn surplus_cannot_fund_a_third_simultaneous_frame_a_new_cadence_or_an_idle_start() {
        let start = Instant::now();
        let mut budget = RepairBudget::default();
        budget.sent(start, 1, 150, 0, 160);
        let now = at(start, 30);
        budget.sent(now, 1, 150, 0, 160);
        assert_eq!(
            budget.allowances(now, 1, 175).unwrap().base,
            budget.base_credit
        );
        assert_eq!(
            budget.allowances(now, 2, 160).unwrap().base,
            budget.base_credit
        );
        assert_eq!(
            budget.allowances(now, 1, 160).unwrap().base - budget.base_credit,
            160
        );
        budget.sent(now, 1, 150, 0, 160);
        assert_eq!(
            budget.allowances(now, 1, 160).unwrap().base,
            budget.base_credit
        );
        budget.sent(now, 1, 150, 0, 160);
        assert!(budget.allowances(at(start, 61), 1, 160).is_none());
        budget.sent(at(start, 61), 1, 150, 0, 160);
        assert_eq!(budget.allowances(at(start, 61), 1, 160).unwrap().base, 0);
    }

    #[test]
    fn a_newly_usable_observed_rate_does_not_reprice_older_surplus_time() {
        let start = Instant::now();
        let mut budget = clean_source(start);
        let now = at(start, 520);
        budget.sent(now, 1, 150, 0, 0);
        budget.feedback(now, 300, Some(RTT));
        let allowance = budget.allowances(now, 1, 0).unwrap();
        assert_eq!(allowance.measured, Some(budget.observed.credit));
    }
}
