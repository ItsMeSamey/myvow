use std::{
    cell::Cell,
    collections::VecDeque,
    rc::Rc,
    sync::{
        atomic::{
            AtomicU64,
            Ordering::{Acquire, Release},
        },
        Arc,
    },
};

use airbridge_core::{CaptureTiming, DeviceFrameTime, PlaybackTiming, Session, SAMPLE_RATE};
use libpulse_binding::{
    def::TimingInfo,
    operation::{Operation, State},
    stream::Stream,
};

use super::FRAME_BYTES;

const POLL_INTERVAL_NS: u64 = 50_000_000;
// The capture timestamp radius grows by the full distance past the last
// observed write index. Refresh it before projection alone can consume
// the end-to-end timing budget between successive capture marks.
const CAPTURE_POLL_INTERVAL_NS: u64 = 20_000_000;
const MAX_QUERY_NS: u64 = 24_000_000;
pub(super) const MAX_SNAPSHOT_AGE_NS: u64 = 100_000_000;
const MAX_PROJECTION_NS: i128 = 100_000_000;
const MAX_CAPTURE_AGE_NS: u64 = 250_000_000;
// The provider's output queue can legitimately retain an already submitted
// frame for hundreds of milliseconds. Bound the wait independently of the
// shorter capture and timestamp-projection limits.
const MAX_PLAYBACK_MARKER_AGE_NS: u64 = 500_000_000;
const MAX_PENDING_MARKERS: usize = 16;
const FRAME_NS_CEILING: u64 = 1_000_000_000u64.div_ceil(SAMPLE_RATE as u64);

pub(super) struct Presentation {
    playback: bool,
    signal_epoch: Arc<AtomicU64>,
    moved: Rc<Cell<bool>>,
    epoch: u64,
    pending_query: Option<TimingQuery>,
    last_query_ns: u64,
    next_query_ns: u64,
    latest: Option<Observation>,
    delivery: Option<CaptureDelivery>,
    markers: VecDeque<QueuedMarker>,
}

struct TimingQuery {
    operation: Operation<dyn FnMut(bool)>,
    response_ns: Rc<Cell<Option<u64>>>,
    start_ns: u64,
    epoch: u64,
}

impl TimingQuery {
    fn request(stream: &mut Stream, start_ns: u64, epoch: u64) -> Self {
        let response_ns = Rc::new(Cell::new(None));
        let completed_at = Rc::clone(&response_ns);
        // Use a notifier owned by the operation handle so it can be released on cancellation.
        let mut operation = stream.update_timing_info(None);
        operation.set_state_callback(Some(Box::new(move || {
            completed_at.set(Some(airbridge_core::monotonic_ns()));
        })));
        Self {
            operation,
            response_ns,
            start_ns,
            epoch,
        }
    }
}

impl Drop for TimingQuery {
    fn drop(&mut self) {
        self.operation.set_state_callback(None);
        if self.operation.get_state() == State::Running {
            self.operation.cancel();
        }
    }
}

struct QueuedMarker {
    write: PendingWrite,
    submitted_ns: u64,
}

#[derive(Clone, Copy)]
struct Observation {
    query_start_ns: u64,
    query_end_ns: u64,
    period_ns: u64,
    buffer_frames: Option<u32>,
    snapshot: TimingInfo,
    sink: Option<PlaybackSink>,
}

#[derive(Clone, Copy)]
pub(super) struct PlaybackSink {
    pub(super) index: u32,
    pub(super) family: &'static str,
}

impl PlaybackSink {
    fn new(index: u32, name: Option<&str>) -> Self {
        // Standard provider namespaces are a route hint. Custom sinks may use any name.
        // Keep only the fixed label, never a device name, address or descriptor.
        let family = match name.and_then(|name| name.split_once('.')) {
            Some(("bluez_output" | "bluez_sink", suffix)) if !suffix.is_empty() => "bluez",
            Some(("alsa_output", suffix)) if !suffix.is_empty() => "alsa",
            _ => "unknown",
        };
        Self { index, family }
    }
}

#[derive(Clone)]
pub(super) struct BufferStage {
    signal_epoch: Arc<AtomicU64>,
    epoch: u64,
    pub(super) measured_ns: u64,
    pub(super) frames: Option<u32>,
    pub(super) queued_frames: u64,
    pub(super) source_us: u64,
    pub(super) sink_us: u64,
    pub(super) sink: Option<PlaybackSink>,
}

impl BufferStage {
    pub(super) fn is_current(&self) -> bool {
        self.signal_epoch.load(Acquire) == self.epoch
    }
}

#[derive(Clone, Copy)]
pub(super) struct CaptureDelivery {
    pub(super) measured_ns: u64,
    pub(super) fragment_frames: usize,
    pub(super) min_us: u64,
    pub(super) max_us: u64,
    #[cfg(test)]
    pub(super) modeled_us: u64,
}

impl Observation {
    fn new(
        query_start_ns: u64,
        query_end_ns: u64,
        period_bytes: u32,
        buffer_bytes: u32,
        snapshot: TimingInfo,
    ) -> Option<Self> {
        let query_ns = query_end_ns.checked_sub(query_start_ns)?;
        if query_ns > MAX_QUERY_NS || !valid_indices(&snapshot) {
            return None;
        }
        // Allow one negotiated client period for cursor quantization. PA does not expose an
        // absolute hardware timestamp here, so this is a modelled uncertainty.
        let period_ns = u64::try_from(byte_duration_ns(i64::from(period_bytes))?).ok()?;
        if period_ns == 0 || i128::from(period_ns) > MAX_PROJECTION_NS {
            return None;
        }
        Some(Self {
            query_start_ns,
            query_end_ns,
            period_ns,
            buffer_frames: (buffer_bytes != 0 && buffer_bytes % FRAME_BYTES as u32 == 0)
                .then_some(buffer_bytes / FRAME_BYTES as u32),
            snapshot,
            sink: None,
        })
    }

    fn is_fresh_at(self, now_ns: u64) -> bool {
        now_ns
            .checked_sub(self.query_end_ns)
            .is_some_and(|age| age <= MAX_SNAPSHOT_AGE_NS)
    }

    fn playback_stamp(
        self,
        byte_index: i64,
        frame_offset: usize,
        write_start_ns: u64,
        submitted_ns: u64,
    ) -> Option<DeviceFrameTime> {
        let snapshot = self.snapshot;
        if snapshot.playing == 0
            || snapshot.since_underrun <= 0
            || submitted_ns < write_start_ns
            || submitted_ns > self.query_start_ns
        {
            return None;
        }
        let back_bytes = snapshot.read_index.checked_sub(byte_index)?;
        if back_bytes <= 0
            || back_bytes > snapshot.since_underrun
            || byte_index >= snapshot.write_index
        {
            return None;
        }
        // The server read position is still ahead of what the device has presented.
        let elapsed_ns = byte_duration_ns(back_bytes)? - i128::from(snapshot.sink_usec.0) * 1000;
        if elapsed_ns <= 0 || elapsed_ns > MAX_PROJECTION_NS {
            return None;
        }
        let (time_ns, uncertainty_ns) = self.timestamp(-elapsed_ns)?;
        // The sink can play a successful write before the writer next runs.
        // The query must follow completion, but the event may be inside the call.
        if time_ns.checked_add(uncertainty_ns)? > self.query_end_ns || time_ns < write_start_ns {
            return None;
        }
        Some(DeviceFrameTime {
            frame_offset,
            time_ns,
            before_ns: uncertainty_ns,
            after_ns: uncertainty_ns,
        })
    }

    fn capture_stamp(self, byte_index: i64, taken_ns: u64) -> Option<CaptureTiming> {
        let delta_ns = byte_duration_ns(byte_index.checked_sub(self.snapshot.write_index)?)?;
        if delta_ns.unsigned_abs() > MAX_PROJECTION_NS as u128 {
            return None;
        }
        // The source cursor leads the daemon's record write position. A monitor includes
        // its owning sink's latency with the opposite sign, as in pa_stream_get_time().
        let source_ns = (i128::from(self.snapshot.source_usec.0)
            - i128::from(self.snapshot.sink_usec.0))
            * 1000;
        let (time_ns, mut uncertainty_ns) = self.timestamp(delta_ns - source_ns)?;
        if time_ns > taken_ns || taken_ns - time_ns > MAX_CAPTURE_AGE_NS {
            return None;
        }
        // A newly delivered fragment can follow the recorded write position.
        uncertainty_ns = uncertainty_ns.checked_add(u64::try_from(delta_ns.max(0)).ok()?)?;
        Some(CaptureTiming {
            time_ns,
            uncertainty_ns,
        })
    }

    fn timestamp(self, delta_ns: i128) -> Option<(u64, u64)> {
        let half_query_ns = (self.query_end_ns - self.query_start_ns).div_ceil(2);
        let time_ns = i128::from(self.query_start_ns + half_query_ns) + delta_ns;
        let uncertainty_ns = half_query_ns + self.period_ns + FRAME_NS_CEILING + 1_000;
        Some((u64::try_from(time_ns).ok()?, uncertainty_ns))
    }
}

fn valid_indices(info: &TimingInfo) -> bool {
    valid_read_index(info)
        && info.write_index_corrupt == 0
        && info.write_index >= info.read_index
        && info.write_index % FRAME_BYTES as i64 == 0
}

fn valid_read_index(info: &TimingInfo) -> bool {
    info.read_index_corrupt == 0
        && info.read_index >= 0
        && info.read_index % FRAME_BYTES as i64 == 0
}

fn playback_marker_expired(submitted_ns: u64, observed_ns: u64) -> bool {
    observed_ns.saturating_sub(submitted_ns) > MAX_PLAYBACK_MARKER_AGE_NS
}

fn byte_duration_ns(bytes: i64) -> Option<i128> {
    let frame_bytes = FRAME_BYTES as i64;
    (bytes % frame_bytes == 0)
        .then(|| i128::from(bytes / frame_bytes) * 1_000_000_000 / i128::from(SAMPLE_RATE))
}

impl Presentation {
    pub(super) fn new(stream: &mut Stream, playback: bool) -> Self {
        let signal_epoch = Arc::new(AtomicU64::new(0));
        let invalidate = || {
            let signal_epoch = Arc::clone(&signal_epoch);
            Some(Box::new(move || {
                signal_epoch.fetch_add(1, Release);
            }) as Box<dyn FnMut()>)
        };
        let moved = Rc::new(Cell::new(false));
        stream.set_moved_callback(Some(Box::new({
            let moved = Rc::clone(&moved);
            let signal_epoch = Arc::clone(&signal_epoch);
            move || {
                moved.set(true);
                signal_epoch.fetch_add(1, Release);
            }
        })));
        stream.set_suspended_callback(invalidate());
        stream.set_buffer_attr_callback(invalidate());
        if playback {
            stream.set_underflow_callback(invalidate());
        } else {
            stream.set_overflow_callback(invalidate());
        }
        Self {
            playback,
            signal_epoch,
            moved,
            epoch: 0,
            pending_query: None,
            last_query_ns: 0,
            next_query_ns: 0,
            latest: None,
            delivery: None,
            markers: VecDeque::with_capacity(if playback { MAX_PENDING_MARKERS } else { 0 }),
        }
    }

    pub(super) fn detach(&mut self, stream: &mut Stream) {
        self.signal_epoch.fetch_add(1, Release);
        self.pending_query = None;
        stream.set_moved_callback(None);
        stream.set_suspended_callback(None);
        stream.set_buffer_attr_callback(None);
        if self.playback {
            stream.set_underflow_callback(None);
        } else {
            stream.set_overflow_callback(None);
        }
    }

    pub(super) fn poll(&mut self, stream: &mut Stream, session: &Session) {
        self.poll_scoped(stream, session, true);
    }

    pub(super) fn poll_scoped(
        &mut self,
        stream: &mut Stream,
        session: &Session,
        single_capture: bool,
    ) {
        let epoch = self.signal_epoch.load(Acquire);
        if self.observe_route(epoch) {
            // Pulse dispatches all stream callbacks on this worker. A move can
            // be followed by an underflow or attribute notification before poll.
            match (self.playback, self.moved.replace(false)) {
                (true, moved) => session.notify_output_presentation_change(moved),
                (false, _) if single_capture => session.reset_capture_timing(),
                (false, _) => {}
            }
        }
        let now_ns = airbridge_core::monotonic_ns();
        self.expire_observation(now_ns);
        if self
            .pending_query
            .as_ref()
            .is_some_and(|query| query.operation.get_state() != State::Running)
        {
            let query = self.pending_query.take().unwrap();
            let suspended = stream.is_suspended();
            let corked = stream.is_corked();
            let active = query.epoch == epoch
                && matches!(suspended, Ok(false))
                && matches!(corked, Ok(false));
            // Native Pulse invalidates timing data before each reply. Done also
            // covers a failed reply, which leaves no timing info for that reply.
            let reply = (active && query.operation.get_state() == State::Done)
                .then(|| {
                    query
                        .response_ns
                        .get()
                        .zip(stream.get_timing_info().copied())
                })
                .flatten();
            let observation = reply.and_then(|(response_ns, snapshot)| {
                let attributes = stream.get_buffer_attr()?;
                let period_bytes = if self.playback {
                    attributes.minreq
                } else {
                    attributes.fragsize
                };
                let buffer_bytes = if self.playback {
                    attributes.tlength
                } else {
                    attributes.fragsize
                };
                let mut observation = Observation::new(
                    query.start_ns,
                    response_ns,
                    period_bytes,
                    buffer_bytes,
                    snapshot,
                )?;
                if self.playback {
                    observation.sink = stream
                        .get_device_index()
                        .map(|index| PlaybackSink::new(index, stream.get_device_name().as_deref()));
                }
                Some(observation)
            });
            if !active {
                self.latest = None;
            }
            let paused = matches!(suspended, Ok(true)) || matches!(corked, Ok(true));
            if let Some(observation) = self.apply_observation(now_ns, observation, paused, || {
                session.notify_output_presentation_change(false);
            }) {
                self.flush_markers(observation, session, now_ns);
            }
        }
        if self.pending_query.is_none() && now_ns >= self.next_query_ns {
            // One request at a time. Its local monotonic interval covers the daemon observation
            // without using PA's wall clock or transport estimate.
            self.pending_query = Some(TimingQuery::request(stream, now_ns, epoch));
            self.last_query_ns = now_ns;
            self.next_query_ns = now_ns.saturating_add(self.poll_interval_ns(now_ns));
        }
    }

    // A cut with readable PCM may need a new native observation, even when
    // the first timing query on this recorder preceded its first samples.
    pub(super) fn request_capture_clock(&mut self, stream: &mut Stream) {
        let fragment_bytes = stream
            .get_buffer_attr()
            .map(|attributes| attributes.fragsize);
        self.schedule_capture_clock(fragment_bytes);
    }

    fn schedule_capture_clock(&mut self, fragment_bytes: Option<u32>) {
        if self.playback {
            return;
        }
        let period_ns = fragment_bytes
            .and_then(|bytes| byte_duration_ns(i64::from(bytes)))
            .filter(|period| *period > 0)
            .unwrap_or(5_000_000)
            .clamp(2_500_000, 10_000_000) as u64;
        // Anchor retries to the last request, even on repeated readable events.
        self.next_query_ns = self
            .next_query_ns
            .min(self.last_query_ns.saturating_add(period_ns));
    }

    fn poll_interval_ns(&self, now_ns: u64) -> u64 {
        if !self.playback && self.recent(now_ns).is_some() && self.recent_delivery(now_ns).is_some()
        {
            CAPTURE_POLL_INTERVAL_NS
        } else {
            POLL_INTERVAL_NS
        }
    }

    fn observe_route(&mut self, epoch: u64) -> bool {
        if self.epoch == epoch {
            return false;
        }
        self.clear_observation();
        self.epoch = epoch;
        true
    }

    fn clear_observation(&mut self) {
        self.latest = None;
        self.delivery = None;
        self.markers.clear();
    }

    fn expire_observation(&mut self, now_ns: u64) {
        // The raw anchor permits more samples to be measured. Its expiry does
        // not supersede the existing presentation reading's own deadline.
        self.latest = self.recent(now_ns);
    }

    fn apply_observation(
        &mut self,
        now_ns: u64,
        observation: Option<Observation>,
        paused: bool,
        invalidate_presentation: impl FnOnce(),
    ) -> Option<Observation> {
        let observation = observation.filter(|observation| observation.is_fresh_at(now_ns));
        let stopped = self.playback
            && observation.is_some_and(|observation| observation.snapshot.playing == 0);
        if paused || stopped {
            self.clear_observation();
            if self.playback {
                invalidate_presentation();
            }
            return None;
        }
        // A missed timing reply leaves the previous reading with its original expiry.
        // Only a fresh observation can produce a new witness.
        self.latest = observation.or(self.latest);
        observation
    }

    fn flush_markers(&mut self, observation: Observation, session: &Session, now_ns: u64) {
        for _ in 0..self.markers.len() {
            let marker = self.markers.pop_front().unwrap();
            if marker.write.epoch != self.signal_epoch.load(Acquire)
                || playback_marker_expired(marker.submitted_ns, now_ns)
            {
                continue;
            }
            let Some(frame_offset) = marker.write.timing.marker_frame() else {
                continue;
            };
            let stamp = observation.playback_stamp(
                marker.write.byte_index,
                frame_offset,
                marker.write.started_ns,
                marker.submitted_ns,
            );
            if let Some(stamp) = stamp {
                let _ = session.presentation_latency(marker.write.timing, stamp);
            } else {
                self.markers.push_back(marker);
            }
        }
    }

    fn recent(&self, now_ns: u64) -> Option<Observation> {
        self.latest.filter(|latest| {
            self.signal_epoch.load(Acquire) == self.epoch && latest.is_fresh_at(now_ns)
        })
    }

    pub(super) fn capture_epoch(&self) -> u64 {
        self.signal_epoch.load(Acquire)
    }

    pub(super) fn capture_read_index(stream: &mut Stream) -> Option<i64> {
        let current = stream.get_timing_info()?;
        valid_read_index(current).then_some(current.read_index)
    }

    pub(super) fn capture_fragment(&self, first_byte: i64) -> Option<CaptureFragment> {
        let now_ns = airbridge_core::monotonic_ns();
        Some(CaptureFragment {
            observation: self.recent(now_ns)?,
            first_byte,
            now_ns,
        })
    }

    pub(super) fn record_capture_delivery(
        &mut self,
        fragment: &CaptureFragment,
        stamp: CaptureTiming,
        fragment_frames: usize,
    ) {
        let elapsed = fragment.now_ns.saturating_sub(stamp.time_ns);
        self.delivery = Some(CaptureDelivery {
            measured_ns: fragment.now_ns,
            fragment_frames,
            min_us: elapsed.saturating_sub(stamp.uncertainty_ns) / 1_000,
            max_us: elapsed.saturating_add(stamp.uncertainty_ns).div_ceil(1_000),
            #[cfg(test)]
            modeled_us: elapsed / 1_000,
        });
    }

    pub(super) fn stage_diagnostics(
        &self,
        now_ns: u64,
    ) -> (Option<BufferStage>, Option<CaptureDelivery>) {
        let Some(observation) = self.recent(now_ns) else {
            return (None, None);
        };
        let snapshot = observation.snapshot;
        let buffer = BufferStage {
            signal_epoch: Arc::clone(&self.signal_epoch),
            epoch: self.epoch,
            measured_ns: observation.query_end_ns,
            frames: observation.buffer_frames,
            // These indices were checked together by Observation::new.
            queued_frames: (snapshot.write_index - snapshot.read_index) as u64 / FRAME_BYTES as u64,
            source_us: snapshot.source_usec.0,
            sink_us: snapshot.sink_usec.0,
            sink: observation.sink,
        };
        (Some(buffer), self.recent_delivery(now_ns))
    }

    fn recent_delivery(&self, now_ns: u64) -> Option<CaptureDelivery> {
        self.delivery.filter(|delivery| {
            now_ns
                .checked_sub(delivery.measured_ns)
                .is_some_and(|age| age <= MAX_SNAPSHOT_AGE_NS)
        })
    }

    pub(super) fn write_marker(
        &self,
        stream: &mut Stream,
        timing: PlaybackTiming,
        len: usize,
    ) -> Option<PendingWrite> {
        let offset_bytes = timing.marker_frame()?.checked_mul(FRAME_BYTES)?;
        if offset_bytes >= len {
            return None;
        }
        let byte_index = self.relative_write_index(stream.get_timing_info()?, offset_bytes)?;
        Some(PendingWrite {
            timing,
            byte_index,
            started_ns: airbridge_core::monotonic_ns(),
            epoch: self.epoch,
        })
    }

    fn relative_write_index(&self, current: &TimingInfo, offset_bytes: usize) -> Option<i64> {
        // Pulse updates write_index on every relative write, even between
        // timing replies. Only a later observation can certify presentation.
        if self.signal_epoch.load(Acquire) != self.epoch || !valid_indices(current) {
            return None;
        }
        current
            .write_index
            .checked_add(i64::try_from(offset_bytes).ok()?)
    }

    pub(super) fn submitted(&mut self, marker: PendingWrite) {
        if marker.epoch != self.signal_epoch.load(Acquire) {
            return;
        }
        if self.markers.len() == MAX_PENDING_MARKERS {
            self.markers.pop_front();
        }
        self.markers.push_back(QueuedMarker {
            write: marker,
            submitted_ns: airbridge_core::monotonic_ns(),
        });
    }
}

pub(super) struct CaptureFragment {
    observation: Observation,
    first_byte: i64,
    now_ns: u64,
}

impl CaptureFragment {
    pub(super) fn stamp(&self, offset_bytes: usize) -> Option<CaptureTiming> {
        let byte_index = self
            .first_byte
            .checked_add(i64::try_from(offset_bytes).ok()?)?;
        self.observation.capture_stamp(byte_index, self.now_ns)
    }
}

pub(super) struct PendingWrite {
    timing: PlaybackTiming,
    byte_index: i64,
    started_ns: u64,
    epoch: u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::{discover, MonitorActivity, Pulse, OPEN_TIMEOUT};
    use libpulse_binding::time::{MicroSeconds, UnixTs};
    use std::time::Instant;

    const MS: u64 = 1_000_000;
    const PERIOD_BYTES: u32 = (SAMPLE_RATE / 200) * FRAME_BYTES as u32;

    #[test]
    #[ignore = "requires an isolated PulseAudio or PipeWire Pulse server with a vow_test null sink"]
    fn retiring_capture_disarms_notifications_and_releases_timing_observers() {
        let monitor = discover()
            .unwrap()
            .captures
            .into_iter()
            .find(|device| device.is_default && device.name == "vow_test.monitor")
            .expect("run this only with the isolated vow_test sink as default");
        let mut pulse = Pulse::connect(&|| false).unwrap();

        // A route can close before the server finishes opening it, then reopen on the same client.
        let opening = pulse
            .open(
                &monitor,
                false,
                MonitorActivity::FollowOutput,
                None,
                &|| false,
            )
            .unwrap();
        assert_eq!(
            opening.stream.get_state(),
            libpulse_binding::stream::State::Creating
        );
        drop(opening);
        let mut capture = pulse
            .open(
                &monitor,
                false,
                MonitorActivity::FollowOutput,
                None,
                &|| false,
            )
            .unwrap();
        let deadline = Instant::now() + OPEN_TIMEOUT;
        while !pulse.ready(Some(&capture)).unwrap() {
            assert!(Instant::now() < deadline, "fixture monitor did not reopen");
            pulse.pump(2_000).unwrap();
        }

        let query = TimingQuery::request(&mut capture.stream, airbridge_core::monotonic_ns(), 0);
        assert_eq!(query.operation.get_state(), State::Running);
        let completion = Rc::downgrade(&query.response_ns);
        capture.presentation.pending_query = Some(query);
        assert_eq!(Arc::strong_count(&capture.presentation.signal_epoch), 5);

        capture.presentation.detach(&mut capture.stream);
        assert_eq!(Arc::strong_count(&capture.presentation.signal_epoch), 1);
        assert!(completion.upgrade().is_none());
        assert!(pulse.ready(Some(&capture)).unwrap());
        drop(capture);
        assert!(pulse.watch_device_removals(&|| false).is_ok());
    }

    fn bytes_at_ms(ms: i64) -> i64 {
        ms * i64::from(SAMPLE_RATE) / 1000 * FRAME_BYTES as i64
    }

    fn snapshot() -> TimingInfo {
        TimingInfo {
            timestamp: UnixTs::now(),
            synchronized_clocks: 0,
            sink_usec: MicroSeconds(12_000),
            source_usec: MicroSeconds(0),
            transport_usec: MicroSeconds(500_000),
            playing: 1,
            write_index_corrupt: 0,
            write_index: bytes_at_ms(115),
            read_index_corrupt: 0,
            read_index: bytes_at_ms(100),
            configured_sink_usec: MicroSeconds(0),
            configured_source_usec: MicroSeconds(0),
            since_underrun: bytes_at_ms(35),
        }
    }

    fn observed(info: TimingInfo) -> Observation {
        Observation::new(1000 * MS, 1002 * MS, PERIOD_BYTES, PERIOD_BYTES, info).unwrap()
    }

    fn playback_state() -> Presentation {
        Presentation {
            playback: true,
            signal_epoch: Arc::new(AtomicU64::new(0)),
            moved: Rc::new(Cell::new(false)),
            epoch: 0,
            pending_query: None,
            last_query_ns: 0,
            next_query_ns: 0,
            latest: Some(observed(snapshot())),
            delivery: None,
            markers: VecDeque::new(),
        }
    }

    fn pending_marker() -> QueuedMarker {
        QueuedMarker {
            write: PendingWrite {
                timing: PlaybackTiming::default(),
                byte_index: bytes_at_ms(75),
                started_ns: 989 * MS,
                epoch: 0,
            },
            submitted_ns: 990 * MS,
        }
    }

    #[test]
    fn valid_relative_write_positions_survive_a_gap_in_presentation_observations() {
        let mut state = playback_state();
        state.expire_observation(1120 * MS);
        assert!(state.latest.is_none());
        let mut current = snapshot();
        let offset = 17 * FRAME_BYTES;
        assert_eq!(
            state.relative_write_index(&current, offset),
            Some(current.write_index + offset as i64),
        );
        current.write_index_corrupt = 1;
        assert_eq!(state.relative_write_index(&current, offset), None);
        current.write_index_corrupt = 0;
        current.write_index = current.read_index - FRAME_BYTES as i64;
        assert_eq!(state.relative_write_index(&current, offset), None);
        state.signal_epoch.fetch_add(1, Release);
        assert_eq!(state.relative_write_index(&snapshot(), offset), None);
        state.submitted(pending_marker().write);
        assert!(state.markers.is_empty());
    }

    #[test]
    fn presentation_inside_a_successful_write_needs_a_later_device_observation() {
        let info = observed(snapshot());
        let marker = bytes_at_ms(75);
        let stamp = info.playback_stamp(marker, 3, 980 * MS, 998 * MS).unwrap();
        assert_eq!(stamp.time_ns, 988 * MS);
        assert!(stamp.time_ns - stamp.before_ns > 980 * MS);
        assert!(stamp.time_ns + stamp.after_ns < 998 * MS);
        assert!(info
            .playback_stamp(marker, 3, 980 * MS, 1001 * MS)
            .is_none());
        assert!(info.playback_stamp(marker, 3, 999 * MS, 998 * MS).is_none());
        // An underrun can advance the server past the unwritten location even
        // if the marker's projected time would be inside the write bracket.
        let mut underrun = snapshot();
        underrun.since_underrun = underrun.read_index - marker - FRAME_BYTES as i64;
        assert!(observed(underrun)
            .playback_stamp(marker, 3, 980 * MS, 998 * MS)
            .is_none());
    }

    #[test]
    fn maps_the_written_marker_to_the_sink_timeline() {
        let info = observed(snapshot());
        let stamp = info
            .playback_stamp(bytes_at_ms(75), 37, 955 * MS, 955 * MS)
            .unwrap();
        assert_eq!(stamp.frame_offset, 37);
        assert_eq!(stamp.time_ns, 988 * MS);
        assert_eq!(stamp.before_ns, 6 * MS + FRAME_NS_CEILING + 1000);
        assert_eq!(stamp.after_ns, stamp.before_ns);
        // A write can already have reached the PA queue while remaining in its sink buffer.
        assert!(info
            .playback_stamp(bytes_at_ms(90), 0, 955 * MS, 955 * MS)
            .is_none());
        assert!(info
            .playback_stamp(bytes_at_ms(75) + 1, 0, 955 * MS, 955 * MS)
            .is_none());
    }

    #[test]
    fn retains_playback_marker_until_a_slow_sink_has_presented_it() {
        let submitted = 1_000 * MS;
        let marker = bytes_at_ms(730);
        let mut info = snapshot();
        info.sink_usec = MicroSeconds(270_000);
        info.since_underrun = bytes_at_ms(350);
        info.read_index = bytes_at_ms(1_000);
        info.write_index = bytes_at_ms(1_005);
        let just_before =
            Observation::new(1_300 * MS, 1_302 * MS, PERIOD_BYTES, PERIOD_BYTES, info).unwrap();
        assert!(!playback_marker_expired(submitted, 1_302 * MS));
        assert!(just_before
            .playback_stamp(marker, 17, submitted, submitted)
            .is_none());

        info.read_index = bytes_at_ms(1_040);
        info.write_index = bytes_at_ms(1_045);
        let just_after =
            Observation::new(1_340 * MS, 1_342 * MS, PERIOD_BYTES, PERIOD_BYTES, info).unwrap();
        assert!(!playback_marker_expired(submitted, 1_342 * MS));
        let observed = just_after
            .playback_stamp(marker, 17, submitted, submitted)
            .unwrap();
        assert_eq!(observed.frame_offset, 17);
        assert_eq!(observed.time_ns, 1_301 * MS);
        assert!(!playback_marker_expired(submitted, 1_500 * MS));
        assert!(playback_marker_expired(submitted, 1_501 * MS));
    }

    #[test]
    fn playback_diagnostics_retire_the_bound_sink_with_its_delay() {
        let mut state = playback_state();
        let mut observation = observed(snapshot());
        observation.snapshot.sink_usec = MicroSeconds(188_979);
        for (index, name, family) in [
            (0, "bluez_sink.private_legacy.a2dp_sink", "bluez"),
            (17, "bluez_output.private_wireless.1", "bluez"),
            (18, "alsa_output.private_wired.analog-stereo", "alsa"),
            (19, "private.bluezone_output.custom", "unknown"),
        ] {
            observation.sink = Some(PlaybackSink::new(index, Some(name)));
            let now = observation.query_end_ns;
            state.apply_observation(now, Some(observation), false, || {});
            let (playback, _) = state.stage_diagnostics(now);
            let stages = crate::audio::StageDiagnostics {
                playback,
                ..Default::default()
            };
            let row = stages.clone().fresh(now).to_string();
            assert!(row.contains(&format!(
                "pulse_playback_sink_us=188979 pulse_playback_sink_index={index} pulse_playback_sink_family={family}"
            )));
            assert!(!row.contains("private"));
            let expired = stages.clone().fresh(now + MAX_SNAPSHOT_AGE_NS + 1);
            assert!(expired.playback.is_none());

            // A copied diagnostics sample from the previous route may still be waiting to print.
            let epoch = state.signal_epoch.fetch_add(1, Release) + 1;
            assert!(stages.fresh(now).playback.is_none());
            assert!(state.observe_route(epoch));
            assert!(state.stage_diagnostics(now).0.is_none());
        }
    }

    #[test]
    fn rejects_markers_across_pauses_underruns_and_noncausal_writes() {
        let mut info = snapshot();
        info.playing = 0;
        assert!(observed(info)
            .playback_stamp(bytes_at_ms(75), 0, 955 * MS, 955 * MS)
            .is_none());
        info.playing = 1;
        info.since_underrun = bytes_at_ms(20);
        assert!(observed(info)
            .playback_stamp(bytes_at_ms(75), 0, 955 * MS, 955 * MS)
            .is_none());
        info.since_underrun = bytes_at_ms(35);
        assert!(observed(info)
            .playback_stamp(bytes_at_ms(75), 0, 999 * MS, 999 * MS)
            .is_none());
        assert!(observed(info)
            .playback_stamp(bytes_at_ms(75), 0, 1001 * MS, 1001 * MS)
            .is_none());
    }

    #[test]
    fn bounds_capture_position_including_monitor_and_newer_fragment_data() {
        let mut info = snapshot();
        info.write_index = bytes_at_ms(100);
        info.read_index = bytes_at_ms(75);
        info.source_usec = MicroSeconds(9_000);
        info.sink_usec = MicroSeconds(3_000);
        let info = observed(info);
        let measured = info.capture_stamp(bytes_at_ms(75), 1002 * MS).unwrap();
        assert_eq!(measured.time_ns, 970 * MS);
        let projected = info.capture_stamp(bytes_at_ms(102), 1002 * MS).unwrap();
        assert_eq!(projected.time_ns, 997 * MS);
        assert_eq!(projected.uncertainty_ns, measured.uncertainty_ns + 2 * MS);
        assert!(info.capture_stamp(bytes_at_ms(120), 1002 * MS).is_none());
        assert!(info.capture_stamp(bytes_at_ms(100), 1251 * MS).is_none());
    }

    #[test]
    fn pending_capture_cut_refreshes_an_unusable_clock_after_one_period() {
        let mut state = playback_state();
        state.last_query_ns = 1000 * MS;
        state.next_query_ns = state.last_query_ns + POLL_INTERVAL_NS;
        state.schedule_capture_clock(Some(PERIOD_BYTES));
        assert_eq!(state.next_query_ns, 1050 * MS);
        state.playback = false;
        state.latest = None;
        for _ in 0..4 {
            state.schedule_capture_clock(Some(PERIOD_BYTES));
            assert_eq!(state.next_query_ns, 1005 * MS);
            assert!(state.latest.is_none());
        }
        for (bytes, interval) in [
            (None, 5 * MS),
            (Some(0), 5 * MS),
            (Some(u32::MAX), 5 * MS),
            (Some(FRAME_BYTES as u32), 2_500_000),
            (Some(PERIOD_BYTES * 10), 10 * MS),
        ] {
            state.last_query_ns = state.next_query_ns;
            state.next_query_ns = state.last_query_ns + POLL_INTERVAL_NS;
            state.schedule_capture_clock(bytes);
            assert_eq!(state.next_query_ns - state.last_query_ns, interval);
        }
        assert_eq!(
            state.poll_interval_ns(state.next_query_ns),
            POLL_INTERVAL_NS
        );
    }

    #[test]
    fn capture_mark_between_queries_keeps_room_for_receiver_timing() {
        // A 256-frame Pulse source with two milliseconds between query and reply.
        let period_bytes = 256 * FRAME_BYTES as u32;
        let mut info = snapshot();
        info.source_usec = MicroSeconds(0);
        info.sink_usec = MicroSeconds(0);
        info.read_index = info.write_index;
        let observation =
            Observation::new(1000 * MS, 1002 * MS, period_bytes, period_bytes, info).unwrap();
        let mut state = playback_state();
        state.latest = Some(observation);
        let fragment = CaptureFragment {
            observation,
            first_byte: info.write_index,
            now_ns: 1002 * MS,
        };
        state.record_capture_delivery(&fragment, fragment.stamp(0).unwrap(), 256);
        assert_eq!(state.poll_interval_ns(fragment.now_ns), POLL_INTERVAL_NS);
        state.playback = false;
        // Even if the next query is one worker tick late, this fragment gets a
        // timestamp. Its radius leaves at least half the 100 ms interval for
        // the network clock and receiver, independent of the capture mark phase.
        let next_reply = 1002 * MS + state.poll_interval_ns(fragment.now_ns) + 2 * MS;
        for delivered_ns in (1002 * MS..next_reply).step_by(100_000) {
            let first_frame_ns = delivered_ns - observation.period_ns;
            let delta_frames = (i128::from(first_frame_ns) - i128::from(1001 * MS))
                * i128::from(SAMPLE_RATE)
                / 1_000_000_000;
            let index =
                info.write_index + i64::try_from(delta_frames).unwrap() * FRAME_BYTES as i64;
            let stamp = observation.capture_stamp(index, delivered_ns).unwrap();
            assert!(stamp.time_ns.abs_diff(first_frame_ns) <= stamp.uncertainty_ns);
            assert!(stamp.uncertainty_ns < 25 * MS);
        }
        // Fresh queries alone cannot keep the faster cadence during a dry period.
        let dry = fragment.now_ns + MAX_SNAPSHOT_AGE_NS + 1;
        state.latest = Observation::new(dry - MS, dry, period_bytes, period_bytes, info);
        assert_eq!(state.poll_interval_ns(dry), POLL_INTERVAL_NS);
        state.apply_observation(fragment.now_ns, Some(observation), true, || {});
        assert_eq!(state.poll_interval_ns(fragment.now_ns), POLL_INTERVAL_NS);
    }

    #[test]
    fn rejects_corrupt_unbounded_and_nonmonotonic_snapshots() {
        let mut info = snapshot();
        assert!(Observation::new(1000 * MS, 1025 * MS, PERIOD_BYTES, PERIOD_BYTES, info).is_none());
        assert!(Observation::new(1000 * MS, 999 * MS, PERIOD_BYTES, PERIOD_BYTES, info).is_none());
        assert!(Observation::new(1000 * MS, 1002 * MS, u32::MAX, PERIOD_BYTES, info).is_none());
        info.read_index_corrupt = 1;
        assert!(Observation::new(1000 * MS, 1002 * MS, PERIOD_BYTES, PERIOD_BYTES, info).is_none());
        info.read_index_corrupt = 0;
        info.write_index_corrupt = 1;
        assert!(Observation::new(1000 * MS, 1002 * MS, PERIOD_BYTES, PERIOD_BYTES, info).is_none());
    }

    #[test]
    fn retires_observations_when_stale_or_after_a_route_change() {
        let mut state = playback_state();
        state.markers.push_back(pending_marker());
        state.delivery = Some(CaptureDelivery {
            measured_ns: 1003 * MS,
            fragment_frames: 124,
            min_us: 4_500,
            max_us: 21_200,
            modeled_us: 12_850,
        });
        assert!(state.recent(1008 * MS).is_some());
        let (buffer, delivery) = state.stage_diagnostics(1008 * MS);
        let buffer = buffer.unwrap();
        assert_eq!(buffer.frames, Some(240));
        assert!(buffer.is_current());
        assert_eq!(delivery.unwrap().fragment_frames, 124);
        assert!(state.recent(1110 * MS).is_none());
        assert!(matches!(state.stage_diagnostics(1110 * MS), (None, None)));
        assert!(!state.observe_route(0));
        state.signal_epoch.store(1, Release);
        assert!(!buffer.is_current());
        assert!(state.recent(1008 * MS).is_none());
        assert!(matches!(state.stage_diagnostics(1008 * MS), (None, None)));
        assert!(state.observe_route(1));
        assert!(state.delivery.is_none());
        assert!(state.markers.is_empty());
        assert!(state.recent(1008 * MS).is_none());
    }

    #[test]
    fn timing_gaps_preserve_the_confirmed_reading_and_its_original_expiry() {
        let mut state = playback_state();
        state.markers.push_back(pending_marker());
        let reading_deadline = 2_488 * MS;
        let published = Cell::new(Some(reading_deadline));
        let invalidate = || published.set(None);
        let mut stopped = snapshot();
        stopped.playing = 0;
        let late = Observation::new(1000 * MS, 1025 * MS, PERIOD_BYTES, PERIOD_BYTES, stopped);
        let corrupt = Observation::new(
            1000 * MS,
            1002 * MS,
            PERIOD_BYTES,
            PERIOD_BYTES,
            TimingInfo {
                read_index_corrupt: 1,
                ..stopped
            },
        );
        assert!(late.is_none() && corrupt.is_none());
        assert!(state
            .apply_observation(1001 * MS, Some(observed(stopped)), false, invalidate)
            .is_none());
        for observation in [None, late, corrupt] {
            assert!(state
                .apply_observation(1025 * MS, observation, false, invalidate)
                .is_none());
            assert!(state.recent(1025 * MS).is_some());
        }

        state.expire_observation(1110 * MS);
        assert!(state.latest.is_none());
        assert!(state
            .apply_observation(1110 * MS, Some(observed(stopped)), false, invalidate)
            .is_none());
        assert_eq!(state.markers.len(), 1);
        assert_eq!(published.get(), Some(reading_deadline));
    }

    #[test]
    fn a_confirmed_pause_or_underrun_retires_the_reading_and_pending_markers() {
        let stopped = observed(TimingInfo {
            playing: 0,
            ..snapshot()
        });
        for (paused, observation) in [(true, None), (false, Some(stopped))] {
            let mut state = playback_state();
            state.markers.push_back(pending_marker());
            let invalidated = Cell::new(false);
            assert!(state
                .apply_observation(1005 * MS, observation, paused, || invalidated.set(true))
                .is_none());
            assert!(invalidated.get());
            assert!(state.latest.is_none() && state.markers.is_empty());
        }
    }
}
