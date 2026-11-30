use super::*;
use libpulse_binding::context::introspect::{ServerInfo, SinkInfo};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Monitor {
    pub(super) source: u32,
    pub(super) sink: u32,
}

#[derive(Default)]
pub(in crate::audio) struct GainEvents {
    selected: Cell<Option<Monitor>>,
    revision: Cell<[u64; 2]>,
}

impl GainEvents {
    pub(in crate::audio) fn observe(&self, facility: Option<Facility>, index: u32) {
        let Some(selected) = self.selected.get() else {
            return;
        };
        let endpoint = match facility {
            Some(Facility::Source) if index == selected.source => 0,
            Some(Facility::Sink) if index == selected.sink => 1,
            _ => return,
        };
        let mut revision = self.revision.get();
        revision[endpoint] = revision[endpoint].wrapping_add(1);
        self.revision.set(revision);
    }
}

struct Provider {
    name: Rc<std::cell::OnceCell<String>>,
    cookie: Rc<Cell<Option<u32>>>,
    request: Option<Operation<dyn FnMut(&ServerInfo)>>,
    retry: Instant,
}

impl Provider {
    fn new(now: Instant) -> Self {
        Self {
            name: Rc::default(),
            cookie: Rc::default(),
            request: None,
            retry: now,
        }
    }
    fn poll(&mut self, pulse: &Pulse, now: Instant) -> Option<&str> {
        if self.name.get().is_none() && now >= self.retry {
            if let Some(mut old) = self.request.take() {
                if old.get_state() == OperationState::Running {
                    old.cancel();
                }
            }
            let name = self.name.clone();
            let cookie = Rc::clone(&self.cookie);
            self.request = Some(pulse.context.introspect().get_server_info(move |info| {
                cookie.set((info.cookie != 0).then_some(info.cookie));
                // A missing provider name uses the unknown-provider policy.
                let _ = name.set(info.server_name.as_deref().unwrap_or_default().to_owned());
            }));
            self.retry = now + OPEN_TIMEOUT;
        }
        if self.name.get().is_some() {
            self.request.take();
        }
        self.name.get().map(String::as_str)
    }
}
impl Drop for Provider {
    fn drop(&mut self) {
        if let Some(request) = &mut self.request {
            if request.get_state() == OperationState::Running {
                request.cancel();
            }
        }
    }
}

#[derive(Clone, Copy)]
struct EndpointLevel {
    gain: [f64; CHANNELS],
    permits_buffered_capture: bool,
}

impl EndpointLevel {
    fn new(
        gain: [f64; CHANNELS],
        muted: bool,
        volumes: &[libpulse_binding::volume::Volume],
    ) -> Self {
        Self {
            gain,
            permits_buffered_capture: !muted
                && !volumes.is_empty()
                && volumes
                    .iter()
                    .all(|volume| volume.is_valid() && volume.0 != 0),
        }
    }
}

struct LevelsQuery {
    source: Operation<dyn FnMut(ListResult<&SourceInfo>)>,
    sink: Operation<dyn FnMut(ListResult<&SinkInfo>)>,
    source_level: Rc<Cell<Option<EndpointLevel>>>,
    sink_level: Rc<Cell<Option<EndpointLevel>>>,
    identity: Rc<Cell<Option<NativeObject>>>,
    revision: [u64; 2],
    expires: Instant,
}
impl LevelsQuery {
    fn start(pulse: &Pulse, provider: &str, m: Monitor, revision: [u64; 2], now: Instant) -> Self {
        let sink_level = Rc::new(Cell::new(None));
        let identity = Rc::new(Cell::new(None));
        let native = Rc::clone(&identity);
        let source_level = Rc::new(Cell::new(None));
        let gain = Rc::clone(&sink_level);
        let name: Rc<str> = Rc::from(provider);
        let server = Rc::clone(&name);
        let api = pulse.context.introspect();
        let sink = api.get_sink_info_by_index(m.sink, move |result| match result {
            ListResult::Item(info) if info.index == m.sink && info.monitor_source == m.source => {
                native.set(native_object(&info.proplist));
                gain.set(Some(EndpointLevel::new(
                    master_gain::for_sink(&server, info),
                    info.mute,
                    info.volume.get(),
                )));
            }
            ListResult::End => {}
            _ => gain.set(None),
        });
        let gain = Rc::clone(&source_level);
        let source = api.get_source_info_by_index(m.source, move |result| match result {
            ListResult::Item(info)
                if info.index == m.source && info.monitor_of_sink == Some(m.sink) =>
            {
                gain.set(Some(EndpointLevel::new(
                    master_gain::for_monitor(&name, info),
                    info.mute,
                    info.volume.get(),
                )));
            }
            ListResult::End => {}
            _ => gain.set(None),
        });
        Self {
            source,
            sink,
            source_level,
            sink_level,
            identity,
            revision,
            expires: now + OPEN_TIMEOUT,
        }
    }
    fn running(&self) -> bool {
        self.source.get_state() == OperationState::Running
            || self.sink.get_state() == OperationState::Running
    }
    fn failed_endpoint(&self) -> bool {
        (self.source.get_state() != OperationState::Running && self.source_level.get().is_none())
            || (self.sink.get_state() != OperationState::Running && self.sink_level.get().is_none())
    }
    fn observed_mute(&self) -> [bool; CHANNELS] {
        let source = self.source_level.get();
        let sink = self.sink_level.get();
        std::array::from_fn(|ch| {
            source.is_some_and(|g| g.gain[ch] == 0.0) || sink.is_some_and(|g| g.gain[ch] == 0.0)
        })
    }
    fn observed_blocked_endpoint(&self) -> bool {
        [self.source_level.get(), self.sink_level.get()]
            .into_iter()
            .flatten()
            .any(|level| !level.permits_buffered_capture)
    }
    fn gain(&self) -> Option<[f64; CHANNELS]> {
        if self.source.get_state() != OperationState::Done
            || self.sink.get_state() != OperationState::Done
        {
            return None;
        }
        let source = self.source_level.get()?;
        let sink = self.sink_level.get()?;
        Some(std::array::from_fn(|i| sink.gain[i] * source.gain[i]))
    }
}
impl Drop for LevelsQuery {
    fn drop(&mut self) {
        if self.source.get_state() == OperationState::Running {
            self.source.cancel();
        }
        if self.sink.get_state() == OperationState::Running {
            self.sink.cancel();
        }
    }
}

pub(super) struct Levels {
    events: Rc<GainEvents>,
    provider: Provider,
    node: Option<NativeObject>,
    query: Option<LevelsQuery>,
    last: Option<([u64; 2], [f64; CHANNELS])>,
    buffered_capture_permitted: bool,
    muted_since_confirmation: [bool; CHANNELS],
    fresh_recording: bool,
    refresh: Instant,
}
impl Default for Levels {
    fn default() -> Self {
        let now = Instant::now();
        Self {
            events: Rc::default(),
            provider: Provider::new(now),
            node: None,
            query: None,
            last: None,
            buffered_capture_permitted: false,
            muted_since_confirmation: [false; CHANNELS],
            fresh_recording: false,
            refresh: now,
        }
    }
}
impl Levels {
    pub(super) fn native_sink(&self, selected: Monitor) -> Option<NativeObject> {
        (self.events.selected.get() == Some(selected))
            .then_some(self.node)
            .flatten()
    }

    pub(super) fn pipewire_cookie(&self) -> Option<u32> {
        self.provider
            .name
            .get()
            .filter(|name| master_gain::is_pipewire(name))?;
        self.provider.cookie.get()
    }

    pub(super) fn provider_known(&self) -> bool {
        self.provider.name.get().is_some()
    }

    pub(super) fn check_program_routes(&self) -> bool {
        self.provider
            .name
            .get()
            .is_some_and(|name| !name.eq_ignore_ascii_case("pulseaudio"))
    }

    pub(super) fn permits_buffered_capture(&self) -> bool {
        self.buffered_capture_permitted
            && !self
                .query
                .as_ref()
                .is_some_and(LevelsQuery::observed_blocked_endpoint)
    }

    // The worker may wait briefly on a fresh endpoint reply while an earlier
    // interval already sealed at verified gain drains from the sender FIFO.
    pub(super) fn permits_pending_gain(&self) -> bool {
        self.last.is_some()
            && self.permits_buffered_capture()
            && !self.muted_since_confirmation.contains(&true)
            && !self.fresh_recording
            && self.query.as_ref().is_none_or(|q| {
                !q.failed_endpoint() && !q.observed_mute().contains(&true)
            })
    }

    #[cfg(test)]
    pub(super) fn confirmed_unity() -> Self {
        let mut levels = Self::default();
        levels.last = Some((levels.revision(), [1.0; CHANNELS]));
        levels.buffered_capture_permitted = true;
        levels
    }

    pub(super) fn verified_buffered_capture(&self) -> bool {
        self.last
            .is_some_and(|(revision, _)| revision == self.revision())
            && self.permits_buffered_capture()
    }

    pub(super) fn revision(&self) -> [u64; 2] {
        self.events.revision.get()
    }

    pub(super) fn take_fresh_recording(&mut self) -> bool {
        std::mem::take(&mut self.fresh_recording)
    }
    pub(super) fn take_observed_mute(&mut self) -> [bool; CHANNELS] {
        std::mem::take(&mut self.muted_since_confirmation)
    }

    fn complete(
        &mut self,
        queried: [u64; 2],
        gain: Option<[f64; CHANNELS]>,
        muted: [bool; CHANNELS],
        now: Instant,
    ) {
        let revision = self.events.revision.get();
        if gain.is_none() {
            // Unknown history, even if an event superseded this failed request.
            self.muted_since_confirmation = [true; CHANNELS];
            self.fresh_recording = true;
        }
        if queried != revision {
            self.fresh_recording |= muted == [true; CHANNELS];
            // A later event supersedes these settings. Preserve any mute we
            // observed so queued PCM cannot become audible after recovery.
            for (history, observed) in self.muted_since_confirmation.iter_mut().zip(muted) {
                *history |= observed;
            }
            self.refresh = now;
        } else if let Some(gain) = gain {
            if self.last.is_some_and(|(old_revision, _)| {
                revision
                    .iter()
                    .zip(old_revision)
                    .any(|(end, start)| end.wrapping_sub(start) > 1)
            }) {
                // Several changes on one endpoint can hide mute then unmute,
                // whether the final volume is unchanged or newly positive.
                self.muted_since_confirmation = [true; CHANNELS];
            }
            self.last = Some((revision, gain));
            self.refresh = now + REFRESH;
        } else {
            // The server could not verify this route. Do not release the native
            // backlog accumulated while its gain was unknown.
            self.last = None;
            self.refresh = now + ENDPOINT_RETRY;
        }
    }

    pub(super) fn poll(
        &mut self,
        pulse: &Pulse,
        selected: Option<Monitor>,
        now: Instant,
    ) -> Option<[f64; CHANNELS]> {
        if self.events.selected.replace(selected) != selected {
            *pulse.gain_events.borrow_mut() = Rc::downgrade(&self.events);
            self.last = None;
            self.node = None;
            self.buffered_capture_permitted = false;
            self.muted_since_confirmation = [false; CHANNELS];
            self.fresh_recording = false;
            self.query = None;
            self.refresh = now;
        }
        // Request provider identity alongside the first program inventory.
        self.provider.poll(pulse, now)?;
        let selected = selected?;
        let revision = self.events.revision.get();
        if self
            .query
            .as_ref()
            .is_some_and(|q| !q.running() || q.failed_endpoint() || now >= q.expires)
        {
            let q = self.query.take().unwrap();
            self.node = q.identity.get();
            let gain = q.gain();
            if q.observed_blocked_endpoint() || gain.is_none() {
                self.buffered_capture_permitted = false;
            } else if q.revision == revision {
                // Native Pulse applies source controls at recording time. A
                // parked FIFO can still contain PCM from before a mute.
                self.buffered_capture_permitted = true;
            }
            self.complete(q.revision, gain, q.observed_mute(), now);
        }
        let current = self.last.filter(|(seen, _)| *seen == revision);
        let needs_event_refresh = self.last.is_some() && current.is_none();
        if self.query.is_none() && (needs_event_refresh || now >= self.refresh) {
            let provider = self.provider.name.get()?;
            self.query = Some(LevelsQuery::start(pulse, provider, selected, revision, now));
        }
        current.and_then(|(_, gain)| {
            // A partial answer reporting mute already supersedes a positive cache.
            let partial_mute = self.query.as_ref().is_some_and(|q| {
                q.observed_mute()
                    .iter()
                    .zip(gain)
                    .any(|(muted, old)| *muted && old > 0.0)
            });
            (!partial_mute).then_some(gain)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pending_gain_reply_retains_sealed_pcm_only_with_uninterrupted_endpoint_evidence() {
        let mut levels = Levels::confirmed_unity();
        assert!(levels.permits_pending_gain());
        levels.buffered_capture_permitted = false;
        assert!(!levels.permits_pending_gain());
        levels.buffered_capture_permitted = true;
        levels.muted_since_confirmation = [true, false];
        assert!(!levels.permits_pending_gain());
        levels.muted_since_confirmation = [false; CHANNELS];
        levels.fresh_recording = true;
        assert!(!levels.permits_pending_gain());
        levels.fresh_recording = false;
        levels.last = None;
        assert!(!levels.permits_pending_gain());
    }

    #[test]
    fn native_endpoint_controls_can_forbid_a_buffer_even_at_unity_processing_gain() {
        use libpulse_binding::volume::Volume;
        let level = |muted, volumes: &[Volume]| EndpointLevel::new([1.0; 2], muted, volumes);
        for endpoint in [
            level(true, &[Volume::NORMAL; 2]),
            level(false, &[Volume::MUTED, Volume::NORMAL]),
            level(false, &[Volume::INVALID]),
            level(false, &[]),
        ] {
            assert_eq!(endpoint.gain, [1.0; 2]);
            assert!(!endpoint.permits_buffered_capture);
        }
        assert!(level(false, &[Volume::NORMAL; 2]).permits_buffered_capture);
    }

    #[test]
    fn rapid_mute_unmute_cannot_release_pending_audio_at_the_old_gain() {
        let mut levels = Levels::default();
        let now = Instant::now();
        let gain = Some([1.0, 1.0]);
        levels.complete([0, 0], gain, [false; 2], now);
        levels.events.revision.set([0, 2]);
        levels.complete([0, 2], gain, [false; 2], now);
        assert_eq!(levels.take_observed_mute(), [true, true]);
        levels.events.revision.set([1, 3]);
        levels.complete([1, 3], gain, [false; 2], now);
        assert_eq!(levels.take_observed_mute(), [false; 2]);
        levels.events.revision.set([1, 5]);
        levels.complete([1, 5], Some([0.8; 2]), [false; 2], now);
        assert_eq!(levels.take_observed_mute(), [true; 2]);
    }

    #[test]
    fn a_superseded_mute_or_a_failed_refresh_cannot_expose_old_audio_on_recovery() {
        let now = Instant::now();
        let mut levels = Levels::default();
        levels.complete([0, 0], Some([0.5, 0.5]), [false; 2], now);
        levels.events.revision.set([0, 1]);
        levels.complete([0, 0], Some([0.0, 0.3]), [true, false], now);
        assert_eq!(levels.last, Some(([0, 0], [0.5, 0.5])));
        levels.complete([0, 1], Some([0.5, 0.5]), [false; 2], now);
        assert_eq!(levels.last, Some(([0, 1], [0.5, 0.5])));
        assert_eq!(levels.take_observed_mute(), [true, false]);
        levels.complete([0, 0], None, [false; 2], now);
        assert_eq!(levels.take_observed_mute(), [true; 2]);
        levels.complete([0, 1], None, [false; 2], now);
        assert!(levels.last.is_none());
        assert_eq!(levels.refresh, now + ENDPOINT_RETRY);
        assert_eq!(levels.take_observed_mute(), [true; 2]);
    }

    #[test]
    fn only_the_selected_monitor_and_its_output_invalidate_gain() {
        let events = GainEvents::default();
        events.observe(Some(Facility::Sink), 42);
        events.selected.set(Some(Monitor {
            source: 41,
            sink: 42,
        }));
        for (facility, index) in [
            (Facility::Sink, 41),
            (Facility::Source, 42),
            (Facility::SinkInput, 42),
        ] {
            events.observe(Some(facility), index);
        }
        assert_eq!(events.revision.get(), [0, 0]);
        events.observe(Some(Facility::Sink), 42);
        events.observe(Some(Facility::Source), 41);
        assert_eq!(events.revision.get(), [1, 1]);
    }
}
