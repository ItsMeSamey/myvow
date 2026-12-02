//! Real transmit worker and authenticated peer-receipt path; workers are
//! stopped before deterministic virtual capture is injected. No socket sends.
use super::*;
use crate::sender_stage::{Scope, TestClock};
use std::cell::{Cell, RefCell};

#[derive(Clone, Copy, PartialEq, Eq)]
enum ResultMode {
    Accepted,
    Refused,
    Short,
}

fn transmit_marked(mode: ResultMode) -> (FeedbackRelay, Vec<latency::AudioTag>) {
    let ticks = TestClock::new(1000 * MS);
    let relay = FeedbackRelay::new();
    let s = &relay.session.inner;
    s.stopped.store(false, Ordering::Release);
    relay
        .session
        .set_send_codec_preference(SendCodecPreference::default())
        .unwrap();
    zero_offset_probe(s, 1000 * MS);
    let base = Instant::now();
    let slot = Cell::new(0u64);
    let at = Cell::new(base);
    let tags = RefCell::new(Vec::new());
    let attempted = Cell::new(0usize);
    let input: [i16; codec::FRAME_SAMPLES] = std::array::from_fn(|i| {
        (7000.0 * ((i / CHANNELS) as f64 * std::f64::consts::TAU / 97.0).sin()) as i16
    });
    let capture = || {
        let first = 1200 * MS + slot.get() * 10 * MS;
        ticks.set(first + 10 * MS);
        // The tag is at frame400. LC3's120-frame lookahead carries it into
        // the next primary; later marked callbacks obey the real200ms gate.
        assert_eq!(
            relay.session.push_capture(&input[..400 * CHANNELS]),
            400 * CHANNELS
        );
        assert_eq!(
            relay.session.push_capture_timed(
                &input[400 * CHANNELS..],
                CaptureTiming {
                    time_ns: s.timing_origin + first + 400 * 1_000_000_000 / SAMPLE_RATE as u64,
                    uncertainty_ns: 100_000,
                }
            ),
            80 * CHANNELS
        );
    };
    capture();
    transmit_with_clock(
        s,
        codec::PrimaryEncoder::new().unwrap(),
        |to, kind, body, allowed| {
            let tagged = kind == Kind::TaggedLc3;
            let ordinal = attempted.get();
            if tagged {
                attempted.set(ordinal + 1);
            }
            let accepted = s.send_with_retry(to, kind, body, allowed, |packet| {
                ticks.set((1210 + slot.get() * 10) * MS + MS);
                if tagged && ordinal == 0 {
                    match mode {
                        ResultMode::Refused => return Err(io::Error::other("fixture refusal")),
                        ResultMode::Short => return Ok(packet.len() - 1),
                        ResultMode::Accepted => {}
                    }
                }
                Ok(packet.len())
            });
            if tagged && accepted {
                tags.borrow_mut()
                    .push(latency::AudioTag::decode(&body[..latency::TAG_BYTES]).unwrap());
            }
            accepted
        },
        |_, _, _| false,
        || at.get(),
        |_delay| {
            slot.set(slot.get() + 1);
            if slot.get() == 30 {
                s.stopped.store(true, Ordering::Release);
                return;
            }
            at.set(base + Duration::from_millis(slot.get() * 10));
            capture();
        },
        true,
    );
    s.stopped.store(false, Ordering::Release);
    assert_eq!(
        attempted.get(),
        2,
        "both actual carried native markers must reach the sender"
    );
    let tags = tags.into_inner();
    assert_eq!(tags.len(), if mode == ResultMode::Accepted { 2 } else { 1 });
    (relay, tags)
}

fn send_receipt(relay: &mut FeedbackRelay, source: u64, now: u64) {
    let mut bytes = [0; feedback_wire::RECEIPT_BYTES];
    bytes[..8].copy_from_slice(&(source + 300 * MS).to_le_bytes());
    bytes[8..16].copy_from_slice(&source.to_le_bytes());
    bytes[16..20].copy_from_slice(&(299 * MS as u32).to_le_bytes());
    bytes[20..24].copy_from_slice(&(301 * MS as u32).to_le_bytes());
    relay.send(Timing::Sample(7, bytes), 0, now);
}

#[test]
fn older_authenticated_receipt_joins_its_own_carried_tag_after_newer_primary() {
    let (mut relay, tags) = transmit_marked(ResultMode::Accepted);
    let ticks = TestClock::new(1530 * MS);
    assert_eq!(tags[0].frame, 40);
    assert_eq!(tags[1].frame, 40);
    assert_eq!(tags[1].timing.time_ns - tags[0].timing.time_ns, 200 * MS);
    send_receipt(&mut relay, tags[0].timing.time_ns, 1530 * MS);
    let peer = relay.session.latest_peer_presentation_snapshot();
    let joined = relay
        .session
        .sender_stage_snapshot()
        .expect("exact older receipt remains joinable");
    assert_eq!(joined.peer, peer);
    assert_eq!(joined.source_time_ns, tags[0].timing.time_ns);
    assert_eq!(joined.staged_ns, 1210 * MS);
    assert_eq!(joined.encode_entry_ns, 1210 * MS);
    assert_eq!(joined.handoff_lower_ns, 1220 * MS);
    assert_eq!(joined.handoff_upper_ns, 1221 * MS);
    assert_eq!(joined.stage_to_encode_ns, 0);
    assert!(joined.capture_to_handoff.upper_ns < 14 * MS);
    assert!(joined.remainder.lower_ns > 280 * MS);
    // A Keep is not a new local handoff and cannot refresh either evidence age.
    relay.send(Timing::Keep(7), 0, 1600 * MS);
    ticks.set(1600 * MS);
    assert_eq!(relay.session.sender_stage_snapshot(), Some(joined));
    let expires = joined.expires_at_ns - relay.session.inner.timing_origin;
    ticks.set(expires);
    assert!(relay.session.sender_stage_snapshot().is_none());
}

#[test]
fn failed_or_short_primary_cannot_supply_a_stage_receipt() {
    for mode in [ResultMode::Refused, ResultMode::Short] {
        let (mut relay, tags) = transmit_marked(mode);
        let _ticks = TestClock::new(1530 * MS);
        let absent = tags[0].timing.time_ns - 200 * MS;
        send_receipt(&mut relay, absent, 1530 * MS);
        assert!(relay
            .session
            .latest_peer_presentation_snapshot()
            .observation
            .is_some());
        assert!(relay.session.sender_stage_snapshot().is_none());
    }
}

#[test]
fn current_binding_capture_cutoff_and_withdrawal_fence_saved_sender_records() {
    for change in 0..4 {
        let (mut relay, tags) = transmit_marked(ResultMode::Accepted);
        let ticks = TestClock::new(1530 * MS);
        send_receipt(&mut relay, tags[0].timing.time_ns, 1530 * MS);
        assert!(relay.session.sender_stage_snapshot().is_some());
        let old = Scope::current(&relay.session.inner);
        ticks.set(1531 * MS);
        match change {
            0 => {
                relay
                    .session
                    .inner
                    .capture_source
                    .fetch_add(1, Ordering::AcqRel);
            }
            1 => relay.session.reset_capture_timing(),
            2 => relay.reauthenticate(),
            3 => relay.send(Timing::Withdraw(7), 0, 1531 * MS),
            _ => unreachable!(),
        }
        assert!(relay.session.sender_stage_snapshot().is_none());
        if change != 3 {
            assert_ne!(Scope::current(&relay.session.inner), old);
        }
    }
}
