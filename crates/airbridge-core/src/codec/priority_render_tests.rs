use super::*;
use crate::latency::CaptureTiming;
use crate::playout::{priority_target_frames, Playout, BUFFER_SAMPLES};
use crate::ring::SampleRing;

#[test]
fn priority_moves_presented_audio_in_both_directions_on_a_running_clean_stream() {
    const PHASE_MS: u64 = 8_000;
    const CALLBACK_FRAMES: usize = 192;
    let start = Instant::now();
    let mut encoder = PrimaryEncoder::new().unwrap();
    let encoding =
        PrimaryEncoding::with_budget(START_RATE, repair::primary_bitrate(START_RATE, 100), 1);
    let tone = std::array::from_fn::<_, FRAME_SAMPLES, _>(|i| {
        let phase = (i / CHANNELS % 48) as f32 * std::f32::consts::TAU / 48.0;
        (phase.sin() * 6000.0) as i16
    });
    let mut receiver = Playback::new(PrimaryDecoder::new().unwrap(), start);
    let speaker = Playout::new();
    let queue = SampleRing::new(BUFFER_SAMPLES);
    let epoch = speaker.recovery_epoch();
    let capacity = || OutputCapacity {
        staging_advance: speaker.buffered_staging_advance(epoch),
        playing_route: speaker.playing_route(),
        callback_frames: 0,
        stable_callback: None,
        ..crate::output_capacity(&queue, 0)
    };
    let mut markers = VecDeque::new();
    let mut ages = [Vec::new(), Vec::new(), Vec::new()];
    let mut started = false;

    for ms in 0..3 * PHASE_MS {
        let phase = (ms / PHASE_MS) as usize;
        let priority = [100, 0, 100][phase];
        let target = priority_target_frames(priority);
        receiver.set_protection_preference(priority);
        let now = start + Duration::from_millis(ms);
        // Ten milliseconds of captured PCM followed by a fixed 3 ms delivery.
        if ms >= 13 && (ms - 13).is_multiple_of(10) {
            let sequence = (ms - 13) / 10;
            let mut bytes = [0; MAX_PACKET];
            let n = encoder.encode(&tone, encoding, &mut bytes).unwrap();
            let mut packet = typed_header(sequence, true, 1, encoding.format, false).to_vec();
            packet.extend_from_slice(&bytes[..n]);
            let tag = AudioTag {
                commitment: Some(crate::latency::PresentationCommitment::for_test()),
                frame: 240 + crate::lc3::DELAY_FRAMES,
                timing: CaptureTiming {
                    time_ns: (sequence * 10 + 5) * 1_000_000,
                    uncertainty_ns: 0,
                },
            };
            assert_eq!(
                receiver.ingest_record(&packet, now, Some(tag), false, Some(capacity())),
                Arrival::Accepted { signal: true }
            );
        }
        receiver.drain_to_route(
            now,
            || (epoch, capacity()),
            |&token, frames, step| {
                speaker.reuse_recovery_for_hold(
                    queue.len() / CHANNELS,
                    token,
                    frames,
                    step,
                    crate::PLAYOUT_TARGET_FRAMES,
                )
            },
            |token, pcm, concealed, debt, tag, state| {
                assert!(!concealed);
                if let Some(tag) = tag {
                    markers.push_back((
                        queue.write_cursor() + tag.frame * CHANNELS,
                        tag.timing.time_ns,
                    ));
                }
                assert_eq!(queue.push(pcm), pcm.len());
                speaker.set_buffered_source(token, state.buffered);
                if state.interrupts_clean_playback {
                    speaker.interrupt_buffered_qualification();
                }
                if debt != 0 {
                    assert!(speaker.add_recovery_frames_for(token, debt));
                }
                Some(token)
            },
        );
        if receiver.feedback_due(now) {
            receiver.feedback_for_route(now, epoch);
        }
        if !ms.is_multiple_of(4) {
            continue;
        }
        let mut pcm = [0; CALLBACK_FRAMES * CHANNELS];
        let generation = speaker.device_generation();
        let rendered = speaker.render(&queue, &mut pcm, target);
        speaker.finish_device_buffer(&mut pcm, &rendered, generation);
        started |= rendered.samples != 0;
        if started {
            assert_eq!(rendered.samples, pcm.len(), "short callback at {ms} ms");
        }
        assert!(!rendered.underrun);
        assert_eq!(rendered.dropped_frames, 0);
        while let Some(&(cursor, capture_ns)) = markers.front() {
            if cursor >= queue.read_cursor() {
                break;
            }
            if ms % PHASE_MS >= PHASE_MS - 1_000 {
                if let Some((offset, _)) = rendered.source.and_then(|map| map.output_for(cursor)) {
                    let render_ns =
                        ms * 1_000_000 + offset as u64 * 1_000_000_000 / u64::from(SAMPLE_RATE);
                    ages[phase].push(render_ns - capture_ns);
                }
            }
            markers.pop_front();
        }
    }
    let median_ns = ages.map(|mut values| {
        assert!(
            values.len() >= 90,
            "missing captured-frame presentation times"
        );
        values.sort_unstable();
        values[values.len() / 2]
    });
    // In paired source-marker and waveform replays of this exact 192-frame
    // route, lowering priority advanced playback by 176 PCM frames and
    // restoring protection returned 134 frames. The markers resolve a single
    // sample. Require at least 120 frames (2.5 ms) in each direction and
    // recovery to within 2 ms of the original high-priority presentation.
    let measured_change_ns = 120 * 1_000_000_000 / u64::from(SAMPLE_RATE);
    eprintln!("median capture-to-render ages (ns): {median_ns:?}");
    assert!(median_ns[1] + measured_change_ns <= median_ns[0].min(median_ns[2]));
    assert!(median_ns[0].abs_diff(median_ns[2]) <= 2_000_000);
    assert_eq!(receiver.take_decode_evidence().plc_frames, 0);
}
