use super::{Outcome, SourceQuality};
use std::time::{Duration, Instant};

fn at(start: Instant, millis: u64) -> Instant {
    start + Duration::from_millis(millis)
}

#[test]
fn delayed_loss_keeps_the_goods_from_its_own_frozen_cohort() {
    let start = Instant::now();
    let mut q = SourceQuality::default();
    for seq in 0..3 {
        q.observe(seq, 1, 1, Outcome::Received, start);
    }
    assert_eq!(q.sample(at(start, 250)), Some(0));

    for seq in [3, 5, 6] {
        q.observe(seq, 1, 1, Outcome::Received, at(start, 260));
    }
    assert_eq!(q.sample(at(start, 500)), None);
    q.resolve(4, Outcome::Error);
    assert_eq!(q.sample(at(start, 750)), Some(250));
    assert_eq!(q.sample(at(start, 1_000)), None);
}

#[test]
fn newer_pending_gaps_do_not_block_a_resolved_older_cohort() {
    let start = Instant::now();
    let mut q = SourceQuality::default();
    for seq in [0, 2] {
        q.observe(seq, 1, 1, Outcome::Received, start);
    }
    assert_eq!(q.sample(at(start, 250)), None);
    for seq in [3, 5] {
        q.observe(seq, 1, 1, Outcome::Received, at(start, 260));
    }
    assert_eq!(q.sample(at(start, 500)), None);

    q.resolve(1, Outcome::Error);
    assert_eq!(q.sample(at(start, 550)), Some(333));
    q.resolve(4, Outcome::Error);
    assert_eq!(q.sample(at(start, 750)), Some(333));
}

#[test]
fn publishing_a_newer_cohort_retires_older_unresolved_outcomes() {
    let start = Instant::now();
    let mut q = SourceQuality::default();
    for seq in [0, 2] {
        q.observe(seq, 1, 1, Outcome::Received, start);
    }
    assert_eq!(q.sample(at(start, 250)), None);
    q.observe(3, 1, 1, Outcome::Received, at(start, 260));
    assert_eq!(q.sample(at(start, 500)), Some(0));
    q.resolve(1, Outcome::Error);
    assert_eq!(q.sample(at(start, 550)), None);
    // Re-observation also cannot resurrect that retired cohort.
    q.observe(1, 1, 1, Outcome::Error, at(start, 560));
    q.observe(4, 1, 1, Outcome::Received, at(start, 570));
    assert_eq!(q.sample(at(start, 750)), Some(0));
}

#[test]
fn an_original_that_fills_a_pending_hole_closes_it_once() {
    let start = Instant::now();
    let mut q = SourceQuality::default();
    q.observe(40, 1, 1, Outcome::Received, start);
    q.observe(42, 1, 1, Outcome::Received, start);
    assert_eq!(q.sample(at(start, 250)), None);
    q.observe(41, 1, 1, Outcome::Received, at(start, 260));
    q.observe(41, 1, 1, Outcome::Received, at(start, 270));
    assert_eq!(q.sample(at(start, 500)), Some(0));
    assert_eq!(q.sample(at(start, 750)), None);
}

#[test]
fn a_repeat_proves_one_source_but_does_not_count_as_an_original() {
    let start = Instant::now();
    let mut q = SourceQuality::default();
    q.observe(0, 1, 1, Outcome::Pending, start);
    q.observe(0, 1, 1, Outcome::Pending, at(start, 3));
    q.observe(1, 1, 1, Outcome::Received, at(start, 10));
    q.resolve(0, Outcome::Error);
    assert_eq!(q.sample(at(start, 250)), Some(500));
    // Recovery already supplied that source. A later duplicate must not
    // manufacture a fresh clean denominator after the cohort was published.
    q.observe(0, 1, 1, Outcome::Received, at(start, 260));
    assert_eq!(q.sample(at(start, 500)), None);
}

#[test]
fn a_repeat_followed_by_its_original_before_resolution_is_clean() {
    let start = Instant::now();
    let mut q = SourceQuality::default();
    q.observe(0, 1, 1, Outcome::Pending, start);
    q.observe(0, 1, 1, Outcome::Received, at(start, 1));
    q.resolve(0, Outcome::Received);
    q.observe(1, 1, 1, Outcome::Received, at(start, 10));
    assert_eq!(q.sample(at(start, 250)), Some(0));
}

#[test]
fn a_duplicate_cannot_rewrite_the_forward_gap_duration() {
    let start = Instant::now();
    let mut q = SourceQuality::default();
    q.observe(0, 1, 1, Outcome::Received, start);
    q.observe(0, 1, 2, Outcome::Pending, at(start, 1));
    q.observe(2, 1, 1, Outcome::Received, at(start, 20));
    q.resolve(1, Outcome::Error);
    assert_eq!(q.sample(at(start, 250)), Some(333));
}

#[test]
fn a_late_original_is_one_error_without_an_additional_missing_source() {
    let start = Instant::now();
    let mut q = SourceQuality::default();
    q.observe(0, 1, 1, Outcome::Received, start);
    q.observe(2, 1, 1, Outcome::Received, start);
    q.observe(1, 1, 1, Outcome::Error, at(start, 20));
    q.resolve(1, Outcome::Error);
    q.missing_range(1, 2, 1);
    assert_eq!(q.sample(at(start, 250)), Some(333));
}

#[test]
fn two_slot_missing_packets_use_packet_not_slot_denominators() {
    let start = Instant::now();
    let mut q = SourceQuality::default();
    q.observe(0, 2, 2, Outcome::Received, start);
    q.observe(4, 1, 1, Outcome::Received, at(start, 40));
    q.observe(5, 1, 1, Outcome::Received, at(start, 50));
    assert_eq!(q.sample(at(start, 250)), None);
    q.missing_range(2, 4, 2);
    assert_eq!(q.sample(at(start, 500)), Some(250));
}

#[test]
fn advertised_duration_transitions_locate_the_next_missing_packet() {
    let start = Instant::now();
    let mut q = SourceQuality::default();
    q.observe(10, 1, 2, Outcome::Received, start);
    q.observe(11, 2, 1, Outcome::Received, at(start, 10));
    q.observe(14, 1, 1, Outcome::Received, at(start, 40));
    assert_eq!(q.sample(at(start, 250)), None);
    q.resolve(13, Outcome::Error);
    assert_eq!(q.sample(at(start, 500)), Some(250));
}

#[test]
fn elapsed_silence_does_not_invent_a_transmitted_tail() {
    let start = Instant::now();
    let mut q = SourceQuality::default();
    for seq in 100..103 {
        q.observe(seq, 1, 1, Outcome::Received, start);
    }
    assert_eq!(q.sample(at(start, 250)), Some(0));
    assert_eq!(q.sample(at(start, 500)), None);
    assert_eq!(q.sample(at(start, 5_000)), None);
    q.observe(103, 1, 1, Outcome::Received, at(start, 5_010));
    assert_eq!(q.sample(at(start, 5_250)), Some(0));
}

#[test]
fn an_unresolved_expired_cohort_is_unavailable_not_total_loss() {
    let start = Instant::now();
    let mut q = SourceQuality::default();
    q.observe(0, 1, 1, Outcome::Pending, start);
    assert_eq!(q.sample(at(start, 250)), None);
    assert_eq!(q.sample(at(start, 1_001)), None);
    q.resolve(0, Outcome::Error);
    q.observe(1, 1, 1, Outcome::Received, at(start, 1_010));
    assert_eq!(q.sample(at(start, 1_250)), Some(0));
}

#[test]
fn reset_drops_previous_source_outcomes_and_sequence_floor() {
    let start = Instant::now();
    let mut q = SourceQuality::default();
    q.observe(900, 1, 1, Outcome::Pending, start);
    assert_eq!(q.sample(at(start, 250)), None);
    q = SourceQuality::default();
    q.observe(0, 1, 1, Outcome::Received, at(start, 300));
    assert_eq!(q.sample(at(start, 550)), Some(0));
}

#[test]
fn conflicting_overlapping_packet_extents_invalidate_the_cohort() {
    let start = Instant::now();
    let mut q = SourceQuality::default();
    q.observe(0, 2, 1, Outcome::Received, start);
    q.observe(1, 1, 1, Outcome::Received, at(start, 10));
    assert_eq!(q.sample(at(start, 250)), None);
}

#[test]
fn capacity_overflow_does_not_publish_a_truncated_success_rate() {
    let start = Instant::now();
    let mut q = SourceQuality::default();
    for seq in 0..513 {
        q.observe(seq, 1, 1, Outcome::Received, start);
    }
    assert_eq!(q.sample(at(start, 250)), None);
}

#[test]
fn startup_originals_count_once_without_inventing_a_prefix_or_changing_forward_width() {
    let start = Instant::now();
    let mut q = SourceQuality::default();
    q.observe(10, 1, 2, Outcome::Received, start);
    q.observe_startup_original(4, 2, start);
    q.observe_startup_original(8, 1, start);
    q.observe_startup_original(4, 2, start);
    q.observe(13, 1, 1, Outcome::Received, start);
    q.missing_range(11, 13, 2);
    // Four received packets, one missing two-slot packet. No evidence for 6, 7, or 9.
    assert_eq!(q.sample(at(start, 250)), Some(200));
    q.observe(4, 2, 1, Outcome::Received, at(start, 260));
    assert_eq!(q.sample(at(start, 500)), None);
}

#[test]
fn a_startup_receipt_after_publication_joins_the_current_cohort() {
    let start = Instant::now();
    let mut q = SourceQuality::default();
    q.observe(8, 1, 1, Outcome::Received, start);
    assert_eq!(q.sample(start), Some(0));
    q.observe_startup_original(4, 1, at(start, 1));
    q.observe(10, 1, 1, Outcome::Received, at(start, 2));
    q.resolve(9, Outcome::Error);
    assert_eq!(q.sample(at(start, 250)), Some(333));
}
