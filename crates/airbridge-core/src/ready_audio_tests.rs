use super::{schedule, MAX_READY_PACKETS, READY_BUDGET};
use std::cell::Cell;
use std::time::{Duration, Instant};

#[test]
fn idle_and_future_decode_do_not_probe_for_input() {
    let start = Instant::now();
    for wake in [None, Some(start + Duration::from_millis(1))] {
        let decoded = schedule(
            &mut (),
            wake,
            start,
            |_| panic!("no audio decision is due"),
            || panic!("no intake clock is needed"),
            |_, at| at,
        );
        assert_eq!(decoded, start);
    }
}

#[test]
fn empty_input_returns_immediately_to_due_decode() {
    let start = Instant::now();
    let observed = Cell::new(start);
    let mut attempts = 0;
    let decoded = schedule(
        &mut attempts,
        Some(start),
        start,
        |attempts| {
            *attempts += 1;
            assert_eq!(*attempts, 1, "an empty queue must not be polled twice");
            observed.set(start + Duration::from_micros(3));
            false
        },
        || observed.get(),
        |_, at| at,
    );
    assert_eq!(attempts, 1);
    assert_eq!(decoded, observed.get());
}

#[test]
fn continuously_ready_input_yields_at_the_packet_limit() {
    let start = Instant::now();
    let mut handled = 0;
    let decoded = schedule(
        &mut handled,
        Some(start),
        start,
        |handled| {
            *handled += 1;
            assert!(*handled <= MAX_READY_PACKETS);
            true
        },
        || start,
        |handled, _| *handled,
    );
    assert_eq!(decoded, MAX_READY_PACKETS);
}

#[test]
fn elapsed_intake_budget_yields_to_decode_with_the_current_time() {
    let start = Instant::now();
    let after = start + READY_BUDGET + Duration::from_micros(1);
    let observed = Cell::new(start);
    let mut handled = 0;
    let decoded = schedule(
        &mut handled,
        Some(start),
        start,
        |handled| {
            *handled += 1;
            assert_eq!(*handled, 1);
            observed.set(after);
            true
        },
        || observed.get(),
        |_, at| at,
    );
    assert_eq!(handled, 1);
    assert_eq!(decoded, after);
}

#[test]
fn an_already_spent_intake_budget_proceeds_directly_to_decode() {
    let start = Instant::now();
    let resumed = start + READY_BUDGET + Duration::from_micros(1);
    let decoded = schedule(
        &mut (),
        Some(start),
        start,
        |_| panic!("intake budget expired before the first read"),
        || resumed,
        |_, at| at,
    );
    assert_eq!(decoded, resumed);
}
