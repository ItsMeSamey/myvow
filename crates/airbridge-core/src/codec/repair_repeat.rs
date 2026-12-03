use crate::evidence_time::{Stamp, Time};
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use super::repair_budget::{RepairBudget, SecondCopyService};
use crate::{Peer, Shared, wire};

const SPACING: Duration = Duration::from_millis(3);
const NEXT_SPACING: Duration = Duration::from_millis(2);
const MIN_SEPARATION: Duration = Duration::from_millis(1);
// A late first copy can still arrive within the receiver's ordinary 8ms hold.
const FIRST_EXPIRY: Duration = Duration::from_millis(8);
const SECOND_EXPIRY: Duration = Duration::from_millis(6);
const MAX_BODY: usize = wire::MAX_FRAME - wire::OVERHEAD;

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) struct Scope {
    pub(crate) peer: Peer,
    pub(crate) generation: u64,
    pub(crate) source: u64,
}

/// Receipt for the actual Opus frame, captured before encoding.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct OpusPermit {
    pub(crate) scope: Scope,
    pub(crate) input_source: u64,
    pub(crate) settings: crate::send_codec_preference::RepeatSettings,
    pub(crate) encoding: crate::SentEncoding,
    #[cfg(feature = "audio-latency")]
    pub(crate) native_route: u64,
    #[cfg(feature = "audio-latency")]
    pub(crate) capture_epoch: u64,
}
#[derive(Clone, Copy)]
pub(crate) struct OpusRepeatCheck {
    pub(crate) permit: OpusPermit,
    pub(crate) due: Instant,
    pub(crate) expires: Instant,
    pub(crate) sent_age: Stamp,
    second_service: Option<SecondCopyService>,
}

fn opus_age_is_live(now: Time, sent: Stamp, second: bool) -> bool {
    if second {
        now.fresh(sent, SECOND_EXPIRY)
            && now.deadline_since(sent).is_some_and(|age| age < SECOND_EXPIRY)
    } else {
        now.fresh(sent, FIRST_EXPIRY)
    }
}
impl OpusRepeatCheck {
    pub(crate) fn timely(self, now: Time) -> bool {
        now.active >= self.due && now.active < self.expires
            && opus_age_is_live(now, self.sent_age, self.second_service.is_some())
            && self.second_service.is_none_or(|service| service.fresh(now))
    }
}

struct Repeat {
    due: Instant,
    expires: Instant,
    is_second: bool,
    opus: Option<OpusPermit>,
    sent_age: Option<Stamp>,
    kind: wire::Kind,
    len: usize,
    wire_bytes: usize,
    body: [u8; MAX_BODY],
}

/// At most two recent primaries can survive a batched capture callback.
/// Larger batches retain the newest two; fresh primary work always runs first.
pub(crate) struct PendingRepeat {
    active: [Option<Repeat>; 2],
    next_send: Option<Instant>,
    scope: Option<Scope>,
    deadline_expired: u64,
}

impl Default for PendingRepeat {
    fn default() -> Self {
        Self {
            active: [None, None],
            next_send: None,
            scope: None,
            deadline_expired: 0,
        }
    }
}

impl PendingRepeat {
    pub(crate) fn clear(&mut self) {
        self.active = [None, None];
        self.next_send = None;
        self.scope = None;
    }

    fn expire(&mut self, now: Instant) {
        for entry in &mut self.active {
            if entry.as_ref().is_some_and(|r| now >= r.expires) {
                self.deadline_expired += 1;
                *entry = None;
            }
        }
    }

    fn push(&mut self, repeat: Repeat) {
        // Prefer retaining first repairs over additional copies. On overflow,
        // retire the oldest first repair so newest primaries retain protection.
        let remove = self
            .active
            .iter()
            .position(Option::is_none)
            .or_else(|| {
                self.active
                    .iter()
                    .position(|r| r.as_ref().is_some_and(|r| r.is_second))
            })
            .unwrap_or(0);
        if remove == 0 {
            self.active[0] = self.active[1].take();
        }
        self.active[1] = Some(repeat);
    }

    /// Scope cancellation and bounded eviction are not deadline expiration.
    pub(crate) fn take_deadline_expired(&mut self) -> u64 {
        std::mem::take(&mut self.deadline_expired)
    }

    pub(crate) fn arm(
        &mut self,
        scope: Scope,
        sent: impl Into<Time>,
        kind: wire::Kind,
        body: &[u8],
        wire_bytes: usize,
        budget: &RepairBudget,
    ) {
        self.arm_inner(scope, sent.into(), kind, body, wire_bytes, budget, None, None);
    }

    pub(crate) fn arm_opus(
        &mut self, permit: OpusPermit, started: impl Into<Time>, sent: impl Into<Time>, kind: wire::Kind,
        body: &[u8], wire_bytes: usize, budget: &RepairBudget,
    ) {
        if kind != wire::Kind::Lc3Audio {
            #[cfg(feature = "audio-latency")]
            if kind != wire::Kind::TaggedLc3 { return; }
            #[cfg(not(feature = "audio-latency"))]
            return;
        }
        let started = started.into();
        let sent = sent.into();
        if permit.encoding.codec != crate::SendCodec::Opus
            || started.age.is_none_or(|stamp| !sent.fresh(stamp, FIRST_EXPIRY))
            || sent.active < started.active
            || sent.active + SPACING >= started.active + FIRST_EXPIRY
        { return; }
        self.arm_inner(permit.scope, sent, kind, body, wire_bytes, budget, Some(permit), Some(started));
    }

    fn arm_inner(
        &mut self, scope: Scope, sent: Time, kind: wire::Kind, body: &[u8],
        wire_bytes: usize, budget: &RepairBudget, opus: Option<OpusPermit>, started: Option<Time>,
    ) {
        if self.scope != Some(scope) {
            self.clear();
            self.scope = Some(scope);
        }
        self.expire(sent.active);
        let Some(kind) = kind.as_lc3_repeat() else {
            return;
        };
        if body.is_empty() || body.len() > MAX_BODY || !budget.can_repeat(sent, wire_bytes) {
            return;
        }
        let mut saved = [0; MAX_BODY];
        saved[..body.len()].copy_from_slice(body);
        self.push(Repeat {
            due: sent + SPACING,
            expires: started.unwrap_or(sent) + FIRST_EXPIRY,
            is_second: false,
            opus,
            sent_age: started.unwrap_or(sent).age,
            kind,
            len: body.len(),
            wire_bytes,
            body: saved,
        });
    }

    pub(crate) fn wait_time(&self, now: Instant) -> Duration {
        self.active
            .iter()
            .flatten()
            .map(|r| {
                let due = self.next_send.map_or(r.due, |gate| r.due.max(gate));
                due.min(r.expires).saturating_duration_since(now)
            })
            .min()
            .unwrap_or(Duration::MAX)
    }

    #[cfg(test)]
    pub(crate) fn send_due(
        &mut self,
        now: impl Into<Time>,
        scope: Scope,
        fresh_audio_ready: bool,
        budget: &mut RepairBudget,
        send: impl FnOnce(wire::Kind, &[u8]) -> bool,
    ) -> bool {
        let now = now.into();
        self.send_due_with_clock(now, scope, fresh_audio_ready, budget, Instant::now, send)
    }

    #[cfg(test)]
    pub(crate) fn send_due_with_clock(
        &mut self,
        now: impl Into<Time>,
        scope: Scope,
        fresh_audio_ready: bool,
        budget: &mut RepairBudget,
        clock: impl FnOnce() -> Instant,
        send: impl FnOnce(wire::Kind, &[u8]) -> bool,
    ) -> bool {
        self.send_due_with_permit(now, scope, fresh_audio_ready, budget, clock,
            |kind, body, _| send(kind, body))
    }

    pub(crate) fn send_due_with_permit(
        &mut self, now: impl Into<Time>, scope: Scope, fresh_audio_ready: bool,
        budget: &mut RepairBudget, clock: impl FnOnce() -> Instant,
        send: impl FnOnce(wire::Kind, &[u8], Option<OpusRepeatCheck>) -> bool,
    ) -> bool {
        let now = now.into();
        if self.scope.is_some_and(|saved| saved != scope) {
            self.clear();
            return false;
        }
        self.expire(now.active);
        // Opus also expires across suspend; LC3 retains its incumbent policy.
        for entry in &mut self.active {
            if entry.as_ref().is_some_and(|r| r.opus.is_some()
                && r.sent_age.is_none_or(|stamp| !opus_age_is_live(now, stamp, r.is_second))) {
                self.deadline_expired += 1;
                *entry = None;
            }
        }
        if fresh_audio_ready || self.next_send.is_some_and(|gate| now < gate) {
            return false;
        }
        let first_cost: usize = self
            .active
            .iter()
            .flatten()
            .filter(|r| !r.is_second)
            .map(|r| r.wire_bytes)
            .sum();
        let all_first_paid = budget.can_repeat(now, first_cost);
        // Recheck every copy against current feedback and the actual remaining
        // ledger. Individually arming two entries never reserves the same credit twice.
        let eligible = |r: &Repeat| {
            if r.is_second {
                budget.can_repeat_again(now, r.wire_bytes)
            } else {
                budget.can_repeat(now, r.wire_bytes)
            }
        };
        for entry in &mut self.active {
            if entry.as_ref().is_some_and(|r| !eligible(r)) {
                *entry = None;
            }
        }
        let first = self
            .active
            .iter()
            .position(|r| r.as_ref().is_some_and(|r| !r.is_second));
        let last = self
            .active
            .iter()
            .rposition(|r| r.as_ref().is_some_and(|r| !r.is_second));
        let selected = if all_first_paid { first } else { last }
            .or_else(|| self.active.iter().position(Option::is_some));
        let Some(selected) = selected else {
            return false;
        };
        let r = self.active[selected].as_ref().unwrap();
        if now < r.due {
            self.next_send = Some(r.due);
            return false;
        }
        let mut r = self.active[selected].take().unwrap();
        let proof = if let Some(permit) = r.opus {
            let second_service = if r.is_second {
                let Some(service) = budget.opus_second_service(now, r.wire_bytes) else { return false; };
                Some(service)
            } else {
                None
            };
            Some(OpusRepeatCheck {
                permit,
                due: r.due,
                expires: r.expires,
                sent_age: r.sent_age.unwrap(),
                second_service,
            })
        } else {
            None
        };
        let submitted = budget.spend_repeat(now, r.wire_bytes, || send(r.kind, &r.body[..r.len], proof));
        let completed = now.active.max(clock());
        // Pace attempts as well as successes to avoid a zero-time worker wake
        // when another entry is due after a failed first submission.
        self.next_send = Some(completed + MIN_SEPARATION);
        if !submitted {
            return false;
        }
        let second_enabled = r.opus.is_none_or(|permit| permit.settings.protection == 100);
        if second_enabled && !r.is_second && budget.can_repeat_again(now, r.wire_bytes) {
            r.due = (r.due + NEXT_SPACING).max(completed + MIN_SEPARATION);
            r.expires -= FIRST_EXPIRY - SECOND_EXPIRY;
            if r.due < r.expires {
                r.is_second = true;
                // Keep insertion order: another primary's first repair takes priority.
                self.active[selected] = Some(r);
            }
        }
        true
    }
}

impl Shared {
    /// Optional media must never wait behind a full kernel queue or share a
    /// ciphertext nonce with the original primary.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[cfg(test)]
    pub(crate) fn try_send_audio_repeat(
        &self,
        to: SocketAddr,
        kind: wire::Kind,
        body: &[u8],
    ) -> bool {
        self.try_send_audio_repeat_guarded(to, kind, body, None)
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    pub(crate) fn try_send_audio_repeat_guarded(
        &self, to: SocketAddr, kind: wire::Kind, body: &[u8],
        allowed: Option<&dyn Fn() -> bool>,
    ) -> bool {
        self.seal_repeat_if_current(kind, body, allowed, |frame| self.try_send_packet(to, frame))
    }

    pub(crate) fn seal_repeat_if_current(
        &self, kind: wire::Kind, body: &[u8], allowed: Option<&dyn Fn() -> bool>,
        handoff: impl FnOnce(&[u8]) -> bool,
    ) -> bool {
        if allowed.is_some_and(|check| !check()) { return false; }
        let mut packet = [0; wire::MAX_FRAME];
        let Some(frame) = self.wire.seal(kind, body, &mut packet) else { return false; };
        // A change during sealing cancels the optional packet. Its nonce stays
        // spent; only an accepted handoff consumes repair byte credit.
        if allowed.is_some_and(|check| !check()) { return false; }
        handoff(frame)
    }

    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    pub(crate) fn try_send_audio_repeat_guarded(
        &self, _: SocketAddr, _: wire::Kind, _: &[u8], _: Option<&dyn Fn() -> bool>,
    ) -> bool { false }

    pub(crate) fn opus_repeat_current(&self, permit: OpusPermit, kind: wire::Kind) -> bool {
        use std::sync::atomic::Ordering;
        if !self.peer_accepts_opus_repeat(permit.scope.generation)
            || self.repeat_settings() != Some(permit.settings)
            || self.capture_source.load(Ordering::Acquire) != permit.input_source
            || self.capture_expired.load(Ordering::Acquire)
            || self.stopped.load(Ordering::Acquire) || !self.connected.load(Ordering::Acquire)
            || self.peer.try_lock().ok().is_none_or(|p| p.current != Some(permit.scope.peer) || p.retired_unbound)
            || self.sent_encoding.try_lock().ok().is_none_or(|p| *p != Some(permit.encoding))
        { return false; }
        #[cfg(feature = "audio-latency")]
        if self.latency.capture_after.load(Ordering::Acquire) != permit.scope.source
            || self.latency.native_capture_route.load(Ordering::Acquire) != permit.native_route
            || self.latency.epoch.load(Ordering::Acquire) != permit.capture_epoch
            || (matches!(kind, wire::Kind::TaggedLc3 | wire::Kind::TaggedLc3Repeat)
                && !self.latency.peer_support.load(Ordering::Acquire))
        { return false; }
        #[cfg(not(feature = "audio-latency"))]
        let _ = kind;
        true
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    pub(crate) fn try_send_packet(&self, to: SocketAddr, frame: &[u8]) -> bool {
        rustix::net::sendto(&self.socket, frame, rustix::net::SendFlags::DONTWAIT, &to)
            .is_ok_and(|len| len == frame.len())
    }

    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    #[cfg(test)]
    pub(crate) fn try_send_audio_repeat(&self, _: SocketAddr, _: wire::Kind, _: &[u8]) -> bool {
        false
    }

    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    pub(crate) fn try_send_packet(&self, _: SocketAddr, _: &[u8]) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::{
        self, Arrival, Playback, PrimaryDecoder, PrimaryEncoder, PrimaryEncoding, repair,
    };

    fn scope() -> Scope {
        Scope {
            peer: Peer {
                addr: "[::1]:49760".parse().unwrap(),
                epoch: [1; 16],
            },
            generation: 4,
            source: 9,
        }
    }

    fn ms(value: u64) -> Duration {
        Duration::from_millis(value)
    }

    fn after_healthy_rate(start: Instant, earlier_wire: usize, loss: u16) -> RepairBudget {
        let mut b = RepairBudget::default();
        b.feedback(start, 0, Some(ms(8)));
        for tick in 1..=75 {
            let now = start + ms(tick * 10);
            b.sent(now, 1, earlier_wire, 0, earlier_wire);
            if tick % 25 == 0 {
                b.feedback(now, if tick == 75 { loss } else { 0 }, Some(ms(8)));
            }
        }
        b
    }

    #[test]
    fn paired_distinct_units_keep_both_paid_first_repairs() {
        let start = Instant::now();
        let mut budget = RepairBudget::default();
        // Earn 300 real saved bytes: enough for two 150-byte carriers.
        for tick in 0..=30 {
            budget.sent(start + ms(tick * 10), 1, 150, 0, 160);
        }
        let now = start + ms(300);
        let mut proof = RepairBudget::default();
        for tick in 0..=30 {
            proof.sent(start + ms(tick * 10), 1, 150, 0, 160);
        }
        assert!(proof.spend_repeat(now, 150, || true));
        assert!(proof.spend_repeat(now, 150, || true));
        let mut pending = PendingRepeat::default();
        let first = [1, 2, 3, 4];
        let second = [9, 8, 7, 6];
        pending.arm(scope(), now, wire::Kind::Lc3Audio, &first, 150, &budget);
        // A ready primary has priority, but its predecessor remains useful.
        assert!(!pending.send_due(now, scope(), true, &mut budget, |_, _| unreachable!()));
        pending.arm(scope(), now, wire::Kind::Lc3Audio, &second, 150, &budget);
        let mut copies = Vec::new();
        for delay in [3, 4] {
            assert!(pending.send_due_with_clock(
                now + ms(delay),
                scope(),
                false,
                &mut budget,
                || now + ms(delay),
                |kind, body| {
                    assert_eq!(kind, wire::Kind::Lc3Repeat);
                    copies.push(body.to_vec());
                    true
                }
            ));
        }
        assert_eq!(copies, [first.to_vec(), second.to_vec()]);
        assert!(!budget.can_repeat(now + ms(4), 150));
        assert_eq!(pending.wait_time(now + ms(4)), Duration::MAX);
    }

    #[test]
    fn pair_retention_preserves_scarce_credit_newest_priority() {
        let start = Instant::now();
        for (saved, expected) in [(299, vec![2]), (300, vec![1, 2])] {
            let mut budget = RepairBudget::default();
            budget.sent(start, 1, 150, 0, 150 + saved);
            let now = start + ms(10);
            budget.sent(now, 1, 150, 0, 150 + saved);
            let mut pending = PendingRepeat::default();
            pending.arm(scope(), now, wire::Kind::Lc3Audio, &[1], 150, &budget);
            pending.arm(scope(), now, wire::Kind::Lc3Audio, &[2], 150, &budget);
            let mut actual = Vec::new();
            for delay in [3, 4] {
                pending.send_due_with_clock(
                    now + ms(delay),
                    scope(),
                    false,
                    &mut budget,
                    || now + ms(delay),
                    |_, body| {
                        actual.push(body[0]);
                        true
                    },
                );
            }
            assert_eq!(actual, expected, "saved {saved}");
        }
    }

    #[test]
    fn pair_retention_bounds_scope_spacing_and_failed_submissions() {
        let start = Instant::now();
        let now = start + ms(10);
        let funded = || {
            let mut b = RepairBudget::default();
            b.sent(start, 1, 150, 0, 450);
            b.sent(now, 1, 150, 0, 450);
            b
        };
        let arm = |p: &mut PendingRepeat, b: &RepairBudget, id| {
            p.arm(scope(), now, wire::Kind::Lc3Audio, &[id], 150, b);
        };
        // More than two queued primaries keeps the newest two only.
        let mut b = funded();
        let mut p = PendingRepeat::default();
        for id in 1..=3 {
            arm(&mut p, &b, id);
        }
        let completed = now + Duration::from_micros(4_500);
        assert!(p.send_due_with_clock(
            now + ms(3),
            scope(),
            false,
            &mut b,
            || completed,
            |_, bytes| {
                assert_eq!(bytes, &[2]);
                true
            }
        ));
        assert_eq!(p.wait_time(completed), ms(1));
        assert!(!p.send_due(now + ms(5), scope(), false, &mut b, |_, _| unreachable!()));
        assert!(p.send_due_with_clock(
            completed + ms(1),
            scope(),
            false,
            &mut b,
            || completed + ms(1),
            |_, bytes| {
                assert_eq!(bytes, &[3]);
                true
            }
        ));
        assert!(!b.can_repeat(now + ms(6), 150));

        // Failure removes only the attempted repair and spends no saved bytes.
        let mut b = funded();
        let mut p = PendingRepeat::default();
        arm(&mut p, &b, 1);
        arm(&mut p, &b, 2);
        assert!(!p.send_due(now + ms(3), scope(), false, &mut b, |_, _| false));
        assert!(b.can_repeat(now + ms(3), 300));
        assert_eq!(p.wait_time(now + ms(3)), ms(1));
        assert!(p.send_due_with_clock(
            now + ms(4),
            scope(),
            false,
            &mut b,
            || now + ms(4),
            |_, bytes| {
                assert_eq!(bytes, &[2]);
                true
            }
        ));
        assert!(b.can_repeat(now + ms(4), 150));

        // Scope retirement removes both entries, including the spacing gate.
        for field in 0..3 {
            let mut b = funded();
            let mut p = PendingRepeat::default();
            arm(&mut p, &b, 1);
            arm(&mut p, &b, 2);
            let mut changed = scope();
            match field {
                0 => changed.source += 1,
                1 => changed.generation += 1,
                _ => changed.peer.epoch = [2; 16],
            }
            assert!(!p.send_due(now + ms(3), changed, false, &mut b, |_, _| unreachable!()));
            assert_eq!(p.wait_time(now), Duration::MAX);
            assert_eq!(p.take_deadline_expired(), 0);
            assert!(b.can_repeat(now, 300));
        }
        let mut b = funded();
        let mut p = PendingRepeat::default();
        arm(&mut p, &b, 1);
        arm(&mut p, &b, 2);
        // A real intervening charge revokes joint funding after enqueue.
        assert!(b.spend_repeat(now, 150, || true));
        assert!(p.send_due_with_clock(
            now + ms(3),
            scope(),
            false,
            &mut b,
            || now + ms(3),
            |_, bytes| {
                assert_eq!(bytes, &[2]);
                true
            }
        ));
        assert!(!p.send_due(now + ms(4), scope(), false, &mut b, |_, _| unreachable!()));
        assert_eq!(p.wait_time(now + ms(4)), Duration::MAX);
    }

    #[test]
    fn pair_waits_for_newest_when_scarce_and_expires_each_old_entry() {
        let start = Instant::now();
        let now = start + ms(10);
        let mut b = RepairBudget::default();
        b.sent(start, 1, 150, 0, 449);
        b.sent(now, 1, 150, 0, 449);
        let mut p = PendingRepeat::default();
        p.arm(scope(), now, wire::Kind::Lc3Audio, &[1], 150, &b);
        p.arm(scope(), now + ms(2), wire::Kind::Lc3Audio, &[2], 150, &b);
        assert!(!p.send_due(now + ms(3), scope(), false, &mut b, |_, _| unreachable!()));
        assert_eq!(p.wait_time(now + ms(3)), ms(2));
        assert!(b.can_repeat(now + ms(3), 299));
        assert!(p.send_due_with_clock(
            now + ms(5),
            scope(),
            false,
            &mut b,
            || now + ms(5),
            |_, bytes| {
                assert_eq!(bytes, &[2]);
                true
            }
        ));
        assert!(!p.send_due(now + ms(6), scope(), false, &mut b, |_, _| unreachable!()));
        assert_eq!(p.wait_time(now + ms(6)), Duration::MAX);

        let mut p = PendingRepeat::default();
        let mut b = RepairBudget::default();
        b.sent(start, 1, 150, 0, 450);
        b.sent(now, 1, 150, 0, 450);
        p.arm(scope(), now, wire::Kind::Lc3Audio, &[1], 150, &b);
        p.arm(scope(), now, wire::Kind::Lc3Audio, &[2], 150, &b);
        assert!(!p.send_due(now + ms(8), scope(), true, &mut b, |_, _| unreachable!()));
        assert_eq!(p.take_deadline_expired(), 2);
        assert_eq!(p.take_deadline_expired(), 0);
        assert_eq!(p.wait_time(now + ms(8)), Duration::MAX);
        assert!(b.can_repeat(now + ms(8), 300));
    }

    #[test]
    fn extra_copy_requires_both_severe_current_loss_and_paid_measured_headroom() {
        const WIRE: usize = 132;
        let start = Instant::now();
        let now = start + ms(770);
        let payload = [7; 56];
        for (healthy_wire, loss, eligible) in
            [(254, 250, true), (254, 249, false), (150, 750, false)]
        {
            let mut b = after_healthy_rate(start, healthy_wire, loss);
            b.sent(now, 2, WIRE, 0, 140);
            let mut p = PendingRepeat::default();
            p.arm(scope(), now, wire::Kind::Lc3Audio, &payload, WIRE, &b);
            assert!(
                p.send_due(now + ms(3), scope(), false, &mut b, |_, bytes| bytes
                    == payload)
            );
            assert_eq!(p.wait_time(now + ms(3)) == ms(2), eligible);
            assert!(!p.send_due(now + ms(4), scope(), false, &mut b, |_, _| unreachable!()));
            assert_eq!(
                p.send_due(now + ms(5), scope(), false, &mut b, |_, bytes| bytes
                    == payload),
                eligible
            );
            assert_eq!(p.wait_time(now + ms(5)), Duration::MAX);
            assert!(!p.send_due(now + ms(5), scope(), false, &mut b, |_, _| unreachable!()));
        }
        // Fresh severe loss by itself cannot spend saved baseline credit twice.
        let mut b = RepairBudget::default();
        for tick in 0..36 {
            let t = start + ms(tick * 20);
            b.sent(t, 2, WIRE, 0, WIRE + 8);
        }
        let t = start + ms(700);
        b.feedback(t, 750, Some(ms(8)));
        let mut p = PendingRepeat::default();
        p.arm(scope(), t, wire::Kind::Lc3Audio, &payload, WIRE, &b);
        assert!(p.send_due(t + ms(3), scope(), false, &mut b, |_, _| true));
        assert!(b.can_repeat(t + ms(3), WIRE));
        assert_eq!(p.wait_time(t + ms(3)), Duration::MAX);

        // A stable capacity estimate can outlive its loss observation. Spending
        // additional measured credit requires a fresh severe report.
        let mut b = after_healthy_rate(start, 254, 750);
        for tick in 1..=26 {
            b.sent(start + ms(750 + tick * 20), 2, WIRE, 0, WIRE);
        }
        let now = start + ms(1270);
        let mut p = PendingRepeat::default();
        p.arm(scope(), now, wire::Kind::Lc3Audio, &payload, WIRE, &b);
        assert!(p.send_due(now + ms(3), scope(), false, &mut b, |_, _| true));
        assert!(b.can_repeat(now + ms(3), WIRE));
        assert_eq!(p.wait_time(now + ms(3)), Duration::MAX);
    }

    #[test]
    fn second_copy_rechecks_feedback_and_spacing_after_the_first_submit() {
        let start = Instant::now();
        let now = start + ms(770);
        for (updated_loss, rtt) in [(250, Some(ms(27))), (0, Some(ms(8))), (750, None)] {
            let mut b = after_healthy_rate(start, 254, 300);
            b.sent(now, 2, 132, 0, 140);
            let mut p = PendingRepeat::default();
            p.arm(scope(), now, wire::Kind::Lc3Audio, &[7; 56], 132, &b);
            assert!(p.send_due(now + ms(3), scope(), false, &mut b, |_, _| true));
            assert_eq!(p.wait_time(now + ms(3)), ms(2));
            b.feedback(now + ms(4), updated_loss, rtt);
            assert!(!p.send_due(now + ms(5), scope(), false, &mut b, |_, _| unreachable!()));
            assert_eq!(p.wait_time(now + ms(5)), Duration::MAX);
        }
        let mut b = after_healthy_rate(start, 254, 300);
        b.sent(now, 2, 132, 0, 140);
        let mut p = PendingRepeat::default();
        p.arm(scope(), now, wire::Kind::Lc3Audio, &[7; 56], 132, &b);
        let delayed = now + Duration::from_micros(4_800);
        assert!(p.send_due(delayed, scope(), false, &mut b, |_, _| true));
        assert_eq!(p.wait_time(delayed), ms(1));
        assert!(!p.send_due(now + ms(5), scope(), false, &mut b, |_, _| unreachable!()));
        assert!(p.send_due(delayed + ms(1), scope(), false, &mut b, |_, _| true));
    }

    #[test]
    fn funded_second_copy_expires_at_six_milliseconds() {
        let start = Instant::now();
        let now = start + ms(770);
        let mut budget = after_healthy_rate(start, 254, 300);
        budget.sent(now, 2, 132, 0, 140);
        let mut pending = PendingRepeat::default();
        pending.arm(scope(), now, wire::Kind::Lc3Audio, &[7; 56], 132, &budget);
        assert!(pending.send_due(now + ms(3), scope(), false, &mut budget, |_, _| true));
        assert_eq!(pending.wait_time(now + ms(3)), ms(2));
        assert!(!pending.send_due(now + ms(6), scope(), false, &mut budget, |_, _| unreachable!()));
        assert_eq!(pending.take_deadline_expired(), 1);
        assert!(budget.can_repeat_again(now + ms(6), 132));
    }

    #[test]
    fn high_rate_stereo_current_copy_beats_the_steady_deadline_within_its_wire_budget() {
        verify_high_rate_stereo_repeat(ms(3), ms(3));
    }

    #[test]
    fn funded_late_first_copy_recovers_before_the_ordinary_deadline() {
        verify_high_rate_stereo_repeat(ms(7), Duration::from_micros(7_500));
    }

    fn verify_high_rate_stereo_repeat(worker: Duration, arrival: Duration) {
        let start = Instant::now();
        let rate = 160_000;
        let plan = PrimaryEncoding::with_budget(rate, repair::primary_bitrate(rate, 100), 1);
        let nominal_bytes = rate as usize / 800;
        let mut encoder = PrimaryEncoder::new().unwrap();
        let mut original = Playback::new(PrimaryDecoder::new().unwrap(), start);
        let mut received = Playback::new(PrimaryDecoder::new().unwrap(), start);
        let mut sender = repair::AudioRepair::default();
        let link = scope();
        let overhead = 48 + wire::OVERHEAD + codec::HEADER;
        let mut copies = 0;
        let mut sent_bytes = 0;
        for index in 0..62 {
            let now = start + ms(index * 10);
            let pcm = std::array::from_fn::<_, { codec::FRAME_SAMPLES }, _>(|sample| {
                let t = (index * 480 + sample as u64 / 2) as f32;
                let frequency = if sample % 2 == 0 { 0.033 } else { 0.051 };
                (t.mul_add(frequency, 0.2).sin() * 6000.0) as i16
            });
            let mut coded = [0; codec::MAX_PACKET];
            let size = encoder.encode(&pcm, plan, &mut coded).unwrap();
            assert_eq!(size, 174);
            assert!(2 * size + 1 > codec::MAX_PACKET);
            let plain_wire = overhead + size;
            assert!(plain_wire > 240);
            let id = repair::FrameIdentity {
                sequence: index,
                slots: 1,
                format: plan.format,
                source: link.source,
            };
            let mut body = codec::typed_header(index, true, 1, plan.format, false).to_vec();
            body.extend_from_slice(&coded[..size]);
            assert!(sender.send(
                repair::Carrier {
                    id,
                    now: now.into(),
                    signal: true,
                    current_source: true,
                    overhead,
                    nominal_codec_bytes: nominal_bytes,
                },
                &coded[..size],
                |protected, bytes| {
                    assert!(!protected);
                    assert_eq!(bytes, &body[codec::HEADER..]);
                    true
                }
            ));
            sent_bytes += plain_wire;
            let eligible = sender.wants_repeat(now, plain_wire);
            let omit = copies == 0 && eligible;
            // Give the intact reference the same arrival variation so its
            // existing clock-slew renders the same number of PCM samples.
            original.ingest(&body, if omit { now + arrival } else { now });
            if !omit {
                received.ingest(&body, now);
            }
            sender.arm_repeat(link, now, wire::Kind::Lc3Audio, &body, plain_wire);
            assert!(!sender.repeat_due(now + ms(2), link, false, |_, _| unreachable!()));
            let sent = sender.repeat_due(now + worker, link, false, |kind, repeat| {
                assert_eq!(kind, wire::Kind::Lc3Repeat);
                assert_eq!(repeat, body);
                let arrived = received.ingest_repeat(repeat, now + arrival, None);
                assert_eq!(
                    arrived,
                    if omit {
                        Arrival::Repeat
                    } else {
                        Arrival::Ignored
                    }
                );
                true
            });
            assert_eq!(sent, eligible);
            if sent {
                copies += 1;
                sent_bytes += plain_wire;
            }
            // Both receivers have the ordinary 8ms deadline and the next primary arrives at 10ms.
            let mut golden = Vec::new();
            original.drain(now + ms(8), |p, concealed| {
                assert!(!concealed);
                golden.extend_from_slice(p);
            });
            let mut recovered = Vec::new();
            received.drain(now + ms(8), |p, concealed| {
                assert!(!concealed);
                recovered.extend_from_slice(p);
            });
            if omit {
                assert!(
                    !recovered.is_empty(),
                    "protected omission missed its regular 8ms render"
                );
            }
            assert_eq!(
                golden.len(),
                recovered.len(),
                "rendered length at slot {index}"
            );
            assert!(golden == recovered, "audio differed at slot {index}");
            assert!(sent_bytes <= (index as usize + 1) * (overhead + nominal_bytes));
        }
        // Drain only real pending audio. A speculative post-stream drain
        // would intentionally generate PLC for a source frame never produced.
        if !received.blocks.is_empty() {
            let final_due = received.deadline.unwrap();
            let mut final_pcm = Vec::new();
            received.drain(final_due, |p, concealed| {
                assert!(!concealed);
                final_pcm.extend_from_slice(p);
            });
            original.drain(final_due, |p, concealed| {
                assert!(!concealed);
                assert!(p == final_pcm);
            });
        }
        let evidence = received.take_decode_evidence();
        assert_eq!(evidence.original_frames, 61 * 480);
        assert_eq!(evidence.fec_frames, 480);
        assert_eq!(evidence.plc_frames, 0);
        // A 274-byte IPv6 carrier spends the 26 B saved per 10 ms slot.
        assert_eq!(copies, 5);
        assert_eq!(sent_bytes, (62 + 5) * 274);
    }

    #[test]
    fn scarce_budget_expiration_new_audio_and_failed_submission_never_charge_a_repeat() {
        let start = Instant::now();
        let mut budget = RepairBudget::default();
        let mut pending = PendingRepeat::default();
        let link = scope();
        let payload = [7; 74];
        let wire = 150;
        for n in 0..=30 {
            let now = start + ms(n * 10);
            budget.sent(now, 1, wire, 0, wire);
            pending.arm(link, now, wire::Kind::Lc3Audio, &payload, wire, &budget);
            assert_eq!(pending.wait_time(now), Duration::MAX);
        }
        for n in 31..=45 {
            budget.sent(start + ms(n * 10), 1, wire, 0, wire + 10);
        }
        let now = start + ms(450);
        assert!(budget.can_repeat(now, wire));
        let changed = Scope {
            generation: link.generation + 1,
            ..link
        };
        let routed = Scope {
            source: link.source + 1,
            ..link
        };
        let mut new_peer = link;
        new_peer.peer.epoch = [3; 16];
        for (scope, delay, fresh) in [
            (changed, 3, false),
            (routed, 3, false),
            (new_peer, 3, false),
            (link, 8, false),
        ] {
            pending.arm(link, now, wire::Kind::Lc3Audio, &payload, wire, &budget);
            assert_eq!(pending.wait_time(now), ms(3));
            assert!(!pending.send_due(
                now + ms(delay),
                scope,
                fresh,
                &mut budget,
                |_, _| unreachable!()
            ));
            assert_eq!(pending.wait_time(now), Duration::MAX);
            assert_eq!(
                pending.take_deadline_expired(),
                u64::from(scope == link && !fresh && delay == 8)
            );
            assert_eq!(pending.take_deadline_expired(), 0);
            assert!(budget.can_repeat(now, wire));
        }
        pending.arm(link, now, wire::Kind::Lc3Audio, &payload, wire, &budget);
        for delay in [3, 7] {
            assert!(!pending.send_due(
                now + ms(delay),
                link,
                true,
                &mut budget,
                |_, _| unreachable!()
            ));
            assert!(budget.can_repeat(now, wire));
        }
        assert!(!pending.send_due(now + ms(8), link, true, &mut budget, |_, _| unreachable!()));
        assert_eq!(pending.take_deadline_expired(), 1);
        assert_eq!(pending.wait_time(now + ms(8)), Duration::MAX);
        pending.arm(link, now, wire::Kind::Lc3Audio, &payload, wire, &budget);
        assert!(!pending.send_due(now + ms(3), link, false, &mut budget, |_, _| false));
        assert_eq!(pending.wait_time(now), Duration::MAX);
        assert_eq!(pending.take_deadline_expired(), 0);
        assert!(budget.can_repeat(now, wire));
        pending.arm(
            link,
            now + ms(4),
            wire::Kind::Lc3Audio,
            &payload,
            wire,
            &budget,
        );
        assert!(
            pending.send_due(now + ms(7), link, false, &mut budget, |_, body| body
                == payload)
        );
        assert!(!budget.can_repeat(now, wire));
        assert!(!budget.spend_repeat(now, wire, || unreachable!()));
    }
}

#[cfg(test)]
#[path = "repair_repeat/tests_second_pcm.rs"]
mod tests_second_pcm;
