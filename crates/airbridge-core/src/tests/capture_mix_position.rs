use super::*;

fn at(clock: u64, frame: u64) -> CaptureMixFrame {
    CaptureMixFrame { clock, frame }
}

#[test]
fn a_common_mix_clock_places_the_resumed_sample_and_its_capture_tag_exactly() {
    let session = interval_sender();
    let first = tone(73, 0);
    let second = tone(111, 1);
    // Both uncertainty intervals overlap. The independent mixer positions are
    // exact even though the timestamp bounds alone would certify zero gap.
    thread::sleep(Duration::from_millis(18));
    let now = monotonic_ns();
    let first_stamp = CaptureTiming {
        time_ns: now - 4_000_000,
        uncertainty_ns: 6_000_000,
    };
    let second_stamp = CaptureTiming {
        time_ns: now,
        uncertainty_ns: 6_000_000,
    };
    session
        .inner
        .latency
        .peer_support
        .store(false, Ordering::Release);
    let (n, end) = session.push_capture_mix_interval(&first, Some(first_stamp), at(7, 30_000));
    assert_eq!(n, first.len());
    session.finish_capture_interval(end.unwrap());
    session
        .inner
        .latency
        .peer_support
        .store(true, Ordering::Release);
    let gap_frames = 431;
    let resumed_frame = first.len() / CHANNELS + gap_frames;
    let (n, end) = session.push_capture_mix_interval(
        &second,
        Some(second_stamp),
        at(7, 30_000 + resumed_frame as u64),
    );
    assert_eq!(n, second.len());
    finish_overdue(&session, end.unwrap());
    let mut source = first;
    source.resize(resumed_frame * CHANNELS, 0);
    source.extend_from_slice(&second);
    let decoded_at = resumed_frame + lc3::DELAY_FRAMES;
    let tag = latency::AudioTag {
        frame: decoded_at % (UNIT / CHANNELS),
        timing: second_stamp,
    };
    check_interval_audio(
        &session,
        &padded_units(&source),
        &[(decoded_at / (UNIT / CHANNELS), tag)],
        |_| {},
    );
}

#[test]
fn a_large_position_delta_only_restarts_audio_on_the_same_mix_clock() {
    for clock in [11, 12] {
        let session = interval_sender();
        let first = tone(36, 0);
        let second = tone(53, 1);
        let (n, end) = session.push_capture_mix_interval(&first, None, at(11, 7_000));
        assert_eq!(n, first.len());
        session.finish_capture_interval(end.unwrap());
        let (n, end) = session.push_capture_mix_interval(&second, None, at(clock, 37_000));
        assert_eq!(n, second.len());
        finish_overdue(&session, end.unwrap());
        let expected = if clock == 11 {
            // Retain the first note's codec overlap once. No elapsed-time catch-up.
            let mut expected = padded_units(&first);
            expected.extend(padded_units(&second));
            expected
        } else {
            // The numerical delta in an unrelated clock supplies no gap.
            padded_units(&[first, second].concat())
        };
        check_interval_audio(&session, &expected, &[], |_| {});
    }
}

#[test]
fn partial_admission_advances_only_the_accepted_mix_frames() {
    let session = interval_sender();
    let shared = &session.inner;
    let fill = vec![7; 4096 - 10 * CHANNELS];
    assert_eq!(session.push_capture(&fill), fill.len());
    let offered = tone(40, 0);
    let (accepted, end) = session.push_capture_mix_interval(&offered, None, at(2, 900));
    assert_eq!(accepted, 10 * CHANNELS);
    let mut earlier = vec![0; fill.len()];
    assert_eq!(
        shared.read_capture_packet(&mut earlier),
        CapturePacket::Ready
    );
    assert_eq!(earlier, fill);
    session.finish_capture_interval(end.unwrap());
    // The second callback begins 17 frames after the admitted prefix. Its first
    // sample precedes the end of the rejected suffix of the original offer.
    let second = tone(453, 1);
    let (n, _) = session.push_capture_mix_interval(&second, None, at(2, 927));
    assert_eq!(n, second.len());
    let mut unit = [0; UNIT];
    assert!(matches!(shared.read_capture_packet(&mut unit),
        CapturePacket::Padded(layout) if layout.captured == accepted + second.len()));
    let onset = (10 + 17) * CHANNELS;
    assert_eq!(&unit[..accepted], &offered[..accepted]);
    assert!(unit[accepted..onset].iter().all(|&v| v == 0));
    assert_eq!(&unit[onset..], &second);
    assert_eq!(session.stats().dropped_capture_frames, 30);
    let (n, _) = session.push_capture_mix_interval(&[22, -23], None, at(2, 1380));
    assert_eq!(n, CHANNELS);
    assert_eq!(
        shared.read_capture_packet(&mut unit),
        CapturePacket::Pending
    );
}
