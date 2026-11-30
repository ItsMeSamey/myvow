use super::capture_interval::{CaptureEnd, CaptureReader};
use super::capture_queue::CaptureQueue;
use super::{codec, CaptureMixFrame, CapturePacket, CHANNELS};
use std::sync::Arc;
use std::time::{Duration, Instant};

const UNIT: usize = codec::FRAME_SAMPLES;

fn push(queue: &CaptureQueue, pcm: &[i16]) {
    assert_eq!(
        queue.push_interleaved_with::<CHANNELS>(pcm, |_, _| {}),
        pcm.len()
    );
}

#[test]
fn a_concurrent_resume_uses_the_last_terminal_primary_that_reached_transport() {
    for (resume_first, sent) in [(false, true), (true, true), (true, false)] {
        let now = Instant::now();
        let queue = CaptureQueue::new((2 * UNIT).next_power_of_two());
        let mut reader = CaptureReader::default();
        // The sender has already consumed one aligned, audible unit.
        push(&queue, &[25; UNIT]);
        assert_eq!(queue.pop(&mut [0; UNIT]), UNIT);
        let mix_end = CaptureMixFrame {
            clock: 7,
            frame: 10_000,
        };
        let end = Arc::new(CaptureEnd::new(
            queue.read_position(),
            now,
            None,
            Some(mix_end),
        ));
        reader.finish(&queue, Arc::clone(&end));
        let mut pcm = [55; UNIT];
        let handoff = now + Duration::from_millis(15);
        let CapturePacket::Padded(tail) = reader.read(&queue, &mut pcm, true, None, || handoff)
        else {
            panic!("one zero-input overlap unit is due");
        };
        assert!(!tail.measured_silence);
        assert_eq!(tail.captured, 0);
        let (position, through) = tail.terminal_padding.unwrap();
        // The 65 ms gap is within the six missing-slot limit only if the
        // transport accepted this first 10 ms of padding.
        let resume = || {
            end.resume(
                None,
                Some(CaptureMixFrame {
                    clock: mix_end.clock,
                    frame: mix_end.frame + 3120,
                }),
            )
        };
        if resume_first {
            resume();
        }
        if sent {
            reader.submitted(position, through);
        }
        if !resume_first {
            resume();
        }
        let onset = [85; UNIT];
        push(&queue, &onset);
        let resumed_at = || now + Duration::from_millis(80);
        if !sent {
            assert_eq!(
                reader.read(&queue, &mut pcm, false, None, resumed_at),
                CapturePacket::Ready
            );
            assert_eq!(pcm, onset);
            continue;
        }
        // 3120 - 480 already handed off = 2640 gap frames, or 5.5 units.
        for _ in 0..5 {
            assert!(
                matches!(reader.read(&queue, &mut pcm, false, None, resumed_at),
                CapturePacket::Padded(p) if p.captured == 0 && p.measured_silence)
            );
            assert_eq!(pcm, [0; UNIT]);
        }
        let CapturePacket::Padded(last) = reader.read(&queue, &mut pcm, false, None, resumed_at)
        else {
            panic!("resumed input must share the last half-unit");
        };
        assert!(!last.measured_silence);
        assert_eq!((last.captured, last.codec_offset(0)), (UNIT / 2, UNIT / 2));
        assert!(pcm[..UNIT / 2].iter().all(|&sample| sample == 0));
        assert_eq!(&pcm[UNIT / 2..], &onset[..UNIT / 2]);
    }
}

#[test]
fn elapsed_worker_time_cannot_certify_quiet_after_an_unknown_or_changed_clock() {
    for first_clock in [
        None,
        Some(CaptureMixFrame {
            clock: 9,
            frame: 700,
        }),
    ] {
        let now = Instant::now();
        let queue = CaptureQueue::new((2 * UNIT).next_power_of_two());
        let mut reader = CaptureReader::default();
        let end = Arc::new(CaptureEnd::new(
            queue.read_position(),
            now,
            Some(100_000_000),
            first_clock,
        ));
        reader.finish(&queue, Arc::clone(&end));
        let mut pcm = [77; UNIT];
        let due = now + Duration::from_millis(16);
        let CapturePacket::Padded(waiting) = reader.read(&queue, &mut pcm, false, None, || due)
        else {
            panic!("one bounded terminal unit is due");
        };
        assert!(!waiting.measured_silence);
        assert_eq!(waiting.captured, 0);
        let (position, through) = waiting.terminal_padding.unwrap();
        reader.submitted(position, through);
        // With neither a closing/opening timestamp pair nor matching mixer
        // positions, a long-delayed callback supplies no measured gap.
        if first_clock.is_some() {
            end.resume(
                Some(150_000_000),
                Some(CaptureMixFrame {
                    clock: 10,
                    frame: 3800,
                }),
            );
        } else {
            end.resume(None, None);
        }
        push(&queue, &[31; UNIT]);
        assert_eq!(
            reader.read(&queue, &mut pcm, false, None, || now
                + Duration::from_secs(2)),
            CapturePacket::Ready
        );
        assert_eq!(pcm, [31; UNIT]);
    }
}

#[test]
fn delayed_terminal_handoff_paces_only_the_remaining_verified_window() {
    let start = Instant::now();
    let queue = CaptureQueue::new(2048);
    let mut reader = CaptureReader::default();
    reader.finish(
        &queue,
        Arc::new(CaptureEnd::new(
            0,
            start,
            None,
            Some(CaptureMixFrame { clock: 1, frame: 0 }),
        )),
    );
    let at = |ms| start + Duration::from_micros(ms);
    let mut packet = [0; UNIT];
    let read = |reader: &mut CaptureReader, when, previous| {
        reader.read(&queue, &mut [0; UNIT], false, Some(at(previous)), || {
            at(when)
        })
    };
    // The first two zero-input codec units carried the remaining overlap.
    for (deadline, actual) in [(15_000, 15_000), (25_000, 32_400)] {
        let CapturePacket::Padded(layout) =
            reader.read(&queue, &mut packet, true, None, || at(deadline))
        else {
            panic!("terminal overlap is ready")
        };
        assert!(!layout.measured_silence);
        assert!(packet.iter().all(|&sample| sample == 0));
        let (position, through) = layout.terminal_padding.unwrap();
        reader.submitted(position, through);
        if actual > deadline {
            assert_eq!(
                read(&mut reader, actual, actual),
                CapturePacket::Waiting(at(actual + 10_000))
            );
        }
    }
    for (previous, when) in [(32_400, 42_400), (42_400, 52_400), (52_400, 62_400)] {
        let CapturePacket::Padded(layout) = read(&mut reader, when, previous) else {
            panic!("the verified interval is still live")
        };
        assert!(!layout.measured_silence);
        let (position, through) = layout.terminal_padding.unwrap();
        reader.submitted(position, through);
    }
    assert_eq!(read(&mut reader, 72_400, 62_400), CapturePacket::Pending);
    assert_eq!(
        read(&mut reader, 3_600_000_000, 62_400),
        CapturePacket::Pending
    );
    assert_eq!(queue.read_position(), 0);
}
