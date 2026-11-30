use std::net::SocketAddr;
use std::time::{Duration, Instant};

use super::repair_budget::RepairBudget;
use crate::{wire, Peer, Shared};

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

struct Repeat {
    scope: Scope,
    due: Instant,
    expires: Instant,
    is_second: bool,
    kind: wire::Kind,
    len: usize,
    wire_bytes: usize,
}

/// A single recently sent primary can be protected before its successor exists.
pub(crate) struct PendingRepeat {
    active: Option<Repeat>,
    body: [u8; MAX_BODY],
    deadline_expired: u64,
}

impl Default for PendingRepeat {
    fn default() -> Self {
        Self {
            active: None,
            body: [0; MAX_BODY],
            deadline_expired: 0,
        }
    }
}

impl PendingRepeat {
    pub(crate) fn clear(&mut self) {
        self.active = None;
    }

    /// Only explicit live-scope deadline checks count here. Replacing a pending
    /// copy with fresh audio or clearing its source is cancellation, not expiry.
    pub(crate) fn take_deadline_expired(&mut self) -> u64 {
        std::mem::take(&mut self.deadline_expired)
    }

    pub(crate) fn arm(
        &mut self,
        scope: Scope,
        sent: Instant,
        kind: wire::Kind,
        body: &[u8],
        wire_bytes: usize,
        budget: &RepairBudget,
    ) {
        self.clear();
        let Some(kind) = kind.as_lc3_repeat() else {
            return;
        };
        if body.is_empty() || body.len() > MAX_BODY || !budget.can_repeat(sent, wire_bytes) {
            return;
        }
        self.body[..body.len()].copy_from_slice(body);
        self.active = Some(Repeat {
            scope,
            due: sent + SPACING,
            expires: sent + FIRST_EXPIRY,
            is_second: false,
            kind,
            len: body.len(),
            wire_bytes,
        });
    }

    pub(crate) fn wait_time(&self, now: Instant) -> Duration {
        self.active
            .as_ref()
            .map_or(Duration::MAX, |r| r.due.saturating_duration_since(now))
    }

    #[cfg(test)]
    pub(crate) fn send_due(
        &mut self,
        now: Instant,
        scope: Scope,
        fresh_audio_ready: bool,
        budget: &mut RepairBudget,
        send: impl FnOnce(wire::Kind, &[u8]) -> bool,
    ) -> bool {
        self.send_due_with_clock(now, scope, fresh_audio_ready, budget, Instant::now, send)
    }

    pub(crate) fn send_due_with_clock(
        &mut self,
        now: Instant,
        scope: Scope,
        fresh_audio_ready: bool,
        budget: &mut RepairBudget,
        clock: impl FnOnce() -> Instant,
        send: impl FnOnce(wire::Kind, &[u8]) -> bool,
    ) -> bool {
        let Some(r) = self.active.as_ref() else {
            return false;
        };
        if r.scope != scope || fresh_audio_ready {
            self.clear();
            return false;
        }
        if now >= r.expires {
            self.deadline_expired += 1;
            self.clear();
            return false;
        }
        if now < r.due {
            return false;
        }
        let mut r = self.active.take().unwrap();
        if r.is_second && !budget.can_repeat_again(now, r.wire_bytes) {
            return false;
        }
        if !budget.spend_repeat(now, r.wire_bytes, || send(r.kind, &self.body[..r.len])) {
            return false;
        }
        if !r.is_second && budget.can_repeat_again(now, r.wire_bytes) {
            let completed = now.max(clock());
            r.due = (r.due + NEXT_SPACING).max(completed + MIN_SEPARATION);
            r.expires -= FIRST_EXPIRY - SECOND_EXPIRY;
            if r.due < r.expires {
                r.is_second = true;
                self.active = Some(r);
            }
        }
        true
    }
}

impl Shared {
    /// Optional media must never wait behind a full kernel queue or share a
    /// ciphertext nonce with the original primary.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    pub(crate) fn try_send_audio_repeat(
        &self,
        to: SocketAddr,
        kind: wire::Kind,
        body: &[u8],
    ) -> bool {
        let mut packet = [0; wire::MAX_FRAME];
        let Some(frame) = self.wire.seal(kind, body, &mut packet) else {
            return false;
        };
        self.try_send_packet(to, frame)
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    pub(crate) fn try_send_packet(&self, to: SocketAddr, frame: &[u8]) -> bool {
        rustix::net::sendto(&self.socket, frame, rustix::net::SendFlags::DONTWAIT, &to)
            .is_ok_and(|len| len == frame.len())
    }

    #[cfg(not(any(target_os = "linux", target_os = "android")))]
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
        self, repair, Arrival, Playback, PrimaryDecoder, PrimaryEncoder, PrimaryEncoding,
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
                    now,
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
            (link, 3, true),
            (link, 7, true),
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
        assert!(!pending.send_due(now + ms(3), link, false, &mut budget, |_, _| false));
        assert_eq!(pending.wait_time(now), Duration::MAX);
        assert_eq!(pending.take_deadline_expired(), 0);
        assert!(budget.can_repeat(now, wire));
        pending.arm(link, now, wire::Kind::Lc3Audio, &payload, wire, &budget);
        assert!(
            pending.send_due(now + ms(3), link, false, &mut budget, |_, body| body
                == payload)
        );
        assert!(!budget.can_repeat(now, wire));
        assert!(!budget.spend_repeat(now, wire, || unreachable!()));
    }
}

#[cfg(test)]
#[path = "repair_repeat/tests_second_pcm.rs"]
mod tests_second_pcm;
