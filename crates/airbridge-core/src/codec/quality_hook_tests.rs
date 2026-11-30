use super::*;

fn units(count: usize) -> (PrimaryFormat, Vec<Vec<u8>>) {
    let plan = PrimaryEncoding::new(START_RATE, 1);
    let mut encoder = PrimaryEncoder::new().unwrap();
    let units = (0..count)
        .map(|index| {
            let mut encoded = [0; MAX_PACKET];
            let length = encoder
                .encode(
                    &[4_000 + index as i16 * 200; FRAME_SAMPLES],
                    plan,
                    &mut encoded,
                )
                .unwrap();
            encoded[..length].to_vec()
        })
        .collect();
    (plan.format, units)
}

fn packet(
    sequence: u64,
    next_slots: u8,
    format: PrimaryFormat,
    unit: &[u8],
    history: Option<&[u8]>,
) -> Vec<u8> {
    let mut bytes = typed_header(sequence, true, next_slots, format, history.is_some()).to_vec();
    if history.is_some() {
        bytes.push(1);
    }
    bytes.extend_from_slice(unit);
    if let Some(previous) = history {
        assert_eq!(previous.len(), unit.len());
        bytes.extend_from_slice(previous);
    }
    bytes
}

fn at(start: Instant, millis: u64) -> Instant {
    start + Duration::from_millis(millis)
}

#[test]
fn ignored_duplicate_cannot_rewrite_the_inferred_packet_width() {
    let start = Instant::now();
    let mut rx = Playback::new(PrimaryDecoder::new().unwrap(), start);
    let (format, units) = units(3);
    let original = packet(0, 1, format, &units[0], None);
    let ignored = packet(0, 2, format, &units[0], None);
    assert_eq!(
        rx.ingest(&original, start),
        Arrival::Accepted { signal: true }
    );
    assert_eq!(rx.ingest(&ignored, at(start, 1)), Arrival::Ignored);
    rx.drain(at(start, 8), |_, _| {});
    assert_eq!(rx.expected_slots, 1);
    rx.drain(at(start, 18), |_, _| {});
    assert_eq!(
        rx.ingest(&packet(2, 1, format, &units[2], None), at(start, 20)),
        Arrival::Accepted { signal: true },
    );
    rx.drain(at(start, 28), |_, _| {});
    assert_eq!(rx.feedback(at(start, 250)), None);
    assert_eq!(rx.quality_sample(at(start, 250)), Some(333));
}

#[test]
fn original_upgrading_a_repeat_uses_its_actual_source_deadline() {
    for original_ms in [4, 9] {
        let start = Instant::now();
        let mut rx = Playback::new(PrimaryDecoder::new().unwrap(), start);
        let (format, units) = units(1);
        let source = packet(0, 1, format, &units[0], None);
        assert_eq!(
            rx.ingest_record(&source, start, None, true, None),
            Arrival::Repeat
        );
        let arrival = rx.ingest(&source, at(start, original_ms));
        assert_eq!(
            arrival,
            if original_ms == 4 {
                Arrival::Accepted { signal: true }
            } else {
                Arrival::Ignored
            }
        );
        rx.drain(at(start, 12), |_, _| {});
        let evidence = rx.take_decode_evidence();
        assert_eq!(evidence.plc_frames, 0);
        let frames = (FRAME_SAMPLES / CHANNELS) as u64;
        assert_eq!(
            evidence.original_frames,
            if original_ms == 4 { frames } else { 0 }
        );
        assert_eq!(
            evidence.repeat_frames,
            if original_ms == 4 { 0 } else { frames }
        );
        assert_eq!(
            rx.quality_sample(at(start, 250)),
            Some(if original_ms == 4 { 0 } else { 1000 })
        );
    }
}

#[test]
fn original_after_the_heads_deadline_can_still_upgrade_a_later_repeat() {
    let start = Instant::now();
    let mut rx = Playback::new(PrimaryDecoder::new().unwrap(), start);
    let (format, units) = units(2);
    let first = packet(0, 1, format, &units[0], None);
    let second = packet(1, 1, format, &units[1], None);
    assert_eq!(rx.ingest(&first, start), Arrival::Accepted { signal: true });
    assert_eq!(
        rx.ingest_record(&second, at(start, 3), None, true, None),
        Arrival::Repeat
    );
    // The worker has not yet decoded the head at its 8ms deadline. The
    // original is late for that head, but timely for its own later source.
    assert_eq!(rx.ingest(&second, at(start, 9)), Arrival::Ignored);
    rx.drain(at(start, 10), |_, _| {});
    rx.drain(at(start, 20), |_, _| {});
    let evidence = rx.take_decode_evidence();
    assert_eq!(
        evidence.original_frames,
        2 * (FRAME_SAMPLES / CHANNELS) as u64
    );
    assert_eq!(evidence.repeat_frames, 0);
    assert_eq!(rx.quality_sample(at(start, 250)), Some(0));
}

#[test]
fn successor_history_does_not_turn_a_missed_primary_into_a_received_one() {
    let start = Instant::now();
    let mut rx = Playback::new(PrimaryDecoder::new().unwrap(), start);
    let (format, units) = units(3);
    assert_eq!(
        rx.ingest(&packet(0, 1, format, &units[0], None), start),
        Arrival::Accepted { signal: true }
    );
    rx.drain(at(start, 8), |_, _| {});
    let carrier = packet(2, 1, format, &units[2], Some(&units[1]));
    assert_eq!(
        rx.ingest(&carrier, at(start, 17)),
        Arrival::Accepted { signal: true }
    );
    rx.drain(at(start, 18), |_, _| {});
    rx.drain(at(start, 28), |_, _| {});
    let evidence = rx.take_decode_evidence();
    assert_eq!(evidence.history_frames, (FRAME_SAMPLES / CHANNELS) as u64);
    assert_eq!(evidence.plc_frames, 0);
    assert_eq!(rx.feedback(at(start, 250)), None);
    assert_eq!(rx.quality_sample(at(start, 250)), Some(333));
}
