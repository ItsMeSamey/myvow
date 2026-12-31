//! Private, bounded scalar archive emitted only on the Android diagnostic worker.
use std::fmt::Write;

use airbridge_core::{monotonic_ns, ReceiveBurst};

const WORDS_PER_CHUNK: usize = 96;
const MAX_BYTES: usize = 16_000;
const MAX_LINE: usize = 3_072;

pub(crate) fn archive(burst: &ReceiveBurst) -> Option<String> {
    let authorization = burst.authorization;
    let process_ms = authorization.process_start_ms;
    let process_ns = authorization.process_start_ns;
    let session = authorization.audio_session;
    let before = monotonic_ns();
    let age = u64::try_from(burst.trigger.elapsed().as_nanos()).ok()?;
    let after = monotonic_ns();
    let lower = before.checked_sub(age)? / 1_000_000;
    let upper = after
        .checked_sub(age)?
        .saturating_add(999)
        .div_ceil(1_000_000);
    if lower < process_ns / 1_000_000 || upper.checked_sub(lower)? > 25 {
        return None;
    }
    archive_with_bounds(burst, process_ms, process_ns, session, (lower, upper))
}

fn archive_with_bounds(
    burst: &ReceiveBurst,
    process_ms: u64,
    process_ns: u64,
    session: u64,
    bounds: (u64, u64),
) -> Option<String> {
    let count = burst.words.len();
    let chunks = count.div_ceil(WORDS_PER_CHUNK);
    if !(2..=512).contains(&count) || burst.trigger_index >= count {
        return None;
    }
    let identity = format!("process_start_unix_ms={process_ms} process_start_monotonic_ns={process_ns} audio_session={session} output_device_xrun_route={} receiver_generation={} burst_serial={}", burst.route, burst.generation, burst.serial);
    let mut output = String::with_capacity((count * 23 + 4_224).min(MAX_BYTES));
    writeln!(output, "version=1 event=rx_burst_begin {identity} mode=1 event_count={count} chunk_count={chunks} trigger_index={} window_us={} trigger_lower_ms={} trigger_upper_ms={} context_valid=0 context_at_us=0 context_next_slot=0 context_deadline_delta_us=0 context_expected_slots=0 context_target_frames=0 context_applied_frames=0 context_queued_packets=0 context_concealed_slots=0 complete=1", burst.trigger_index, burst.window_us, bounds.0, bounds.1).ok()?;
    for (index, words) in burst.words.chunks(WORDS_PER_CHUNK).enumerate() {
        write!(output, "version=1 event=rx_burst_chunk {identity} chunk_index={index} first_entry={} entry_count={}", index * WORDS_PER_CHUNK, words.len()).ok()?;
        for (position, word) in words.iter().enumerate() {
            write!(output, " e{position:02}={word}").ok()?;
        }
        output.push_str(" complete=1\n");
    }
    let checksum = crc32fast::hash(output.as_bytes());
    writeln!(output, "version=1 event=rx_burst_end {identity} event_count={count} chunk_count={chunks} archive_crc32={checksum} complete=1").ok()?;
    if output.len() > MAX_BYTES || output.lines().any(|line| line.len() >= MAX_LINE) {
        return None;
    }
    if let Some(callback) = callback_archive(burst, &identity, checksum) {
        output.push_str(&callback);
    }
    let authorization = burst.authorization;
    let repair = burst.repair;
    writeln!(output,
        "version=1 event=rx_repair_summary {identity} native_link_generation={} native_authorization_generation={} expires_monotonic_ns={} parent_crc32={checksum} repair_no_matching_successor={} repair_no_lbrr={} repair_attempted_without_repair={} repair_unknown={} repair_partial={} repair_full={} complete=1",
        authorization.scope.link_generation, authorization.scope.authorization_generation, authorization.expires_monotonic_ns,
        repair.no_matching_successor, repair.no_lbrr, repair.attempted_without_repair, repair.unknown, repair.partial, repair.full,
    ).ok()?;
    Some(output)
}

fn callback_archive(burst: &ReceiveBurst, identity: &str, parent_crc: u32) -> Option<String> {
    let evidence = burst.render.as_ref()?;
    let delta = |at| i64::try_from(i128::from(at) - i128::from(evidence.trigger_us)).ok();
    let (retained_valid, first, last) = match evidence.retained_us {
        Some((first, last)) => (1, delta(first)?, delta(last)?),
        None => (0, 0, 0),
    };
    let authorization = burst.authorization;
    let callback_count = evidence.rows.len();
    let poll_count = evidence.polls.len();
    let mut output = String::new();
    let mut claims = Vec::new();
    writeln!(output, "version=1 event=rx_callback_begin {identity} native_link_generation={} native_authorization_generation={} expires_monotonic_ns={} parent_crc32={parent_crc} callback_count={callback_count} poll_count={poll_count} overwritten={} missing={} truncated={} poll_missing={} poll_truncated={} retained_valid={retained_valid} retained_first_us={first} retained_last_us={last} complete=1",
        authorization.scope.link_generation, authorization.scope.authorization_generation, authorization.expires_monotonic_ns,
        evidence.overwritten, evidence.missing, evidence.truncated, evidence.poll_missing, evidence.poll_truncated).ok()?;
    for row in &evidence.rows {
        let s = row.scalars;
        writeln!(
            output,
            "C,{},{},{},{},{},{},{},{},{},{},{},{},{}",
            row.ordinal,
            delta(row.entered_us)?,
            delta(row.completed_us)?,
            row.requested_frames,
            s.delivered_frames,
            s.read_before,
            s.write_before,
            s.floor,
            s.read_after,
            s.write_after,
            s.recovery_frames,
            s.trimmed_frames,
            u8::from(s.initial_prime)
        )
        .ok()?;
        if claims.len() < 2 {
            if let Some(c) = s.claim {
                // Drop an ambiguous or inconsistent extension without losing the ordinary row.
                let consistent = c.slot <= 512
                    && matches!((c.arrival, c.decision), (1, 1) | (2, 2) | (4, 3))
                    && matches!(c.tap, 1 | 2)
                    && !s.initial_prime
                    && u64::from(c.output_frame) < s.delivered_frames.min(row.requested_frames);
                if consistent && !evidence.rows.iter().any(|other| {
                    other.ordinal != row.ordinal && other.scalars.claim.is_some_and(|claim| claim.slot == c.slot)
                }) {
                    let fields = format!(
                        ",{},{},{},{},{}", c.slot, c.arrival, c.decision, c.output_frame, c.tap
                    );
                    claims.push((output.len() - 1, fields));
                }
            }
        }
    }
    for row in &evidence.polls {
        let s = row.scalars;
        writeln!(
            output,
            "P,{},{},{},{},{},{},{},{}",
            delta(row.at_us)?,
            delta(s.observed_us)?,
            s.read_before,
            s.write,
            s.read_after,
            s.floor,
            u8::from(s.consuming),
            s.recovery_frames
        )
        .ok()?;
    }
    let footer = format!("version=1 event=rx_callback_end callback_count={callback_count} poll_count={poll_count} crc32=");
    // A claim must fit alongside all ordinary rows and the longest possible decimal CRC.
    let mut remaining = MAX_BYTES.saturating_sub(output.len() + footer.len() + 10 + " complete=1\n".len());
    claims.retain(|(_, fields)| {
        if fields.len() > remaining {
            return false;
        }
        remaining -= fields.len();
        true
    });
    for (position, fields) in claims.into_iter().rev() {
        output.insert_str(position, &fields);
    }
    let checksum = crc32fast::hash(output.as_bytes());
    writeln!(output, "{footer}{checksum} complete=1").ok()?;
    (output.len() <= MAX_BYTES && output.lines().all(|line| line.len() < MAX_LINE))
        .then_some(output)
}

#[test]
fn archive_checksums_match_zlib_including_newlines() {
    use airbridge_core::{ReceiveBurstAuthorization, ReceiveBurstScope, RenderEvidence};
    let burst = ReceiveBurst {
        authorization: ReceiveBurstAuthorization {
            process_start_ms: 1,
            process_start_ns: 2,
            audio_session: 3,
            expires_monotonic_ns: 9,
            scope: ReceiveBurstScope { route: 4, link_generation: 7, authorization_generation: 8 },
        },
        route: 4,
        generation: 5,
        serial: 6,
        trigger: std::time::Instant::now(),
        trigger_index: 0,
        window_us: 100,
        words: vec![12, 34],
        repair: Default::default(),
        render: Some(RenderEvidence {
            trigger_us: 0,
            retained_us: None,
            rows: vec![],
            polls: vec![],
            overwritten: 0,
            missing: 0,
            truncated: 0,
            poll_missing: 0,
            poll_truncated: 0,
        }),
    };
    let output = archive_with_bounds(&burst, 1, 2, 3, (10, 11)).unwrap();
    assert!(output.contains("archive_crc32=157282753 complete=1"));
    assert!(output.contains("parent_crc32=157282753 callback_count=0"));
    assert!(output.contains("poll_count=0 crc32=2797795760 complete=1"));
}
