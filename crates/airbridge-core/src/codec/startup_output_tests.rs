//! Real Session initial-output maintenance; deterministic ingress after worker shutdown.
//! No native device, encoded reanchor or target edit.
use super::*;
use crate::latency::CaptureTiming;
use crate::playback_preroll::{set_test_now_ns, startup_test_session};
use std::collections::BTreeSet;
use std::sync::atomic::Ordering;

const CLUSTER_CAPTURES_MS: [u64; 3] = [800, 810, 820];
const CLUSTER_ARRIVAL_MS: u64 = CLUSTER_CAPTURES_MS[2];

#[derive(Debug, Default)]
struct RetainedBranch {
    arrivals: Vec<(u64, u64)>,
    entered_at_ms: Option<u64>,
    long_expiry_at_ms: Option<u64>,
    first_buffered_publication_ms: Option<u64>,
    last_buffered_publication_ms: Option<u64>,
    final_intake_wait_us: u64,
}

#[derive(Clone, Copy, Debug)]
enum Schedule {
    Blocked,
    Running,
    AfterSourceStall,
    ShortClip,
}
#[derive(Clone, Debug)]
struct Span {
    first: usize,
    end: usize,
    sequence: u64,
    intake_wait_us: u64,
}

#[derive(Debug, Default)]
struct ActiveStallTrace {
    input_hash: u64,
    before_stall: Option<(u64, u64, usize)>, // callback ms, native sequence, output frame
    maintenance_refused: bool,
    resume: Option<(u64, usize, usize)>, // callback ms, ready slots, PCM frames
    expiry_extension: Option<(u64, u64)>, // arrival ms, already queued original sequence
    tail: Vec<(u64, u64, u64)>, // sequence, intake wait us, tagged output age us
    ready_peak: usize,
    pcm_peak: usize,
}
#[derive(Debug)]
struct Outcome {
    startup_discard: usize,
    prepare_discard: usize,
    consumed: usize,
    published: usize,
    discard_spans: Vec<(u64, usize, usize, u64, u64)>,
    first_presented: Option<u64>,
    first_age_us: Option<u64>,
    late_age_us: Option<u64>,
    resume_ready: usize,
    final_ready: usize,
    final_pcm: usize,
    expired: u64,
    first_source_ms: Option<u64>,
    final_wait_us: u64,
    priming: usize,
    output_hash: u64,
    concealed: usize,
    reorder_retired: u64,
    accepted_native: usize,
    published_native: usize,
    queued_native: usize,
    retired_native: Vec<u64>,
    clip_marker_seen: bool,
    clip_backed_stereo_frames: usize,
    prepare_spans: Vec<(u64, usize, usize, u64, u64)>,
    retained_branch: RetainedBranch,
    active_stall: ActiveStallTrace,
}

fn run(extra_maintenance: bool, phase: u64, schedule: Schedule) -> Outcome {
    run_with_delivery(extra_maintenance, phase, schedule, false)
}

fn run_with_delivery(
    extra_maintenance: bool,
    phase: u64,
    schedule: Schedule,
    cluster_deliveries: bool,
) -> Outcome {
    let origin = Instant::now();
    struct ResetClock;
    impl Drop for ResetClock {
        fn drop(&mut self) {
            set_test_now_ns(None);
        }
    }
    let _clock = ResetClock;
    set_test_now_ns(Some(1));
    let session = startup_test_session();
    let shared = &session.inner;
    let p = &shared.playout;
    let q = &shared.playback;
    let mut opening = session.begin_playback_preroll();
    let mut startup = session.begin_playback_startup();
    let mut opening_live = true;
    let mut rx = Playback::new(PrimaryDecoder::new().unwrap(), origin).with_protection_floor(100);
    let route = p.recovery_epoch();
    let device = p.device_generation();
    let active_stall = matches!(schedule, Schedule::AfterSourceStall);
    let capacity = || shared.playback_capacity().1;
    let mut clip_pcm = None;
    let plan =
        PrimaryEncoding::with_budget(START_RATE, repair::primary_bitrate(START_RATE, 100), 1);
    let mut encoder = PrimaryEncoder::new().unwrap();
    let mut spans = Vec::<Span>::new();
    let mut accepted_native = BTreeSet::new();
    let mut published_native = BTreeSet::new();
    let mut out = Outcome {
        startup_discard: 0,
        prepare_discard: 0,
        consumed: 0,
        published: 0,
        discard_spans: Vec::new(),
        first_presented: None,
        first_age_us: None,
        late_age_us: None,
        resume_ready: 0,
        final_ready: 0,
        final_pcm: 0,
        expired: 0,
        first_source_ms: None,
        final_wait_us: 0,
        priming: 0,
        output_hash: 0xcbf29ce484222325,
        concealed: 0,
        reorder_retired: 0,
        accepted_native: 0,
        published_native: 0,
        queued_native: 0,
        retired_native: Vec::new(),
        clip_marker_seen: false,
        clip_backed_stereo_frames: 0,
        prepare_spans: Vec::new(),
        retained_branch: RetainedBranch::default(),
        active_stall: ActiveStallTrace::default(),
    };
    let resume = 1900 + phase;
    let horizon = if matches!(schedule, Schedule::ShortClip) {
        200
    } else {
        6000
    };
    for ms in 0..=horizon {
        let now = origin + Duration::from_millis(ms);
        let boot = 1 + ms * 1_000_000;
        set_test_now_ns(Some(boot));
        let arrivals = if cluster_deliveries && CLUSTER_CAPTURES_MS.contains(&ms) {
            if ms == CLUSTER_ARRIVAL_MS {
                &CLUSTER_CAPTURES_MS[..]
            } else {
                &[][..]
            }
        } else if ms % 10 == 0 && (!matches!(schedule, Schedule::ShortClip) || ms == 30) {
            std::slice::from_ref(&ms)
        } else {
            &[][..]
        };
        for &captured_ms in arrivals {
            assert!(captured_ms <= ms, "cannot deliver a future source");
            let seq = captured_ms / 10;
            let pcm: [i16; FRAME_SAMPLES] = std::array::from_fn(|i| {
                let hz = if i % CHANNELS == 0 { 379.0f64 } else { 941.0 };
                (8000.0
                    * (std::f64::consts::TAU * hz * (seq as usize * 480 + i / CHANNELS) as f64
                        / 48000.0)
                        .sin()) as i16
            });
            let mut encoded = [0; MAX_PACKET];
            let n = encoder.encode(&pcm, plan, &mut encoded).unwrap();
            let mut packet = typed_header(seq, true, 1, plan.format, false).to_vec();
            packet.extend_from_slice(&encoded[..n]);
            if active_stall {
                for &byte in &packet {
                    out.active_stall.input_hash = (out.active_stall.input_hash ^ u64::from(byte))
                        .wrapping_mul(0x100000001b3);
                }
            }
            let tag = AudioTag {
                commitment: shared.latency.presentation_admission(
                    shared.audio_evidence.link_generation.load(Ordering::Acquire)),
                frame: 240 + crate::lc3::DELAY_FRAMES,
                timing: CaptureTiming {
                    time_ns: seq * 10_000_000 + 5_000_000,
                    uncertainty_ns: 0,
                },
            };
            assert!(accepted_native.insert(seq));
            let short_expiries: Vec<_> = if active_stall && (CLUSTER_ARRIVAL_MS..2000).contains(&ms)
                && out.active_stall.expiry_extension.is_none() {
                rx.blocks.iter().filter(|b| b.expires >= now
                    && b.expires < b.first_received + FRAME_TIME * MAX_READY_SLOTS as u32)
                    .map(|b| (b.sequence, b.first_received)).collect()
            } else { Vec::new() };
            let arrival = rx.ingest_record(&packet, now, Some(tag), false, Some(capacity()));
            assert!(
                matches!(arrival, Arrival::Accepted { .. }),
                "{arrival:?} for capture {captured_ms} at {ms}"
            );
            if active_stall {
                out.active_stall.ready_peak = out.active_stall.ready_peak.max(rx.blocks.len());
                if let Some(b) = rx.blocks.iter().find(|b| short_expiries.contains(&(b.sequence, b.first_received))
                    && b.expires == b.first_received + FRAME_TIME * MAX_READY_SLOTS as u32) {
                    out.active_stall.expiry_extension = Some((ms, b.sequence));
                }
            }
            let branch = &mut out.retained_branch;
            if CLUSTER_CAPTURES_MS.contains(&captured_ms) {
                branch.arrivals.push((captured_ms, ms));
            }
            if rx.schedule.buffered_source {
                branch.entered_at_ms.get_or_insert(ms);
            }
            if rx.blocks.iter().any(|block| {
                block.expires.duration_since(block.first_received)
                    == FRAME_TIME * MAX_READY_SLOTS as u32
            }) {
                branch.long_expiry_at_ms.get_or_insert(ms);
            }
        }
        rx.drain_to_route(
            now,
            || (route, capacity()),
            |&token, frames, step| {
                p.reuse_recovery_for_hold(q.len() / CHANNELS, token, frames, step, 960)
            },
            |token, pcm, concealed, debt, tag, state| {
                if !matches!(schedule, Schedule::ShortClip) {
                    assert!(!concealed, "unexpected PLC at {ms}");
                }
                out.concealed += usize::from(concealed) * pcm.len() / CHANNELS;
                assert_eq!(debt, 0);
                assert_eq!(pcm.len(), FRAME_SAMPLES);
                let sequence = tag.map_or(u64::MAX, |tag| tag.timing.time_ns / 10_000_000);
                let first = q.write_cursor();
                assert_eq!(
                    shared.enqueue_decoded_playback(token, pcm, debt, state, |cursor, written| {
                        shared.latency.playback.store_decoded(
                            cursor,
                            written,
                            pcm.len(),
                            tag,
                            shared.latency.epoch.load(Ordering::Acquire),
                            token,
                        );
                    }),
                    pcm.len()
                );
                if sequence == 3 {
                    clip_pcm = Some(pcm.to_vec());
                }
                spans.push(Span {
                    first,
                    end: q.write_cursor(),
                    sequence,
                    intake_wait_us: 0,
                });
                if active_stall {
                    out.active_stall.pcm_peak = out.active_stall.pcm_peak.max(q.len() / CHANNELS);
                }
                out.published += pcm.len() / CHANNELS;
                if sequence != u64::MAX {
                    assert!(
                        published_native.insert(sequence),
                        "native source published twice"
                    );
                    let capture_ms = sequence * 10;
                    out.final_wait_us = (ms - capture_ms) * 1000;
                    let intake_ms =
                        if cluster_deliveries && CLUSTER_CAPTURES_MS.contains(&capture_ms) {
                            CLUSTER_ARRIVAL_MS
                        } else {
                            capture_ms
                        };
                    let intake_wait_us = (ms - intake_ms) * 1000;
                    spans.last_mut().unwrap().intake_wait_us = intake_wait_us;
                    out.retained_branch.final_intake_wait_us = intake_wait_us;
                }
                if state.buffered {
                    out.retained_branch
                        .first_buffered_publication_ms
                        .get_or_insert(ms);
                    out.retained_branch.last_buffered_publication_ms = Some(ms);
                }
                Some(token)
            },
        );
        if rx.feedback_due(now) {
            rx.feedback_for_route(now, route);
        }
        assert_eq!(
            rx.hold(),
            Duration::from_millis(36),
            "hold must not explain source-age changes"
        );
        let initial = ms == phase;
        let active = match schedule {
            Schedule::Blocked => ms >= resume && (ms - resume) % 4 == 0,
            Schedule::AfterSourceStall => {
                ms >= phase && (ms - phase) % 4 == 0 && (ms < 100 || ms >= 2000)
            }
            Schedule::Running | Schedule::ShortClip => ms >= phase && (ms - phase) % 4 == 0,
        };
        if (!active_stall && ms == resume) || (active_stall && ms == 2000 + phase) {
            out.resume_ready = rx.blocks.len();
            if active_stall {
                assert!(active);
                out.active_stall.resume = Some((ms, rx.blocks.len(), q.len() / CHANNELS));
            }
        }
        if active_stall {
            assert_eq!(p.recovery_epoch(), route);
            assert_eq!(p.device_generation(), device);
            if ms == 1000 {
                assert!(!opening_live && shared.playback_source_claimed.load(Ordering::Acquire));
                let before = q.read_cursor();
                assert!(!startup.maintain(&mut opening));
                assert_eq!(before, q.read_cursor());
                out.active_stall.maintenance_refused = true;
            }
        }
        if initial || active {
            let frames = if initial { 264 } else { 192 };
            if opening_live {
                let start = q.read_cursor();
                assert!(opening.prepare_callback(frames));
                let removed = start..q.read_cursor();
                out.prepare_discard += removed.end.wrapping_sub(removed.start) / CHANNELS;
                if removed.start != removed.end {
                    let first = spans
                        .iter()
                        .find(|s| s.first <= removed.start && removed.start < s.end)
                        .unwrap()
                        .sequence;
                    let last = spans
                        .iter()
                        .find(|s| s.first < removed.end && removed.end <= s.end)
                        .unwrap()
                        .sequence;
                    out.prepare_spans
                        .push((ms, removed.start, removed.end, first, last));
                }
            }
            let before = q.read_cursor();
            let mut samples = vec![0; frames * CHANNELS];
            let phase_before = p.playback_clock_for_test().0;
            // Same production reader as pull_playback_timed, retaining its
            // source mapping for the finite clip and active-stall native markers.
            let (result, source) = if matches!(schedule, Schedule::ShortClip) || active_stall {
                let entry = q.demand_callback_entry(frames);
                let (rendered, timing, observed) =
                    session.consume_timed_playback(&mut samples, p.recovery_epoch(), entry);
                assert!(observed);
                (timing, rendered.source)
            } else {
                (session.pull_playback_timed(&mut samples), None)
            };
            let after = q.read_cursor();
            out.consumed += after.wrapping_sub(before) / CHANNELS;
            assert_eq!(
                shared.dropped_playback.load(Ordering::Relaxed),
                0,
                "no active queue trimming"
            );
            if initial {
                assert_eq!(result.samples, 0);
                out.priming = frames;
            }
            if result.samples != 0 {
                out.first_source_ms.get_or_insert(ms);
                if let Some(span) = spans.iter().find(|s| s.first <= before && before < s.end) {
                    out.first_presented.get_or_insert(span.sequence);
                }
                if let Some((frame, tag)) = result.marker {
                    let retired_end = out
                        .discard_spans
                        .last()
                        .map_or(0, |s| s.2)
                        .max(out.prepare_spans.last().map_or(0, |s| s.2));
                    assert!(
                        tag.cursor >= retired_end,
                        "retired startup marker reached output"
                    );
                    let sequence = tag.timing.time_ns / 10_000_000;
                    let age_us =
                        ms * 1000 + frame as u64 * 1_000_000 / 48000 - tag.timing.time_ns / 1000;
                    if active_stall && (ms < 100 || ms >= 5500) {
                        let span = spans.iter().find(|s| s.first <= tag.cursor && tag.cursor < s.end)
                            .expect("mapped native marker must belong to a published span");
                        assert_eq!(span.sequence, sequence);
                        assert_eq!(tag.route_epoch, route);
                        assert_eq!(source.as_ref().unwrap().output_for(tag.cursor).unwrap().0, frame);
                        assert!(frame * CHANNELS + 1 < result.samples);
                        if ms < 100 {
                            out.active_stall.before_stall.get_or_insert((ms, sequence, frame));
                        } else {
                            out.active_stall.tail.push((sequence, span.intake_wait_us, age_us));
                        }
                    }
                    out.first_age_us.get_or_insert(age_us);
                    out.late_age_us = Some(age_us);
                    if sequence == 3 {
                        out.clip_marker_seen = true;
                        let pcm = clip_pcm.as_ref().unwrap();
                        if let Some(mapping) = source {
                            assert_eq!(mapping.output_for(tag.cursor).unwrap().0, frame);
                        }
                        let support_window = if matches!(schedule, Schedule::ShortClip) {
                            // A marker near the callback tail still owns native
                            // support on both sides; do not demand 24 later frames.
                            frame.saturating_sub(16)..(frame + 16).min(result.samples / CHANNELS)
                        } else {
                            frame..frame + 24
                        };
                        for f in support_window {
                            if f * CHANNELS + 1 < result.samples
                                && samples[f * CHANNELS] != 0
                                && samples[f * CHANNELS + 1] != 0
                            {
                                if matches!(schedule, Schedule::ShortClip) {
                                    let unit = u64::from(crate::ring::RESAMPLE_UNIT);
                                    let position = u64::from(phase_before)
                                        + f as u64 * u64::from(p.playback_clock_for_test().1);
                                    let left = before + (position / unit) as usize * CHANNELS;
                                    let right = left + CHANNELS;
                                    let native_span =
                                        spans.iter().find(|span| span.sequence == 3).unwrap();
                                    assert!(left >= native_span.first && right + CHANNELS <= native_span.end,
                                        "both actual interpolation operands must belong to native clip, not PLC");
                                    assert!(source.unwrap().output_for(left).is_some());
                                    let index = left - native_span.first;
                                    let weight = (position % unit) as i32;
                                    for channel in 0..CHANNELS {
                                        let a = i32::from(pcm[index + channel]);
                                        let b = i32::from(pcm[index + CHANNELS + channel]);
                                        let expected = (a + (b - a) * weight / unit as i32) as i16;
                                        assert_eq!(samples[f * CHANNELS + channel], expected);
                                    }
                                }
                                out.clip_backed_stereo_frames += 1;
                            }
                        }
                    }
                }
                for sample in &samples[..result.samples] {
                    out.output_hash =
                        (out.output_hash ^ *sample as u16 as u64).wrapping_mul(0x100000001b3);
                }
            }
            if result.samples == 0 && opening_live {
                assert!(startup.arm(&mut opening, result));
            }
            if result.samples != 0 {
                startup.retire();
                opening_live = false;
            }
        } else if opening_live && extra_maintenance {
            let start = q.read_cursor();
            if startup.maintain(&mut opening) {
                let removed = start..q.read_cursor();
                let count = removed.end.wrapping_sub(removed.start) / CHANNELS;
                out.startup_discard += count;
                if count != 0 {
                    let first = spans
                        .iter()
                        .find(|s| s.first <= removed.start && removed.start < s.end)
                        .unwrap()
                        .sequence;
                    let last = spans
                        .iter()
                        .find(|s| s.first < removed.end && removed.end <= s.end)
                        .unwrap()
                        .sequence;
                    out.discard_spans
                        .push((ms, removed.start, removed.end, first, last));
                }
            }
        }
        assert_eq!(
            out.published,
            out.consumed + out.prepare_discard + out.startup_discard + q.len() / CHANNELS,
            "PCM conservation at {ms}"
        );
        assert_eq!(p.recovery_frames(), 0);
    }
    assert_eq!(
        out.startup_discard as u64,
        session.audio_evidence().render_startup_discarded_frames
    );
    out.final_ready = rx.blocks.len();
    out.final_pcm = q.len() / CHANNELS;
    out.expired = rx.decode_evidence.direct_expiry_discarded_slots;
    out.reorder_retired = rx.decode_evidence.reorder_discarded_slots;
    let queued: BTreeSet<_> = rx.blocks.iter().map(|b| b.sequence).collect();
    assert!(published_native.is_disjoint(&queued));
    assert!(published_native.is_subset(&accepted_native));
    assert!(queued.is_subset(&accepted_native));
    out.retired_native = accepted_native
        .iter()
        .filter(|s| !published_native.contains(s) && !queued.contains(s))
        .copied()
        .collect();
    out.accepted_native = accepted_native.len();
    out.published_native = published_native.len();
    out.queued_native = queued.len();
    eprintln!(
        "startup counterfactual={extra_maintenance} phase={phase} schedule={schedule:?} {out:?}"
    );
    assert_eq!(
        out.accepted_native,
        out.published_native + out.queued_native + out.retired_native.len()
    );
    if !matches!(schedule, Schedule::ShortClip) {
        assert_eq!(
            out.retired_native.len() as u64,
            out.reorder_retired,
            "independent accepted-ordinal retirement accounting"
        );
    }

    out
}

fn check_blocked(phase: u64) {
    let old = run(false, phase, Schedule::Blocked);
    let proposed = run(true, phase, Schedule::Blocked);
    eprintln!("startup classification phase={phase} incumbent_late_age_us={:?} candidate_late_age_us={:?} sustained_high_branch_reproduced={} (false means initial-staging mechanism only)",old.late_age_us,proposed.late_age_us,old.late_age_us.is_some_and(|age|age>=200_000));
    assert_eq!((old.priming, proposed.priming), (264, 264));
    assert!(
        proposed.startup_discard > 0,
        "must witness explicit pre-audible retirement"
    );
    assert!(proposed.first_source_ms.unwrap() >= 1900 + phase);
    assert!(
        proposed.first_age_us.unwrap() < old.first_age_us.unwrap(),
        "source freshness must be measured"
    );
    assert!(
        proposed.resume_ready < old.resume_ready,
        "must prevent encoded accumulation, not just fresh PCM publication"
    );
    assert!(
        proposed.late_age_us.unwrap() <= 80_000,
        "actual late source age, not just PCM freshness"
    );
}

fn check_regular(phase: u64, schedule: Schedule) {
    let old = run(false, phase, schedule);
    let proposed = run(true, phase, schedule);
    if matches!(schedule, Schedule::AfterSourceStall) {
        assert!(old.first_source_ms.is_some_and(|ms| ms < 100));
        assert!(proposed.first_source_ms.is_some_and(|ms| ms < 100));
    }
    assert_eq!(proposed.startup_discard, 0);
    assert_eq!(
        (
            old.output_hash,
            old.consumed,
            old.first_presented,
            old.first_age_us
        ),
        (
            proposed.output_hash,
            proposed.consumed,
            proposed.first_presented,
            proposed.first_age_us
        )
    );
    assert!(
        proposed.first_source_ms.is_some(),
        "finite clip must remain audible"
    );
    if matches!(schedule, Schedule::ShortClip) {
        for arm in [&old, &proposed] {
            assert_eq!(
                arm.first_presented,
                Some(3),
                "must present the actual native clip"
            );
            assert!(arm.clip_marker_seen && arm.first_age_us.is_some());
            assert!(
                arm.clip_backed_stereo_frames >= 24,
                "must present a nonzero backed stereo interval"
            );
        }
    }
}

#[test]
fn startup_blocked_phase_zero() {
    check_blocked(0);
}
#[test]
fn startup_blocked_phase_three() {
    check_blocked(3);
}
#[test]
fn startup_running_phase_zero() {
    check_regular(0, Schedule::Running);
}
#[test]
fn startup_running_phase_three() {
    check_regular(3, Schedule::Running);
}
#[test]
fn startup_active_stall_phase_zero() {
    check_regular(0, Schedule::AfterSourceStall);
}
#[test]
fn startup_active_stall_phase_three() {
    check_regular(3, Schedule::AfterSourceStall);
}
#[test]
fn startup_short_clip_phase_zero() {
    check_regular(0, Schedule::ShortClip);
}
#[test]
fn startup_short_clip_phase_three() {
    check_regular(3, Schedule::ShortClip);
}

#[test]
fn clustered_originals_during_initial_output_stall_retain_high_source_age() {
    let control = run_with_delivery(false, 0, Schedule::Blocked, false);
    let cluster = run_with_delivery(false, 0, Schedule::Blocked, true);
    assert_eq!(
        control.retained_branch.arrivals,
        CLUSTER_CAPTURES_MS.map(|capture| (capture, capture)),
    );
    assert_eq!(
        cluster.retained_branch.arrivals,
        CLUSTER_CAPTURES_MS.map(|capture| (capture, CLUSTER_ARRIVAL_MS)),
    );
    assert_eq!(cluster.accepted_native, control.accepted_native);
    assert_eq!(cluster.concealed, 0);
    let branch = &cluster.retained_branch;
    assert_eq!(branch.entered_at_ms, Some(CLUSTER_ARRIVAL_MS));
    assert!(branch
        .long_expiry_at_ms
        .is_some_and(|at| (CLUSTER_ARRIVAL_MS..1900).contains(&at)));
    assert!(branch
        .first_buffered_publication_ms
        .is_some_and(|at| at >= 1900));
    assert!(branch
        .last_buffered_publication_ms
        .is_some_and(|at| at >= 5500));
    assert!(
        cluster.reorder_retired > cluster.expired,
        "must retire through the expanded ready bound"
    );
    assert_eq!(control.reorder_retired, control.expired);
    assert!(cluster.final_ready >= 20);
    assert!(branch.final_intake_wait_us >= 200_000);
    assert!(cluster.late_age_us.is_some_and(|age| age >= 200_000));
    assert!(control.late_age_us.is_some_and(|age| age < 200_000));
}

fn check_live_join_cluster(phase: u64) {
    let old = run_with_delivery(false, phase, Schedule::Blocked, true);
    let live = run_with_delivery(true, phase, Schedule::Blocked, true);
    eprintln!("startup production cluster phase={phase} first_age={:?}/{:?} late_age={:?}/{:?} retained_frames={}/{} intentional_pcm={}/{} encoded_retired={}/{}",old.first_age_us,live.first_age_us,old.late_age_us,live.late_age_us,old.final_ready*480+old.final_pcm,live.final_ready*480+live.final_pcm,old.prepare_discard+old.startup_discard,live.prepare_discard+live.startup_discard,old.reorder_retired,live.reorder_retired);
    assert_eq!(old.retained_branch.entered_at_ms, Some(CLUSTER_ARRIVAL_MS));
    assert!(old.retained_branch.long_expiry_at_ms.is_some());
    assert!(
        old.late_age_us.is_some_and(|age| age >= 200_000),
        "must reproduce incumbent persistent branch"
    );
    assert!(live.late_age_us.is_some_and(|age| age <= 80_000));
    assert!(live.final_ready * 480 + live.final_pcm < old.final_ready * 480 + old.final_pcm);
    assert_eq!(live.concealed, 0);
    assert!(live.startup_discard > old.startup_discard);
    assert!(live
        .discard_spans
        .iter()
        .all(|span| span.0 < live.first_source_ms.unwrap()));
}
#[test]
fn production_live_join_cluster_phase_zero() {
    check_live_join_cluster(0);
}
#[test]
fn production_live_join_cluster_phase_three() {
    check_live_join_cluster(3);
}

#[test]
fn delivery_cluster_after_native_playback_compares_tagged_tail_age() {
    let regular = run_with_delivery(true, 0, Schedule::AfterSourceStall, false);
    let clustered = run_with_delivery(true, 0, Schedule::AfterSourceStall, true);
    assert_eq!(regular.retained_branch.arrivals, CLUSTER_CAPTURES_MS.map(|ms| (ms, ms)));
    assert_eq!(clustered.retained_branch.arrivals, CLUSTER_CAPTURES_MS.map(|ms| (ms, CLUSTER_ARRIVAL_MS)));
    assert_eq!(regular.active_stall.input_hash, clustered.active_stall.input_hash);
    assert_eq!(regular.active_stall.before_stall, clustered.active_stall.before_stall);
    for arm in [&regular, &clustered] {
        let trace = &arm.active_stall;
        assert!(trace.before_stall.is_some_and(|(ms, _, _)| ms < 100));
        assert!(trace.maintenance_refused);
        assert_eq!(arm.startup_discard, 0);
        assert!(arm.prepare_spans.iter().all(|s| s.0 < arm.first_source_ms.unwrap()));
        assert_eq!(trace.resume.unwrap().0, 2000);
        assert!(trace.ready_peak <= MAX_READY_SLOTS && trace.pcm_peak <= OUTPUT_CEILING);
        assert_eq!(arm.accepted_native, 601);
        assert_eq!(arm.concealed, 0);
        assert!(arm.expired <= arm.reorder_retired);
    }
    // Compare the same capture ordinals, after at least 3.5 s of resumed output.
    let mut matched = Vec::new();
    for &(seq, wait, age) in &clustered.active_stall.tail {
        if let Some(&(_, regular_wait, regular_age)) = regular.active_stall.tail.iter().find(|x| x.0 == seq) {
            matched.push((seq, regular_wait, regular_age, wait, age));
        }
    }
    assert!(matched.last().zip(matched.first()).is_some_and(|(last, first)| last.0 >= first.0 + 10),
        "insufficient source-matched tail evidence");
    let branch = &clustered.retained_branch;
    let triggered = branch.entered_at_ms == Some(CLUSTER_ARRIVAL_MS)
        && clustered.active_stall.expiry_extension.is_some_and(|(ms, _)| ms >= CLUSTER_ARRIVAL_MS)
        && branch.last_buffered_publication_ms.is_some_and(|ms| ms >= 5500);
    let high = triggered && branch.final_intake_wait_us >= 200_000
        && matched.iter().all(|row| row.3 >= 200_000 && row.4 >= 200_000);
    let control_low = regular.retained_branch.final_intake_wait_us < 200_000
        && matched.iter().all(|row| row.1 < 200_000 && row.2 < 200_000);
    eprintln!("active-stall phase=0 sustained_cluster_only={} triggered={triggered} control_low={control_low} matched={matched:?}",
        high && control_low);
}
