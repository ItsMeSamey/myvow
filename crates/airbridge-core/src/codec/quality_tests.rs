use super::*;

fn packet(sequence: u64) -> Vec<u8> {
    let plan = PrimaryEncoding::new(START_RATE, 1);
    let mut encoded = [0; MAX_PACKET];
    let length = PrimaryEncoder::new()
        .unwrap()
        .encode(&[4_000; FRAME_SAMPLES], plan, &mut encoded)
        .unwrap();
    [
        typed_header(sequence, true, 1, plan.format, false).as_slice(),
        &encoded[..length],
    ]
    .concat()
}

#[test]
fn finalized_loss_keeps_the_received_sources_from_its_report_cohort() {
    let start = Instant::now();
    let mut rx = Playback::new(PrimaryDecoder::new().unwrap(), start);
    let arrivals = [(0, 0), (10, 1), (20, 2), (485, 3), (495, 5), (499, 6)];
    let packets: Vec<_> = arrivals
        .iter()
        .map(|&(_, sequence)| packet(sequence))
        .collect();
    let mut received = 0_u64;
    let mut lost = 0_u64;
    let mut previous = (0, 0);
    let mut old_values = Vec::new();
    let mut values = Vec::new();
    let mut observed = Vec::new();
    for ms in 0..=750 {
        let now = start + Duration::from_millis(ms);
        for (i, &(at, _)) in arrivals.iter().enumerate() {
            if at == ms {
                assert!(matches!(
                    rx.ingest(&packets[i], now),
                    Arrival::Accepted { .. }
                ));
                received += 1;
            }
        }
        rx.drain(now, |_, _| {});
        lost += rx.take_lost_packets();
        if rx.feedback_due(now) {
            // The sender adaptation field has a separate ten-slot threshold.
            assert_eq!(rx.feedback(now), None);
            values.push(rx.quality_sample(now));
            if values.last().unwrap().is_some() {
                observed.push(rx.quality_observed_at().unwrap());
            }
            let good = received - previous.0;
            let missing = lost - previous.1;
            let total = good + missing;
            old_values.push((total > 0).then(|| ((missing * 1000 + total / 2) / total) as u16));
            previous = (received, lost);
        }
    }
    assert_eq!(old_values, [Some(0), Some(0), Some(1000)]);
    assert_eq!(values, [Some(0), None, Some(250)]);
    assert_eq!(observed, [start, start + Duration::from_millis(485)]);
    assert_eq!((received, lost), (6, 1));
}

#[test]
fn repaired_source_is_still_one_missed_primary_in_its_cohort() {
    let start = Instant::now();
    let mut rx = Playback::new(PrimaryDecoder::new().unwrap(), start);
    assert_eq!(
        rx.ingest_record(&packet(0), start, None, true, None),
        Arrival::Repeat
    );
    rx.drain(start + JITTER_HOLD, |_, _| {});
    let evidence = rx.take_decode_evidence();
    assert_eq!(evidence.repeat_frames, (FRAME_SAMPLES / CHANNELS) as u64);
    assert_eq!(evidence.plc_frames, 0);
    assert_eq!(rx.quality_sample(start + FEEDBACK_INTERVAL), Some(1000));
    assert_eq!(rx.quality_sample(start + FEEDBACK_INTERVAL * 2), None);
    rx.reset(start + FEEDBACK_INTERVAL * 2);
    assert!(matches!(
        rx.ingest(&packet(0), start + FEEDBACK_INTERVAL * 2),
        Arrival::Accepted { .. }
    ));
    assert_eq!(rx.quality_sample(start + FEEDBACK_INTERVAL * 3), Some(0));
}

#[test]
fn a_late_original_settles_the_same_hole_without_a_second_packet() {
    let start = Instant::now();
    let mut rx = Playback::new(PrimaryDecoder::new().unwrap(), start);
    assert!(matches!(
        rx.ingest(&packet(0), start),
        Arrival::Accepted { .. }
    ));
    rx.drain(start + JITTER_HOLD, |_, _| {});
    rx.drain(start + JITTER_HOLD + FRAME_TIME, |_, _| {});
    assert!(matches!(
        rx.ingest(&packet(2), start + FRAME_TIME * 2),
        Arrival::Accepted { .. }
    ));
    rx.drain(start + JITTER_HOLD + FRAME_TIME * 2, |_, _| {});
    assert_eq!(
        rx.ingest(&packet(1), start + Duration::from_millis(35)),
        Arrival::Late
    );
    assert_eq!(
        rx.ingest(&packet(1), start + Duration::from_millis(36)),
        Arrival::Ignored
    );
    rx.feedback(start + FEEDBACK_INTERVAL);
    assert_eq!(rx.take_lost_packets(), 0);
    assert_eq!(rx.quality_sample(start + FEEDBACK_INTERVAL), Some(333));
}

#[cfg(feature = "receive-burst-diagnostics")]
#[test]
fn classifies_only_complete_ordinary_decoded_source_intervals() {
    fn render(rx: &mut Playback, observe: bool) -> (usize, Option<DecodedSource>) {
        let mut result = None;
        rx.drain_admitted(
            rx.deadline.unwrap(), None, 1, || ((), None), |_, _, _| 0, observe,
            |(), pcm, _, _, _, _, source| {
                assert!(result.replace((pcm.len(), source)).is_none());
                Some(1)
            },
        );
        result.expect("one decoder interval was published")
    }
    let start = Instant::now();
    let mut rx = Playback::new(PrimaryDecoder::new().unwrap(), start);
    let original = |sequence| Some(DecodedSource { sequence, arrival: 1, decision: 1 });

    rx.ingest(&packet(0), start);
    assert_eq!(render(&mut rx, true), (FRAME_SAMPLES, None)); // Startup gain ramp.
    rx.ingest(&packet(1), start + FRAME_TIME);
    assert_eq!(render(&mut rx, true), (FRAME_SAMPLES, original(1)));
    rx.ingest_record(&packet(2), start + FRAME_TIME * 2, None, true, None);
    assert_eq!(render(&mut rx, true), (FRAME_SAMPLES, Some(DecodedSource {
        sequence: 2, arrival: 2, decision: 2,
    })));

    // The later source confirms the hole without providing any repair audio.
    rx.ingest(&packet(4), rx.deadline.unwrap() - Duration::from_millis(1));
    assert_eq!(render(&mut rx, true), (FRAME_SAMPLES, Some(DecodedSource {
        sequence: 3, arrival: 4, decision: 3,
    })));
    assert_eq!(render(&mut rx, true), (FRAME_SAMPLES, original(4)));
    assert_eq!(render(&mut rx, true), (FRAME_SAMPLES, None)); // Unconfirmed tail.

    let mut disarmed = Playback::new(PrimaryDecoder::new().unwrap(), start);
    disarmed.ingest(&packet(0), start);
    render(&mut disarmed, false);
    disarmed.ingest(&packet(1), start + FRAME_TIME);
    assert_eq!(render(&mut disarmed, false), (FRAME_SAMPLES, None));

    let mut shifted = Playback::new(PrimaryDecoder::new().unwrap(), start);
    shifted.ingest(&packet(0), start);
    render(&mut shifted, true);
    shifted.ingest(&packet(1), start + FRAME_TIME);
    shifted.target_extra = SLEW_FRAMES;
    let (samples, source) = render(&mut shifted, true);
    assert!(samples > FRAME_SAMPLES);
    assert_eq!(source, None);
}
