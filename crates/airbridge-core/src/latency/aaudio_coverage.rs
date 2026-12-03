// Test-only module nested inside airbridge_core::latency. The source materializer
// copies the Android worker and JNI field encoder without editing their bodies.
use super::*;
use std::cell::Cell;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicI32, Ordering};

#[path = "../../../airbridge-android/src/aaudio_timing.rs"]
mod hardware;
#[path = "../../../airbridge-android/src/aaudio_diagnostics.rs"]
mod diagnostics;
use diagnostics::{Event as TimingEvent, TimingDiagnosticCache, TimingDiagnostics};
use hardware::{
    confirmed_frames, DeviceTimestamp, MarkerSlot, OutputFrame, PresentationClock, Presented,
    TimestampAccess, TimestampPoll, MAX_QUEUED_MARKER_WAIT_NS,
};

#[allow(non_camel_case_types)]
type jlong = i64;
include!("worker.rs");
include!("jni_fields.rs");

const MS: u64 = 1_000_000;
const ROUTE: u64 = 4;
const BINDING: u64 = 1;

struct CallbackState {
    output_xruns: AtomicI32,
    output_markers: MarkerSlot<OutputMarker>,
    route_id: u64,
    state: StreamState,
}
#[derive(Default)]
struct StreamState {
    timing_diagnostics: TimingDiagnosticCache,
}

// Replace only the OS object and Session wall clock with deterministic sources.
// Measurement below owns the real qualification, snapshot and feedback state.
struct Session {
    measurement: Measurement,
    now: Cell<u64>,
}
impl Session {
    fn output_shortfall_scope(&self) -> Option<(u64, u64)> {
        Some((BINDING, ROUTE))
    }
    fn invalidate_presentation_latency(&self) {
        self.measurement.invalidate_at(|| self.now.get());
    }
    fn presentation_latency(&self, timing: PlaybackTiming, device: DeviceFrameTime) -> Option<LatencyBounds> {
        let (offset, tag) = timing.marker?;
        assert_eq!(offset, device.frame_offset);
        assert_eq!(timing.route_epoch, ROUTE);
        self.measurement.present(tag, device, self.now.get())
    }
}

fn scoped_clock() -> Measurement {
    let m = Measurement::default();
    m.bind_feedback_link(BINDING, 0, false);
    m.reset_playback_route(ROUTE);
    m
}

fn calibrate(m: &Measurement, now: u64) {
    let sent = now - 2 * MS;
    assert!(m.begin_exchange(0, sent));
    m.record_exchange([sent, sent + MS / 2, sent + MS / 2, sent + MS]);
}

fn callback_mark(callback: &CallbackState, frame_ms: u64, source_ms: u64) {
    let tag = LocatedTag {
        cursor: 0, epoch: 0, route_epoch: ROUTE,
        timing: CaptureTiming { time_ns: source_ms * MS, uncertainty_ns: MS },
    };
    callback.output_markers.put(OutputMarker {
        frame: frame_ms * 48, xruns: callback.output_xruns.load(Ordering::Acquire),
        frame_offset: 0, timing: PlaybackTiming {
            samples: 960, marker: Some((0, tag)), route_epoch: ROUTE, session: 7,
            ..Default::default()
        },
    });
}

#[test]
fn alternating_stable_timestamp_misses_publish_real_interior_frames() {
    assert!(include_str!("../../../airbridge-android/src/aaudio.rs").contains(include_str!("worker.rs")));
    assert!(include_str!("../../../airbridge-android/src/lib.rs").contains(include_str!("jni_fields.rs")));
    let local = Session { measurement: scoped_clock(), now: Cell::new(0) };
    let peer = scoped_clock();
    let callback = CallbackState {
        output_xruns: AtomicI32::new(-1), output_markers: MarkerSlot::new(),
        route_id: ROUTE, state: StreamState::default(),
    };
    let mut output = OutputTiming {
        access: TimestampAccess::new(), clock: PresentationClock::new(48_000),
        pending: VecDeque::new(), diagnostics: TimingDiagnostics::default(),
    };
    let poll = |output: &mut OutputTiming, at: u64, miss: bool| {
        let now = at * MS;
        local.now.set(now);
        let previous_xruns = output.clock.previous_xruns();
        let written = (at + 50) * 48;
        let stamp = output.access.poll(
            || 0,
            || if miss { DeviceTimestamp::Miss } else { DeviceTimestamp::Sample {
                frame: (at * 48) as i64, time_ns: now as i64,
            } },
            || confirmed_frames(written, written as i64, written),
            previous_xruns,
        ).unwrap();
        assert_eq!(matches!(stamp, TimestampPoll::Miss), miss);
        output.poll(&local, &callback, stamp, now);
    };
    let relay = |now| {
        let (offered, _) = local.measurement.feedback_timing(BINDING, ROUTE, || now);
        let mut bytes = [0; crate::feedback_wire::SAMPLE_BYTES];
        let payload = offered.encode([0; 4], &mut bytes);
        peer.record_feedback_timing(BINDING, Timing::decode(payload).expect("canonical receipt"), now);
        let receive = local.measurement.presentation_snapshot(|| ROUTE, || now, 7, 0);
        let send = peer.peer_presentation_snapshot(|| BINDING, || now, 8, 0);
        (latency_snapshot_fields(receive, LatencyDirection::Receive),
         latency_snapshot_fields(send, LatencyDirection::Send))
    };
    calibrate(&local.measurement, 950 * MS);
    calibrate(&peer, 950 * MS);
    poll(&mut output, 950, false);
    callback_mark(&callback, 965, 880);
    poll(&mut output, 975, false);
    let (first, mirror) = relay(975 * MS);
    assert_eq!(first.len(), 9, "uninterrupted hardware control");
    assert_eq!(mirror.len(), 9, "uninterrupted feedback control");
    assert_eq!((first[3], first[4]), (965_000_000, 880_000_000));
    assert_eq!(&first[3..5], &mirror[3..5]);
    poll(&mut output, 1_000, false);

    let mut tagged = 0;
    let mut live_receive = 0;
    let mut live_mirror = 0;
    let mut expired_receive_polls = 0;
    for turn in 0..48 {
        let start = 1_000 + 50 * turn;
        if turn % 4 == 0 {
            calibrate(&local.measurement, start * MS);
            calibrate(&peer, start * MS);
            callback_mark(&callback, start + 20, start + 20 - 85);
        }
        poll(&mut output, start + 25, true);
        poll(&mut output, start + 50, false);
        let (rx, tx) = relay((start + 50) * MS);
        expired_receive_polls += usize::from(rx.len() == 3);
        if turn % 4 != 0 { continue; }
        tagged += 1;
        let nominal = ((start + 20) * MS) as i64;
        let source = ((start + 20 - 85) * MS) as i64;
        for (sample, count) in [(&rx, &mut live_receive), (&tx, &mut live_mirror)] {
            if sample.len() != 9 || sample[3] != nominal || sample[4] != source { continue; }
            // A measured 50 ms hardware span can contain a 24 ms crossing.
            // Its exact phase is unobserved; both endpoint limits must fit.
            let earliest_latency = (start as i64 - 2) * MS as i64 - source;
            let latest_latency = (start as i64 + 52) * MS as i64 - source;
            assert!(sample[6] <= earliest_latency && sample[7] >= latest_latency,
                "published [{},{}] excludes hardware endpoints", sample[6], sample[7]);
            assert!(sample[7] - sample[6] <= 100 * MS as i64);
            assert!(sample[8] <= ((start + 1_500) * MS) as i64,
                "presentation deadline starts after the earliest supported crossing");
            *count += 1;
        }
    }
    eprintln!("tags={tagged} local_events={live_receive} peer_events={live_mirror} expired_receive_polls={expired_receive_polls}");
    assert_eq!((live_receive, live_mirror, expired_receive_polls), (tagged, tagged, 0));
}
