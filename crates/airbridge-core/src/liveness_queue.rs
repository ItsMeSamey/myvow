use std::time::{Duration, Instant};

const MAX_READS: usize = 16;
const RETRY_BUDGET: Duration = Duration::from_millis(4);

/// Recheck a single expired link, retrying only when the caller identifies an
/// ordinary duplicate from that link. Rejected input cannot renew either cap.
/// A read already started can overrun the time budget by its configured socket
/// timeout (normally 4 or 40 ms); this does not change socket flags or timeouts.
pub(super) fn drain(
    started: Instant,
    mut read: impl FnMut() -> bool,
    mut now: impl FnMut() -> Instant,
) {
    for index in 0..MAX_READS {
        if index != 0 && now().saturating_duration_since(started) >= RETRY_BUDGET {
            break;
        }
        if !read() {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn fresh_input_after_duplicates_finishes_the_visit() {
        let started = Instant::now();
        let mut reads = 0;
        drain(
            started,
            || {
                reads += 1;
                reads < 4
            },
            || started,
        );
        assert_eq!(reads, 4);
    }

    #[test]
    fn empty_read_or_shutdown_does_not_retry() {
        let started = Instant::now();
        let mut reads = 0;
        drain(
            started,
            || {
                reads += 1;
                false
            },
            || started,
        );
        assert_eq!(reads, 1);
    }

    #[test]
    fn a_frozen_clock_still_exhausts_the_packet_budget() {
        let started = Instant::now();
        let mut reads = 0;
        drain(
            started,
            || {
                reads += 1;
                true
            },
            || started,
        );
        assert_eq!(reads, MAX_READS);
    }

    #[test]
    fn duplicates_do_not_restart_the_elapsed_budget() {
        let started = Instant::now();
        let elapsed = Cell::new(Duration::ZERO);
        let mut reads = 0;
        drain(
            started,
            || {
                reads += 1;
                elapsed.set(elapsed.get() + Duration::from_millis(1));
                true
            },
            || started + elapsed.get(),
        );
        assert_eq!(reads, 4);
        assert_eq!(elapsed.get(), RETRY_BUDGET);
    }

    #[test]
    fn a_slow_existing_read_does_not_earn_another_wait() {
        let started = Instant::now();
        let elapsed = Cell::new(Duration::ZERO);
        let mut reads = 0;
        drain(
            started,
            || {
                reads += 1;
                elapsed.set(Duration::from_millis(40));
                true
            },
            || started + elapsed.get(),
        );
        assert_eq!(reads, 1);
    }

    #[test]
    fn the_existing_first_read_is_preserved_after_scheduling_delay() {
        let started = Instant::now();
        let mut reads = 0;
        drain(
            started,
            || {
                reads += 1;
                true
            },
            || started + Duration::from_secs(1),
        );
        assert_eq!(reads, 1);
    }
}
