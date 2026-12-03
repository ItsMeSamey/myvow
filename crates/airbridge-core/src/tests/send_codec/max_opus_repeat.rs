//! Sender scheduling only. All handoffs and clock samples are local observations.
use super::*;
use codec::repair_budget::RepairBudget;
use codec::repair_repeat::{OpusPermit, PendingRepeat, Scope};

fn ms(n: u64) -> Duration { Duration::from_millis(n) }

struct Source {
    body: Vec<u8>,
    gross: usize,
    permit: OpusPermit,
}

impl Source {
    fn new(protection: u8, sequence: u64) -> Self {
        let rate = codec::Rate::default();
        let plan = codec::PrimaryEncoding::selected(
            rate, protection, SendCodec::Opus, 24, SendChannels::Stereo, OpusSignal::Music,
        );
        let pcm: [i16; codec::FRAME_SAMPLES] = std::array::from_fn(|i| {
            let t = ((i / CHANNELS) as f32 + sequence as f32) * if i % CHANNELS == 0 { 0.13 } else { 0.17 };
            (3000.0 * t.sin()) as i16
        });
        let mut encoded = [0; codec::MAX_PACKET];
        let size = codec::PrimaryEncoder::new().unwrap().encode(&pcm, plan, &mut encoded).unwrap();
        let mut body = codec::typed_header(sequence, true, 1, plan.format, false).to_vec();
        body.extend_from_slice(&encoded[..size]);
        let gross = body.len() + wire::OVERHEAD + 28;
        let scope = Scope {
            peer: Peer { addr: bind(), epoch: [3; 16] }, generation: 4, source: 9,
        };
        Self {
            body, gross,
            permit: OpusPermit {
                scope, input_source: 1,
                settings: send_codec_preference::RepeatSettings::opus_sender_fixture(protection),
                encoding: SentEncoding {
                    generation: 4, source: 1, codec: SendCodec::Opus, bitrate: plan.bitrate() as u32,
                },
                #[cfg(feature = "audio-latency")]
                native_route: 1,
                #[cfg(feature = "audio-latency")]
                capture_epoch: 1,
            },
        }
    }

    fn arm(&self, pending: &mut PendingRepeat, start: Instant, sent: Instant, budget: &RepairBudget) {
        pending.arm_opus(self.permit, start, sent, Kind::Lc3Audio, &self.body, self.gross, budget);
    }

    fn poll(
        &self, pending: &mut PendingRepeat, budget: &mut RepairBudget,
        poll: EvidenceTime, terminal: EvidenceTime, fresh_audio: bool, allow_handoff: bool,
    ) -> bool {
        pending.send_due_with_permit(poll, self.permit.scope, fresh_audio, budget, || terminal.active,
            |kind, body, check| {
                assert_eq!(kind, Kind::Lc3Repeat);
                assert_eq!(body, self.body.as_slice());
                let check = check.expect("Opus handoff needs its original permit");
                assert!(check.permit == self.permit);
                check.timely(poll) && allow_handoff && check.timely(terminal)
            })
    }
}

// Three 250 ms reports establish the measured reference. Every primary below
// is one 10 ms source. The low-width run earns service at its actual cadence.
fn trained(start: Instant, target: Duration, gross: usize, loss: u16, renew: bool) -> RepairBudget {
    let mut budget = RepairBudget::default();
    budget.feedback(start, 0, Some(ms(8)));
    for tick in 1..=75 {
        let at = start + ms(tick * 10);
        budget.sent(at, 1, 254, 0, 264);
        if tick % 25 == 0 {
            budget.feedback(at, if tick == 75 { loss } else { 0 }, Some(ms(8)));
        }
    }
    for millis in (760u64..).step_by(10).take_while(|&t| ms(t) < target) {
        let at = start + ms(millis);
        budget.sent(at, 1, gross, 0, gross);
        if renew && millis % 250 == 0 { budget.feedback(at, loss, Some(ms(8))); }
    }
    budget.sent(start + target, 1, gross, 0, gross);
    budget
}

fn available(budget: &RepairBudget, at: Instant) -> usize {
    (1..=wire::MAX_FRAME + 48).rev().find(|&cost| budget.can_repeat(at, cost)).unwrap_or(0)
}

#[test]
fn earned_max_second_charges_each_exact_10ms_handoff_once() {
    let start = Instant::now();
    let target = ms(820);
    let sent = start + target;
    for (strength, loss, second) in [(100, 250, true), (99, 250, false), (100, 249, false), (100, 0, false)] {
        let source = Source::new(strength, 12);
        let mut budget = trained(start, target, source.gross, loss, false);
        let mut pending = PendingRepeat::default();
        source.arm(&mut pending, sent, sent, &budget);
        let before = available(&budget, sent);
        let first = EvidenceTime::model(sent + ms(3));
        assert!(source.poll(&mut pending, &mut budget, first, first, false, true));
        assert_eq!(before - available(&budget, first.active), source.gross);
        let due = EvidenceTime::model(sent + ms(5));
        let before = available(&budget, due.active);
        assert_eq!(source.poll(&mut pending, &mut budget, due, due, false, true), second);
        assert_eq!(before - available(&budget, due.active), if second { source.gross } else { 0 });
        assert_eq!(pending.wait_time(due.active), Duration::MAX);
    }
}

#[test]
fn second_requires_fresh_measured_service_after_the_paid_first() {
    let start = Instant::now();
    let source = Source::new(100, 19);
    let sent = start + ms(820);
    for condition in ["no measured capacity", "clean", "pressure", "missing RTT"] {
        let mut budget = if condition == "no measured capacity" {
            let mut b = RepairBudget::default();
            for n in 1..=82 {
                b.sent(start + ms(n * 10), 1, source.gross, 0, source.gross + 10);
            }
            b.feedback(sent, 250, Some(ms(8)));
            b
        } else {
            trained(start, ms(820), source.gross, 250, false)
        };
        let mut pending = PendingRepeat::default();
        source.arm(&mut pending, sent, sent, &budget);
        let first = EvidenceTime::model(sent + ms(3));
        assert!(source.poll(&mut pending, &mut budget, first, first, false, true), "{condition}");
        match condition {
            "clean" => budget.feedback(sent + ms(4), 0, Some(ms(8))),
            "pressure" => budget.feedback(sent + ms(4), 250, Some(ms(27))),
            "missing RTT" => budget.feedback(sent + ms(4), 250, None),
            _ => (),
        }
        let due = EvidenceTime::model(sent + ms(5));
        let before = available(&budget, due.active);
        assert!(!budget.can_repeat_again(due, source.gross));
        assert!(!source.poll(&mut pending, &mut budget, due, due, false, true), "{condition}");
        assert_eq!(available(&budget, due.active), before);
    }
}

#[test]
fn second_funding_and_both_source_clocks_must_survive_terminal_handoff() {
    let start = Instant::now();
    let source = Source::new(100, 27);
    // Report at +750 expires at +1250. Clean capacity at +500 expires at
    // +5500 even with continuing severe reports and no paid repairs up to here.
    for (target_us, renew, boundary) in [
        (1_244_500, false, "severe report"), (5_494_500, true, "capacity"),
        (820_000, false, "active"), (820_000, false, "suspend"),
        (820_000, false, "bracket end"), (820_000, false, "unknown"),
    ] {
        let target = Duration::from_micros(target_us);
        let sent = start + target;
        let mut budget = trained(start, target, source.gross, 250, renew);
        let mut pending = PendingRepeat::default();
        source.arm(&mut pending, sent, sent, &budget);
        let first = EvidenceTime::model(sent + ms(3));
        assert!(source.poll(&mut pending, &mut budget, first, first, false, true), "{boundary}");
        let poll = EvidenceTime::model(sent + ms(5));
        let expiry = EvidenceTime::model(sent + ms(6));
        let terminal = match boundary {
            "severe report" | "capacity" => EvidenceTime::model(sent + Duration::from_micros(5500)),
            "active" => EvidenceTime { active: expiry.active, ..poll },
            "suspend" => poll.with_age(expiry.age.unwrap()),
            "bracket end" => EvidenceTime { deadline_age: expiry.age, ..poll },
            _ => EvidenceTime { age: None, ..poll },
        };
        let before = available(&budget, poll.active);
        let mut reached_guard = false;
        assert!(!pending.send_due_with_permit(poll, source.permit.scope, false, &mut budget,
            || terminal.active, |_, body, check| {
                reached_guard = true;
                assert_eq!(body, source.body.as_slice());
                let check = check.unwrap();
                assert!(check.timely(poll), "{boundary}");
                check.timely(terminal)
            }));
        assert!(reached_guard, "{boundary}");
        assert_eq!(available(&budget, poll.active), before);
    }
}

#[test]
fn failed_late_or_revoked_handoffs_cannot_create_another_copy() {
    let start = Instant::now();
    let source = Source::new(100, 33);
    let sent = start + ms(820);
    for (first_ms, first_ok) in [(3, false), (7, true), (8, false)] {
        let mut budget = trained(start, ms(820), source.gross, 250, false);
        let mut pending = PendingRepeat::default();
        source.arm(&mut pending, sent, sent, &budget);
        let first = EvidenceTime::model(sent + ms(first_ms));
        let before = available(&budget, first.active);
        assert_eq!(source.poll(&mut pending, &mut budget, first, first, false, first_ok), first_ok);
        assert_eq!(before - available(&budget, first.active), if first_ok { source.gross } else { 0 });
        assert_eq!(pending.wait_time(first.active), Duration::MAX);
    }
    for same_scope in [false, true] {
        let mut budget = trained(start, ms(820), source.gross, 250, false);
        let mut pending = PendingRepeat::default();
        source.arm(&mut pending, sent, sent, &budget);
        let first = EvidenceTime::model(sent + ms(3));
        assert!(source.poll(&mut pending, &mut budget, first, first, false, true));
        let due = EvidenceTime::model(sent + ms(5));
        let before = available(&budget, due.active);
        assert!(!source.poll(&mut pending, &mut budget, due, due, true, true));
        if same_scope {
            // The final guard refuses the already-selected handoff.
            assert!(!source.poll(&mut pending, &mut budget, due, due, false, false));
        } else {
            let scope = Scope { generation: source.permit.scope.generation + 1, ..source.permit.scope };
            assert!(!pending.send_due_with_permit(due, scope, false, &mut budget,
                || due.active, |_, _, _| unreachable!()));
        }
        assert_eq!(before, available(&budget, due.active));
        assert_eq!(pending.wait_time(due.active), Duration::MAX);
    }
}

#[test]
fn waiting_first_copy_wins_a_shared_due_slot_at_maximum() {
    let start = Instant::now();
    let a = Source::new(100, 40);
    let b = Source::new(100, 41);
    let sent = start + ms(820);
    let mut budget = trained(start, ms(820), a.gross, 250, false);
    let mut pending = PendingRepeat::default();
    a.arm(&mut pending, sent, sent, &budget);
    // An adjacent 10 ms original completes two milliseconds after the previous one.
    let next = sent + ms(2);
    budget.sent(next, 1, b.gross, 0, b.gross);
    b.arm(&mut pending, next, next, &budget);
    let first = EvidenceTime::model(sent + ms(3));
    assert!(a.poll(&mut pending, &mut budget, first, first, false, true));
    assert!(budget.can_repeat_again(first, a.gross));
    let shared = EvidenceTime::model(sent + ms(5));
    let before = available(&budget, shared.active);
    assert!(b.poll(&mut pending, &mut budget, shared, shared, false, true));
    assert_eq!(before - available(&budget, shared.active), b.gross);
    let expired = EvidenceTime::model(sent + ms(6));
    assert!(!b.poll(&mut pending, &mut budget, expired, expired, false, true));
    assert_eq!(pending.take_deadline_expired(), 1);
}
