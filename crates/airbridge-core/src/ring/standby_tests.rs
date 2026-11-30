use super::{BufferedReader, RESAMPLE_UNIT, SampleRing};
use crate::CHANNELS;
use crate::codec::FRAME_SAMPLES;
use crate::standby::{Ticket, Winner};
use std::sync::atomic::Ordering;

fn stereo(frames: usize, seed: i32) -> Vec<i16> {
    (0..frames)
        .flat_map(|n| {
            let x = n as i32;
            [
                (seed + x * 59).rem_euclid(19_999) as i16 - 9_999,
                (seed * 7 - x * 37).rem_euclid(20_021) as i16 - 10_010,
            ]
        })
        .collect()
}

fn append_fallback(ring: &SampleRing, fallback: &[i16]) -> Ticket {
    assert_eq!(fallback.len(), FRAME_SAMPLES);
    let ticket = ring
        .prepare_standby()
        .unwrap()
        .arm(ring.write_cursor(), ring.read_cursor())
        .unwrap();
    assert_eq!(ring.push(fallback), fallback.len());
    ticket
}

#[test]
fn a_wrapped_stereo_original_stays_valid_across_partial_reads() {
    let playback = SampleRing::playback(2048);
    let start = usize::MAX - 15;
    playback.read.0.store(start, Ordering::Relaxed);
    playback.write.0.store(start, Ordering::Relaxed);
    let prefix = stereo(4, 600);
    let fallback = stereo(FRAME_SAMPLES / CHANNELS, 49);
    let original = stereo(FRAME_SAMPLES / CHANNELS, 2000);
    playback.push(&prefix);
    let ticket = append_fallback(&playback, &fallback);
    let slot = playback.standby().unwrap();

    let mut head = vec![0; prefix.len()];
    assert_eq!(playback.pop(&mut head), head.len());
    assert_eq!(head, prefix);
    assert!(slot.pending(ticket));
    assert!(slot.offer_original(ticket, &original));

    let mut result = vec![0; original.len()];
    assert_eq!(playback.pop(&mut result[..68]), 68);
    assert_eq!(slot.winner(ticket), Some(Winner::Original));
    assert_eq!(playback.pop(&mut result[68..]), original.len() - 68);
    assert_eq!(result, original);
}

#[test]
fn a_linear_reader_claims_fallback_at_its_first_nonzero_interpolation_weight() {
    let playback = SampleRing::playback(2048);
    let reference = SampleRing::new(2048);
    let prefix = stereo(1, 1500);
    let fallback = stereo(FRAME_SAMPLES / CHANNELS, 2500);
    let original = stereo(FRAME_SAMPLES / CHANNELS, 8500);
    playback.push(&prefix);
    reference.push(&prefix);
    let ticket = append_fallback(&playback, &fallback);
    reference.push(&fallback);
    let slot = playback.standby().unwrap();
    let mut phase = 0;
    let mut reference_phase = 0;
    for first in [true, false] {
        let mut actual = [0; CHANNELS];
        let mut expected = [0; CHANNELS];
        playback.pop_resampled(&mut actual, &mut phase, RESAMPLE_UNIT / 2);
        reference.pop_resampled(&mut expected, &mut reference_phase, RESAMPLE_UNIT / 2);
        assert_eq!((actual, phase), (expected, reference_phase));
        assert_eq!(slot.pending(ticket), first);
    }
    assert_eq!(slot.winner(ticket), Some(Winner::Fallback));
    assert!(!slot.offer_original(ticket, &original));
}

#[test]
fn filtered_lookahead_claims_only_the_source_it_actually_reads() {
    let playback = SampleRing::playback(2048);
    let reference = SampleRing::new(2048);
    let prefix = stereo(8, 250);
    let original = stereo(FRAME_SAMPLES / CHANNELS, 253);
    let fallback = stereo(FRAME_SAMPLES / CHANNELS, 950);
    playback.push(&prefix);
    reference.push(&prefix);
    let ticket = append_fallback(&playback, &fallback);
    reference.push(&original);
    let slot = playback.standby().unwrap();
    let renderer = BufferedReader::new();
    let oracle = BufferedReader::new();
    let mut phase = 0;
    let mut reference_phase = 0;
    for (step, frames) in [1, 5, 32, 3].into_iter().enumerate() {
        if step == 1 {
            // The first callback saw the whole physical queue, but its filter
            // support was entirely inside the prefix.
            assert!(slot.pending(ticket));
            assert!(slot.offer_original(ticket, &original));
        }
        let mut out = vec![0; frames * CHANNELS];
        let mut expected = vec![0; out.len()];
        let rate = RESAMPLE_UNIT + 59;
        let offset = RESAMPLE_UNIT / 2;
        let (read, _) = renderer.read(&playback, &mut out, &mut phase, rate, 0, 0, offset);
        let (want, _) = oracle.read(
            &reference,
            &mut expected,
            &mut reference_phase,
            rate,
            0,
            0,
            offset,
        );
        assert_eq!(
            (out, read.samples, phase),
            (expected, want.samples, reference_phase)
        );
        assert_eq!(playback.read_cursor(), reference.read_cursor());
    }
    assert_eq!(slot.winner(ticket), Some(Winner::Original));
}

#[test]
fn recovery_search_cannot_claim_a_future_source_by_inspecting_it() {
    let playback = SampleRing::playback(2048);
    let reference = SampleRing::new(2048);
    let prefix = stereo(256, 4700);
    let original = stereo(FRAME_SAMPLES / CHANNELS, 800);
    let fallback = stereo(FRAME_SAMPLES / CHANNELS, 100);
    playback.push(&prefix);
    reference.push(&prefix);
    let ticket = append_fallback(&playback, &fallback);
    reference.push(&original);
    let slot = playback.standby().unwrap();
    assert_eq!(playback.recovery_skip(150, 120, 0), None);
    assert!(slot.pending(ticket));
    assert!(slot.offer_original(ticket, &original));

    let mut out = vec![0; 300 * CHANNELS];
    let mut expected = vec![0; out.len()];
    playback.pop_recovery(&mut out, RESAMPLE_UNIT / 3, 84);
    reference.pop_recovery(&mut expected, RESAMPLE_UNIT / 3, 84);
    assert_eq!(out, expected);
    assert_eq!(playback.read_cursor(), reference.read_cursor());
    assert_eq!(slot.winner(ticket), Some(Winner::Original));
}

#[test]
fn one_callback_can_read_adjacent_immutable_original_winners() {
    let playback = SampleRing::playback(4096);
    let fallback = stereo(FRAME_SAMPLES / CHANNELS, 134);
    let earlier = stereo(FRAME_SAMPLES / CHANNELS, 945);
    let later = stereo(FRAME_SAMPLES / CHANNELS, 431);
    let first = append_fallback(&playback, &fallback);
    let slot = playback.standby().unwrap();
    assert!(slot.offer_original(first, &earlier));
    let second = append_fallback(&playback, &fallback);
    assert!(slot.offer_original(second, &later));

    let mut output = vec![0; FRAME_SAMPLES + 74];
    assert_eq!(playback.pop(&mut output), output.len());
    assert_eq!(&output[..FRAME_SAMPLES], &earlier);
    assert_eq!(&output[FRAME_SAMPLES..], &later[..74]);

    let mut rest = vec![0; FRAME_SAMPLES - 74];
    assert_eq!(playback.pop(&mut rest), rest.len());
    assert_eq!(rest, later[74..]);
}

#[test]
fn ordinary_writes_retire_spent_overlays_before_a_full_cursor_lap() {
    let playback = SampleRing::playback(2048);
    let fallback = stereo(FRAME_SAMPLES / CHANNELS, 421);
    let original = stereo(FRAME_SAMPLES / CHANNELS, 552);
    let unrelated = stereo(FRAME_SAMPLES / CHANNELS, 716);
    let first = append_fallback(&playback, &fallback);
    let slot = playback.standby().unwrap();
    assert!(slot.offer_original(first, &original));
    let mut buf = vec![0; FRAME_SAMPLES];
    assert_eq!(playback.pop(&mut buf), FRAME_SAMPLES);
    assert_eq!(buf, original);

    // The writer observes that this physical overlay has been fully read.
    playback.push(&[11, 12]);
    playback.discard(2);
    // Fast-forward through a full usize cycle of ordinary stereo traffic.
    playback.read.0.store(0, Ordering::Relaxed);
    playback.write.0.store(0, Ordering::Relaxed);
    playback.push(&unrelated);
    assert_eq!(playback.pop(&mut buf), FRAME_SAMPLES);
    assert_eq!(buf, unrelated);
}

#[test]
fn discarding_a_source_finalizes_it_before_any_later_publication() {
    let ring = SampleRing::playback(2048);
    let fallback = stereo(FRAME_SAMPLES / CHANNELS, 39);
    let original = stereo(FRAME_SAMPLES / CHANNELS, 46);
    let ticket = append_fallback(&ring, &fallback);
    let gate = ring.standby().unwrap();
    ring.discard(CHANNELS);
    assert_eq!(gate.winner(ticket), Some(Winner::Fallback));
    assert!(!gate.offer_original(ticket, &original));
    let mut remaining = vec![0; FRAME_SAMPLES - CHANNELS];
    assert_eq!(ring.pop(&mut remaining), remaining.len());
    assert_eq!(remaining, fallback[CHANNELS..]);
}

#[test]
fn a_wholly_skipped_source_cannot_win_after_the_splice_returns() {
    let ring = SampleRing::playback(4096);
    let fallback = stereo(FRAME_SAMPLES / CHANNELS, 64);
    let original = stereo(FRAME_SAMPLES / CHANNELS, 105);
    let prefix = stereo(10, 491);
    let tail = stereo(240, 817);
    ring.push(&prefix);
    let ticket = append_fallback(&ring, &fallback);
    ring.push(&tail);
    // Two output frames use prefix frame 0 and tail frame 12.
    let mut out = [0; 2 * CHANNELS];
    let skip = 501;
    let read = ring.pop_recovery(&mut out, 0, skip);
    assert_eq!(read.samples, out.len());
    assert_eq!(&out[..2], &prefix[..2]);
    assert_eq!(&out[2..], &tail[12 * CHANNELS..13 * CHANNELS]);
    let gate = ring.standby().unwrap();
    assert_eq!(gate.winner(ticket), Some(Winner::Fallback));
    assert!(!gate.offer_original(ticket, &original));
}

#[test]
fn a_clean_ring_never_allocates_standby_on_publish_render_or_discard() {
    let ring = SampleRing::playback(2048);
    let capture = SampleRing::new(2048);
    assert!(capture.prepare_standby().is_none());
    assert!(ring.standby().is_none());
    let raw = stereo(256, 57);
    ring.push(&raw);
    let mut output = [0; 32];
    ring.pop(&mut output);
    ring.pop_resampled(&mut output, &mut 4000, RESAMPLE_UNIT);
    BufferedReader::new().read(&ring, &mut output, &mut 1000, RESAMPLE_UNIT, 1, 32, 0);
    ring.discard(4);
    assert!(ring.standby().is_none());
    let first = ring.prepare_standby().unwrap();
    assert!(std::ptr::eq(first, ring.prepare_standby().unwrap()));
    assert!(std::ptr::eq(first, ring.standby().unwrap()));
}

#[test]
fn ordinary_audio_keeps_rendering_while_the_worker_initializes_the_first_bank() {
    use std::sync::{Barrier, mpsc};
    use std::thread;
    use std::time::Duration;
    let ring = SampleRing::playback(2048);
    let raw = [77, -54, 813, -46];
    ring.push(&raw);
    let initializing = Barrier::new(2);
    thread::scope(|threads| {
        let (finish, release) = mpsc::channel();
        let (samples, result) = mpsc::channel();
        let ring_ref = &ring;
        let barrier = &initializing;
        threads.spawn(move || {
            ring_ref.standby.as_ref().unwrap().get_or_init(move || {
                barrier.wait();
                release.recv().unwrap();
                Box::new(crate::standby::Standby::new())
            });
        });
        initializing.wait();
        threads.spawn(move || {
            let mut output = [0; 4];
            ring_ref.pop(&mut output);
            samples.send(output).unwrap();
        });
        let played = result.recv_timeout(Duration::from_secs(2));
        finish.send(()).unwrap();
        assert_eq!(played.unwrap(), raw);
    });
}
