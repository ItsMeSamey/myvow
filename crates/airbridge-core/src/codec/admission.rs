use std::time::{Duration, Instant};

#[derive(Clone, Copy)]
pub(crate) struct OutputCapacity {
    pub(crate) staging_advance: usize,
    pub(crate) writable_frames: usize,
    pub(crate) route_frames: usize,
    pub(crate) playing_route: Option<u64>,
    pub(crate) callback_frames: usize,
    pub(crate) stable_callback: Option<(u64, usize)>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Admission {
    WaitSource(Instant),
    RetryCapacity(Instant),
    Expired,
    Ready,
}

/// Decide whether one complete PCM block can be produced from a fresh output snapshot.
/// The caller retains the source deadline and receipt expiry across capacity retries.
pub(crate) fn admit_output(
    now: Instant,
    source_due: Instant,
    expires: Option<Instant>,
    output_frames: usize,
    capacity: OutputCapacity,
    ceiling: usize,
    retry_interval: Duration,
) -> Admission {
    if expires.is_some_and(|end| now > end || (end == now && source_due > now)) {
        return Admission::Expired;
    }
    if source_due > now {
        return Admission::WaitSource(expires.map_or(source_due, |end| end.min(source_due)));
    }
    if output_frames <= capacity.writable_frames
        && capacity
            .route_frames
            .checked_add(output_frames)
            .is_some_and(|n| n <= ceiling)
    {
        return Admission::Ready;
    }
    if expires == Some(now) {
        return Admission::Expired;
    }
    let retry = now + retry_interval;
    Admission::RetryCapacity(expires.map_or(retry, |end| end.min(retry)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn physical_and_route_limits_apply_to_the_complete_block() {
        let due = Instant::now();
        let tick = Duration::from_millis(1);
        for expires in [None, Some(due + tick)] {
            for (writable_frames, route_frames, expected) in [
                (10, 10, Admission::Ready),
                (9, 0, Admission::RetryCapacity(due + tick)),
                (20, 11, Admission::RetryCapacity(due + tick)),
                (20, usize::MAX, Admission::RetryCapacity(due + tick)),
            ] {
                let capacity = OutputCapacity {
                    staging_advance: 0,
                    writable_frames,
                    route_frames,
                    playing_route: None,
                    callback_frames: 0,
                    stable_callback: None,
                };
                assert_eq!(
                    admit_output(due, due, expires, 10, capacity, 20, tick),
                    expected
                );
            }
        }
    }

    #[test]
    fn retries_keep_receipt_expiry_and_source_deadline_independent() {
        let now = Instant::now();
        let tick = Duration::from_millis(1);
        let due = now + tick;
        let end = due + tick;
        let decide = |at, writable_frames| {
            admit_output(
                at,
                due,
                Some(end),
                10,
                OutputCapacity {
                    staging_advance: 0,
                    writable_frames,
                    route_frames: 0,
                    playing_route: None,
                    callback_frames: 0,
                    stable_callback: None,
                },
                20,
                tick * 4,
            )
        };
        assert_eq!(decide(now, 20), Admission::WaitSource(due));
        assert_eq!(decide(due, 0), Admission::RetryCapacity(end));
        assert_eq!(decide(end, 0), Admission::Expired);
        assert_eq!(decide(end, 10), Admission::Ready);
        assert_eq!(decide(end + tick, 10), Admission::Expired);
    }
}
