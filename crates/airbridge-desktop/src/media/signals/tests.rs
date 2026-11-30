use super::*;

#[test]
fn an_idle_player_change_advances_the_periodic_scan_immediately() {
    let started = Instant::now();
    let fallback = Duration::from_millis(1400);
    let mut schedule = ScanSchedule::new(started, started + fallback);
    assert_eq!(schedule.deadline(), started + fallback);

    let manual_pause = started + Duration::from_millis(500);
    schedule.changed(manual_pause);
    assert!(schedule.deadline() <= manual_pause);
}

#[test]
fn noisy_player_updates_leave_one_early_scan_due_and_do_not_postpone_it() {
    let started = Instant::now();
    let mut schedule = ScanSchedule::new(started, started + Duration::from_millis(1400));
    let earliest_scan = started + Duration::from_millis(40);
    for milliseconds in 1..=39 {
        schedule.changed(started + Duration::from_millis(milliseconds));
        assert_eq!(schedule.deadline(), earliest_scan);
    }
    schedule.changed(started + Duration::from_millis(43));
    assert!(schedule.deadline() <= started + Duration::from_millis(43));
}

#[test]
fn a_change_near_the_periodic_deadline_cannot_delay_that_scan() {
    let started = Instant::now();
    let fallback = Duration::from_millis(30);
    let mut schedule = ScanSchedule::new(started, started + fallback);
    schedule.changed(started + Duration::from_millis(29));
    assert_eq!(schedule.deadline(), started + fallback);
}

#[test]
fn the_scanner_keeps_an_early_wake_and_returns_when_the_last_sender_closes() {
    for close in [false, true] {
        let (wake, input) = ScanWake::pair().unwrap();
        let (returned, receiver) = std::sync::mpsc::channel();
        // In the notification case, hold the sender open until after wait returns.
        let held = if close {
            drop(wake);
            None
        } else {
            wake.notify();
            Some(wake)
        };
        let thread = std::thread::spawn(move || {
            let mut wait = ScanWait::new(input);
            wait.wait(Instant::now(), Duration::from_secs(10));
            returned.send(()).unwrap();
        });
        receiver
            .recv_timeout(Duration::from_secs(2))
            .expect("a pending event or closed writer must interrupt the full fallback wait");
        thread.join().unwrap();
        drop(held);
    }
}

#[test]
fn a_failed_subscription_leaves_the_periodic_wait_and_backs_off_independently() {
    let (_wake, input) = ScanWake::pair().unwrap();
    let mut watcher = ScanWait::new(input);
    watcher.subscription_failed();
    let retry_at = watcher.retry_at;
    watcher.subscribe(true);
    assert!(watcher.bus.is_none());
    assert_eq!(watcher.retry_at, retry_at);
    assert!(retry_at.unwrap() > Instant::now());
    watcher.subscribe(false);
    assert!(watcher.retry_at.is_none());
}
