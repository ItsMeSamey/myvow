#[derive(Clone, Copy)]
struct OutputMarker {
    frame: u64,
    xruns: i32,
    frame_offset: usize,
    timing: PlaybackTiming,
}

// Marks are normally 200 ms apart. Allow the oldest to wait in a slow
// output alongside two newer marks and one just received by the supervisor.
const MAX_PENDING_OUTPUT_MARKERS: usize = 4;

struct OutputTiming {
    access: TimestampAccess,
    clock: PresentationClock,
    pending: VecDeque<(OutputMarker, u64)>,
    diagnostics: TimingDiagnostics,
}

impl OutputTiming {
    fn collect_marker(&mut self, callback: &CallbackState, now_ns: u64) {
        if let Some(marker) = callback.output_markers.take() {
            if self.pending.len() == MAX_PENDING_OUTPUT_MARKERS {
                self.pending.pop_front();
                self.diagnostics.record(TimingEvent::MarkerEvicted, now_ns);
            }
            self.pending.push_back((marker, now_ns));
        }
    }

    fn poll(
        &mut self,
        session: &Session,
        callback: &CallbackState,
        stamp: TimestampPoll,
        now_ns: u64,
    ) {
        self.diagnostics
            .scope(callback.route_id, session.output_shortfall_scope());
        self.diagnostics.record(
            match stamp {
                TimestampPoll::Confirmed(_) => TimingEvent::Confirmed,
                TimestampPoll::Miss | TimestampPoll::MissWithUnconfirmedWrite => TimingEvent::Miss,
                TimestampPoll::BufferInFlight => TimingEvent::InFlight,
                TimestampPoll::Unavailable | TimestampPoll::MissWithUnknownXruns => {
                    TimingEvent::Unavailable
                }
            },
            now_ns,
        );
        self.poll_observed(session, callback, stamp, now_ns);
        callback.state.timing_diagnostics.publish(self.diagnostics);
    }

    fn poll_observed(
        &mut self,
        session: &Session,
        callback: &CallbackState,
        stamp: TimestampPoll,
        now_ns: u64,
    ) {
        if matches!(stamp, TimestampPoll::Miss | TimestampPoll::MissWithUnconfirmedWrite | TimestampPoll::BufferInFlight) {
            // Neither early-return path can prove an expired marker on this poll.
            self.pending.retain(|(_, observed_ns)| {
                let keep = *observed_ns != 0
                    && now_ns
                        .checked_sub(*observed_ns)
                        .is_some_and(|age| age <= MAX_QUEUED_MARKER_WAIT_NS);
                if !keep {
                    self.diagnostics
                        .pruned_marker(*observed_ns, now_ns, MAX_QUEUED_MARKER_WAIT_NS);
                }
                keep
            });
        }
        let invalidate = match stamp {
            TimestampPoll::Confirmed(stamp) => {
                callback.output_xruns.store(stamp.xruns, Ordering::Release);
                self.clock.observe(Some(stamp), now_ns)
            }
            TimestampPoll::Unavailable => {
                callback.output_xruns.store(-1, Ordering::Release);
                self.clock.observe(None, now_ns)
            }
            TimestampPoll::Miss | TimestampPoll::MissWithUnconfirmedWrite => {
                if matches!(stamp, TimestampPoll::Miss) {
                    self.clock.confirmed_counter_miss();
                } else {
                    self.clock.miss();
                }
                // Keep queued frames until the device can identify their presentation.
                self.collect_marker(callback, now_ns);
                return;
            }
            TimestampPoll::MissWithUnknownXruns => {
                // A missing counter cannot qualify any queued frame. Keep
                // the last credible anchor solely to detect a discontinuity.
                callback.output_xruns.store(-1, Ordering::Release);
                self.clock.miss();
                self.pending.clear();
                let _ = callback.output_markers.take();
                return;
            }
            TimestampPoll::BufferInFlight => {
                if self.clock.expire_interpolation(now_ns) {
                    self.diagnostics
                        .record(TimingEvent::InterpolationExpired, now_ns);
                    self.pending.clear();
                    let _ = callback.output_markers.take();
                }
                return;
            }
        };
        if invalidate {
            self.diagnostics.record(
                if matches!(stamp, TimestampPoll::Unavailable) {
                    TimingEvent::UnavailableInvalidated
                } else {
                    TimingEvent::ConfirmedInvalidated
                },
                now_ns,
            );
            self.pending.clear();
            let _ = callback.output_markers.take();
            session.invalidate_presentation_latency();
        }
        self.collect_marker(callback, now_ns);
        self.pending.retain(|(marker, observed_ns)| {
            let frame = OutputFrame {
                frame: marker.frame,
                observed_ns: *observed_ns,
                xruns: marker.xruns,
            };
            match self.clock.presented_observed(frame, now_ns) {
                (Presented::Pending, _) => true,
                (Presented::Unavailable, expired) => {
                    self.diagnostics.record(
                        if expired {
                            TimingEvent::MarkerExpired
                        } else {
                            TimingEvent::DeviceUnavailable
                        },
                        now_ns,
                    );
                    false
                }
                (
                    Presented::At { time_ns, before_ns, after_ns },
                    _,
                ) => {
                    let qualified = session
                        .presentation_latency(
                            marker.timing,
                            DeviceFrameTime {
                                frame_offset: marker.frame_offset,
                                time_ns,
                                before_ns,
                                after_ns,
                            },
                        )
                        .is_some();
                    self.diagnostics.record(
                        if qualified {
                            TimingEvent::Qualified
                        } else {
                            TimingEvent::CoreUnresolved
                        },
                        now_ns,
                    );
                    false
                }
            }
        });
    }
}
