use super::*;

const TARGET: usize = 20;
const SLOTS: usize = 50;
const FRAMES: u64 = (FRAME_SAMPLES / CHANNELS) as u64;

#[derive(Clone, Copy, Debug)]
enum Material {
    Plc,
    Repeat,
    History,
}

#[derive(Clone, Copy, Debug)]
enum Late {
    Absent,
    BeforeExpiry,
    AtExpiry,
}

fn bodies() -> Vec<Vec<u8>> {
    let mut encoder = crate::lc3::Encoder::new().unwrap();
    (0..SLOTS)
        .map(|seq| {
            let pcm = std::array::from_fn::<_, FRAME_SAMPLES, _>(|i| {
                let frame = seq * FRAMES as usize + i / CHANNELS;
                let hz = [379.0, 941.0][i % CHANNELS];
                let angle = frame as f64 * hz * std::f64::consts::TAU / SAMPLE_RATE as f64;
                (8_000.0 * angle.sin()) as i16
            });
            let mut encoded = [0; 60];
            assert!(encoder.encode(CHANNELS, &pcm, &mut encoded));
            let mut body =
                typed_header(seq as u64, true, 1, PrimaryFormat::Lc3Stereo10, false).to_vec();
            body.extend_from_slice(&encoded);
            body
        })
        .collect()
}

fn feed(playback: &mut Playback, seq: usize, bodies: &[Vec<u8>], now: Instant, material: Material) {
    if seq == TARGET {
        return;
    }
    if seq == TARGET + 1 && matches!(material, Material::History) {
        let mut body = typed_header(seq as u64, true, 1, PrimaryFormat::Lc3Stereo10, true).to_vec();
        body.push(1);
        body.extend_from_slice(&bodies[seq][HEADER..]);
        body.extend_from_slice(&bodies[TARGET][HEADER..]);
        playback.ingest(&body, now);
    } else {
        playback.ingest(&bodies[seq], now);
    }
}

#[derive(Debug)]
struct Result {
    reports: [Option<u16>; 2],
    lost: u64,
    original: u64,
    repeat: u64,
    history: u64,
    plc: u64,
}

fn run(bodies: &[Vec<u8>], material: Material, late: Late) -> Result {
    let start = Instant::now();
    let mut playback = Playback::new(PrimaryDecoder::new().unwrap(), start);
    let mut reports = [None; 2];
    let mut committed = None;
    let mut source_commits = 0;
    for millis in 0..=500_u64 {
        let now = start + Duration::from_millis(millis);
        if millis == 216 {
            if matches!(material, Material::Repeat) {
                assert_eq!(
                    playback.ingest_repeat(&bodies[TARGET], now, None),
                    Arrival::Repeat
                );
            }
            feed(&mut playback, TARGET + 1, bodies, now, material);
        }
        if millis >= 13 && (millis - 13).is_multiple_of(10) {
            let seq = ((millis - 13) / 10) as usize;
            if seq != TARGET + 1 {
                feed(&mut playback, seq, bodies, now, material);
            }
        }
        if let Some(at) = committed {
            if now == at + LATE_GRACE - Duration::from_millis(1) {
                assert_eq!(
                    playback.ingest_repeat(&bodies[TARGET], now, None),
                    Arrival::Ignored
                );
                if matches!(late, Late::BeforeExpiry) {
                    playback.ingest(&bodies[TARGET], now);
                    playback.ingest(&bodies[TARGET], now);
                }
            }
            if now == at + LATE_GRACE && matches!(late, Late::AtExpiry) {
                playback.ingest(&bodies[TARGET], now);
                playback.ingest(&bodies[TARGET], now);
            }
        }
        let source = playback.next;
        let mut outputs = 0;
        playback.drain(now, |pcm, _| {
            assert_eq!(pcm.len(), FRAME_SAMPLES);
            outputs += 1;
        });
        if source == Some(TARGET as u64) && outputs != 0 {
            source_commits += outputs;
            assert!(committed.replace(now).is_none());
            assert!(
                now < start + FEEDBACK_INTERVAL && now + LATE_GRACE > start + FEEDBACK_INTERVAL
            );
        }
        if matches!(millis, 250 | 500) {
            let index = (millis / 250 - 1) as usize;
            reports[index] = playback.feedback(now);
            if matches!((material, late), (Material::Repeat, Late::Absent)) {
                // The actual first report renews the existing hold protection;
                // processing the same repeat's later rate loss must not renew it.
                assert_eq!(playback.decay_at, start + FEEDBACK_INTERVAL + HOLD_DECAY);
            }
            assert!(
                reports[index].is_some(),
                "insufficient launch-window denominator"
            );
        }
    }
    assert_eq!(source_commits, 1, "{material:?}/{late:?}");
    let evidence = playback.take_decode_evidence();
    Result {
        reports,
        lost: playback.take_lost_packets(),
        original: evidence.original_frames,
        repeat: evidence.repeat_frames,
        history: evidence.history_frames,
        plc: evidence.plc_frames,
    }
}

#[test]
fn repeat_history_and_plc_share_raw_loss_report_maturity() {
    let bodies = bodies();
    let plc = run(&bodies, Material::Plc, Late::Absent);
    let repeat = run(&bodies, Material::Repeat, Late::Absent);
    let history = run(&bodies, Material::History, Late::Absent);
    assert_eq!(plc.reports[0], Some(0));
    assert!(plc.reports[1].unwrap() > 0);
    for result in [&repeat, &history] {
        assert_eq!(result.reports, plc.reports);
        assert_eq!(result.original, plc.original);
        assert_eq!(result.lost, 1);
        assert_eq!(result.plc, 0);
    }
    assert_eq!(plc.lost, 1);
    assert_eq!((plc.plc, plc.repeat, plc.history), (FRAMES, 0, 0));
    assert_eq!((repeat.repeat, repeat.history), (FRAMES, 0));
    assert_eq!((history.repeat, history.history), (0, FRAMES));
}

#[test]
fn only_an_original_strictly_before_expiry_cancels_repeat_raw_loss_once() {
    let bodies = bodies();
    let rescued = run(&bodies, Material::Repeat, Late::BeforeExpiry);
    let expired = run(&bodies, Material::Repeat, Late::AtExpiry);
    assert_eq!(rescued.reports, [Some(0); 2]);
    assert_eq!(expired.reports[0], Some(0));
    assert!(expired.reports[1].unwrap() > 0);
    assert_eq!(rescued.lost, 1, "deadline loss remains visible");
    assert_eq!(expired.lost, 1);
    assert_eq!(
        (rescued.repeat, rescued.history, rescued.plc),
        (FRAMES, 0, 0)
    );
    assert_eq!(
        (expired.repeat, expired.history, expired.plc),
        (FRAMES, 0, 0)
    );
}

fn terminal_repeat(bodies: &[Vec<u8>]) -> (Playback, Instant) {
    let start = Instant::now();
    let mut playback = Playback::new(PrimaryDecoder::new().unwrap(), start);
    playback.ingest(&bodies[0], start);
    playback.drain(playback.deadline.unwrap(), |_, _| {});
    assert_eq!(
        playback.ingest_repeat(&bodies[1], start + FRAME_TIME, None),
        Arrival::Repeat
    );
    let due = playback.deadline.unwrap();
    (playback, due)
}

#[test]
fn terminal_repeat_matures_through_speculative_silence_but_reset_discards_pending_rate_loss() {
    let bodies = bodies();
    for reset in [false, true] {
        let (mut playback, due) = terminal_repeat(&bodies);
        playback.drain(due, |_, _| {});
        let evidence = playback.take_decode_evidence();
        assert_eq!(evidence.repeat_frames, FRAMES);
        assert_eq!(playback.missing, 0);
        if reset {
            playback.reset(due + FRAME_TIME);
        } else {
            playback.drain(due + FRAME_TIME, |_, _| {});
        }
        playback.drain(due + LATE_GRACE, |_, _| {});
        assert_eq!(playback.missing, u32::from(!reset));
    }
}

#[test]
fn already_received_late_original_credits_rate_without_relabeling_repeat_pcm() {
    let bodies = bodies();
    let (mut playback, due) = terminal_repeat(&bodies);
    let late = due + Duration::from_millis(1);
    playback.ingest(&bodies[1], late);
    let mut supplied = 0;
    playback.drain(late, |pcm, _| supplied += pcm.len());
    assert_eq!(supplied, FRAME_SAMPLES);
    assert_eq!(playback.missing, 0);
    assert_eq!(playback.good, 2);
    let evidence = playback.take_decode_evidence();
    assert_eq!(evidence.original_frames, FRAMES);
    assert_eq!(evidence.repeat_frames, FRAMES);
    assert_eq!(evidence.plc_frames, 0);
    playback.drain(late + LATE_GRACE, |_, _| {});
    assert_eq!(playback.missing, 0);
}

#[test]
fn late_exact_two_slot_original_only_credits_the_valid_half() {
    let bodies = bodies();
    let mut primer = typed_header(0, true, 2, PrimaryFormat::Lc3Stereo10, false).to_vec();
    primer.extend_from_slice(&bodies[0][HEADER..]);
    let mut aggregate = typed_header(1, true, 2, PrimaryFormat::Lc3Stereo20, false).to_vec();
    aggregate.extend_from_slice(&bodies[1][HEADER..]);
    aggregate.extend(std::iter::repeat_n(0xff, bodies[2].len() - HEADER));
    let mut different = aggregate.clone();
    different[HEADER..bodies[3].len()].copy_from_slice(&bodies[3][HEADER..]);

    let mut reference_pcm = None;
    for native in [None, Some(&different), Some(&aggregate)] {
        let start = Instant::now();
        let mut playback = Playback::new(PrimaryDecoder::new().unwrap(), start);
        playback.ingest(&primer, start);
        playback.drain(playback.deadline.unwrap(), |_, _| {});
        playback.take_decode_evidence();
        playback.good = 0;
        assert_eq!(
            playback.ingest_repeat(&aggregate, start + FRAME_TIME, None),
            Arrival::Repeat,
        );
        let due = playback.deadline.unwrap();
        let mut rendered = Vec::new();
        playback.drain(due, |pcm, concealed| {
            assert!(concealed);
            rendered.extend_from_slice(pcm);
        });
        assert_eq!(rendered.len(), 2 * FRAME_SAMPLES);
        if let Some(reference) = &reference_pcm {
            assert_eq!(reference, &rendered);
        } else {
            reference_pcm = Some(rendered);
        }
        let evidence = playback.take_decode_evidence();
        assert_eq!(
            (evidence.repeat_frames, evidence.plc_frames),
            (FRAMES, FRAMES)
        );
        assert_eq!(evidence.deadline_misses.slots, 2);
        assert_eq!(playback.take_lost_packets(), 1);
        assert_eq!((playback.good, playback.missing), (0, 0));
        if let Some(native) = native {
            let before_expiry = due + LATE_GRACE - Duration::from_millis(1);
            playback.ingest(native, before_expiry);
            playback.ingest(native, before_expiry);
        }
        playback.finalize_missing(due + LATE_GRACE);
        let matching = native == Some(&aggregate);
        assert_eq!(
            (playback.good, playback.missing),
            if matching { (1, 1) } else { (0, 2) }
        );
        assert_eq!(playback.take_lost_packets(), 0);
    }
}

#[test]
fn repeat_rate_pool_saturation_preserves_older_observations_and_reuses_a_resolved_cell() {
    let bodies = bodies();
    let start = Instant::now();
    let mut playback = Playback::new(PrimaryDecoder::new().unwrap(), start);
    playback.ingest(&bodies[0], start);
    playback.drain(playback.deadline.unwrap(), |_, _| {});
    playback.take_decode_evidence();
    playback.good = 0;

    // Compress only the fixture's due times to force the overload boundary.
    // Every group still enters through repeat intake and the real decode path.
    let at = start + FRAME_TIME;
    let burst = REPEAT_RATE_CAPACITY + 1;
    let select = |playback: &mut Playback, seq: usize, now| {
        assert_eq!(playback.next, Some(seq as u64));
        playback.deadline = Some(now);
        assert_eq!(
            playback.ingest_repeat(&bodies[seq], now, None),
            Arrival::Repeat
        );
        let mut supplied = 0;
        playback.drain(now, |pcm, concealed| {
            assert!(!concealed);
            supplied += pcm.len();
        });
        assert_eq!(supplied, FRAME_SAMPLES);
    };
    for seq in 1..=burst {
        select(&mut playback, seq, at);
    }
    let pending = |playback: &Playback| {
        playback
            .provisional
            .iter()
            .filter(|slot| slot.repeat_rate.is_some())
            .map(|slot| slot.packet)
            .collect::<Vec<_>>()
    };
    assert_eq!(pending(&playback), (1..burst as u64).collect::<Vec<_>>());
    assert_eq!(
        playback.repeat_rates.iter().flatten().count(),
        REPEAT_RATE_CAPACITY
    );
    assert_eq!((playback.good, playback.missing), (0, 0));

    let resolve = at + Duration::from_millis(1);
    // An overflow entry has no exact identity to reconcile.
    playback.ingest(&bodies[burst], resolve);
    playback.ingest(&bodies[burst], resolve);
    assert_eq!((playback.good, playback.missing), (0, 0));
    playback.ingest(&bodies[1], resolve);
    playback.ingest(&bodies[1], resolve);
    assert_eq!((playback.good, playback.missing), (1, 0));
    select(&mut playback, burst + 1, resolve);
    let expected: Vec<_> = (2..burst as u64).chain([burst as u64 + 1]).collect();
    assert_eq!(pending(&playback), expected);

    let sample_native = |playback: &mut Playback, first: usize, now| {
        for (seq, body) in bodies.iter().enumerate().skip(first).take(10) {
            assert_eq!(playback.next, Some(seq as u64));
            playback.deadline = Some(now);
            assert_eq!(
                playback.ingest(body, now),
                Arrival::Accepted { signal: true }
            );
            let old_applied = playback.applied_extra;
            let expected_growth = playback
                .effective_target_extra()
                .saturating_sub(old_applied)
                .min(SLEW_FRAMES);
            let originals = playback.decode_evidence.original_frames;
            let mut publication = None;
            playback.drain(now, |pcm, concealed| {
                assert!(!concealed);
                assert!(publication.replace(pcm.len()).is_none());
            });
            let growth = playback.applied_extra.saturating_sub(old_applied);
            assert_eq!(growth, expected_growth);
            assert_eq!(publication, Some(FRAME_SAMPLES + growth * CHANNELS));
            assert_eq!(playback.decode_evidence.original_frames - originals, FRAMES);
            assert_eq!(playback.next, Some(seq as u64 + 1));
        }
    };
    let maturity = at + LATE_GRACE;
    let early = maturity - Duration::from_nanos(1);
    sample_native(&mut playback, burst + 2, early);
    assert_eq!((playback.good, playback.missing), (11, 0));
    playback.feedback_at = early;
    assert_eq!(playback.feedback(early), Some(0));

    playback.finalize_missing(maturity);
    assert_eq!(pending(&playback), [burst as u64 + 1]);
    // Fifteen exact identified losses suffice for a genuine rate report.
    // The matured overflow separately invalidates just this field.
    assert_eq!((playback.good, playback.missing), (0, burst as u32 - 2));
    playback.feedback_at = maturity;
    assert_eq!(playback.feedback(maturity), None);
    assert_eq!((playback.good, playback.missing), (0, 0));

    let next_report = maturity + FEEDBACK_INTERVAL;
    sample_native(&mut playback, burst + 12, resolve + LATE_GRACE);
    playback.finalize_missing(resolve + LATE_GRACE);
    playback.finalize_missing(resolve + LATE_GRACE);
    assert!(pending(&playback).is_empty());
    assert!(playback.repeat_rates.iter().all(Option::is_none));
    assert_eq!((playback.good, playback.missing), (10, 1));
    assert_eq!(playback.feedback(next_report), Some(1000 / 11));
    assert_eq!(playback.take_lost_packets(), (burst + 1) as u64);
    assert_eq!(
        playback.take_decode_evidence().repeat_frames,
        (burst + 1) as u64 * FRAMES
    );
}

#[test]
fn unavailable_loss_does_not_refresh_sender_rate_evidence_but_quality_can_update() {
    use crate::{
        evidence_time, quality, Config, EvidenceTime, Mode, PairingKey, Receiver, Session,
    };
    use std::sync::atomic::Ordering;

    let session = Session::start(Config {
        bind: "127.0.0.1:0".parse().unwrap(),
        mode: Mode::Host,
        key: PairingKey::generate().unwrap(),
    })
    .unwrap();
    session.shutdown();
    let shared = &session.inner;
    shared.set_peer(Some(crate::Peer {
        addr: "127.0.0.1:49760".parse().unwrap(),
        epoch: [1; 16],
    }));
    let generation = shared
        .audio_evidence
        .link_generation
        .load(Ordering::Acquire);
    let initial = EvidenceTime::model(Instant::now());
    let seed = [47u16.to_le_bytes(), 50u16.to_le_bytes()].concat();
    Receiver::record_feedback_received(shared, &seed, initial);
    let raw = shared.audio_feedback.load(Ordering::Relaxed);
    let receipt = shared.feedback_receipt.snapshot(generation).unwrap();
    assert_eq!(raw as u16, 47);
    assert_eq!(receipt.report, raw);
    assert_eq!(receipt.received_ns, initial.age.unwrap().ns());

    let later = EvidenceTime::model(initial.active + FEEDBACK_INTERVAL);
    let unavailable = [quality::UNAVAILABLE.to_le_bytes(), 120u16.to_le_bytes()].concat();
    Receiver::record_feedback_received(shared, &unavailable, later);
    assert_eq!(shared.audio_feedback.load(Ordering::Relaxed), raw);
    assert_eq!(
        shared
            .audio_evidence
            .link_generation
            .load(Ordering::Acquire),
        generation
    );
    assert_eq!(shared.feedback_receipt.snapshot(generation), Some(receipt));
    assert_eq!(
        evidence_time::peer_report(
            later.age,
            shared.peer_quality_report.load(Ordering::Relaxed)
        ),
        Some(120)
    );
}
