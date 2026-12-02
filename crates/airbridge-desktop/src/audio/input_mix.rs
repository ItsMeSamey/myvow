mod cut;
mod dormant;
mod graph;
mod graph_state;
mod interval;
mod levels;
mod master_gain;
mod membership;
mod pcm;
#[cfg(test)]
mod settlement_tests;
#[cfg(test)]
mod route_interval_tests;
mod shadow_gate;
mod unmute;
use super::*;
use cut::{Cut, RecordingGuard};
use dormant::DormantRecorders;
use graph::{GraphMode, GraphWatch};
use graph_state::NativeObject;
use interval::{ObservedProgram, ProgramInterval};
pub(super) use levels::GainEvents;
use levels::{Levels, Monitor};
use libpulse_binding::context::introspect::{SinkInputInfo, SourceInfo};
use membership::Membership;
use std::collections::{BTreeMap, BTreeSet};
use unmute::UnmuteFrontier;

const REFRESH: Duration = Duration::from_secs(2);
// Hold at most two encoder frames while checking an output-volume event.
const LEVEL_WAIT: Duration = Duration::from_millis(20);
// Limit pending native creations, without limiting the number of playing programs.
const MAX_OPENING: usize = 8;
// One shared membership request covers every application's native fragment.
const PROGRAM_FRAGMENT: Duration =
    Duration::from_micros((TARGET_PACKETS * PACKET_FRAMES) as u64 * 1_000_000 / SAMPLE_RATE as u64);

fn native_object(properties: &libpulse_binding::proplist::Proplist) -> Option<NativeObject> {
    let id = properties.get_str("object.id")?.parse().ok()?;
    let serial = properties.get_str("object.serial")?.parse().ok()?;
    (id != u32::MAX && serial != u64::MAX && serial != 0).then_some(NativeObject { id, serial })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Program {
    eligible: bool,
    input: u32,
    sink: u32,
    native: Option<NativeObject>,
    channels: u8,
}

impl Program {
    fn recognizes_fanout_monitor(
        &self,
        reported: u32,
        selected: Monitor,
        covered: impl FnOnce(NativeObject, u8, u32) -> bool,
    ) -> bool {
        // PipeWire-Pulse uses the sink index for its monitor. A direct
        // program recorder can report the first sink in a native fanout.
        self.eligible
            && reported == self.sink
            && reported != u32::MAX
            && reported != selected.sink
            && selected.source == selected.sink
            && self.native.is_some_and(|node| covered(node, self.channels, reported))
    }
}

fn matches_direct_recording(
    monitored: Option<u32>,
    program: u32,
    reported: Option<u32>,
    selected: u32,
    is_fanout_monitor: impl FnOnce(u32) -> bool,
) -> bool {
    monitored == Some(program)
        && reported.is_some_and(|index| index == selected || is_fanout_monitor(index))
}

#[derive(Default)]
struct Inventory {
    source: Option<Monitor>,
    programs: BTreeMap<u32, ObservedProgram>,
    failed: bool,
}
impl Inventory {
    fn eligible_programs(&self) -> impl Iterator<Item = &Program> {
        self.programs.values().map(|input| &input.program).filter(|program| program.eligible)
    }
}
struct Query {
    started: Instant,
    source: Operation<dyn FnMut(ListResult<&SourceInfo>)>,
    programs: Operation<dyn FnMut(ListResult<&SinkInputInfo>)>,
    results: Rc<RefCell<Inventory>>,
    expires: Instant,
    changed_after_start: BTreeSet<u32>,
}
impl Query {
    fn start(pulse: &Pulse, monitor: &str, now: Instant) -> Option<Self> {
        let own_client = pulse.context.get_index()?;
        let results = Rc::new(RefCell::new(Inventory::default()));
        let observed = Rc::clone(&results);
        let source = pulse
            .context
            .introspect()
            .get_source_info_by_name(monitor, move |item| {
                let mut inventory = observed.borrow_mut();
                match item {
                    ListResult::Item(info) => {
                        inventory.source = info.monitor_of_sink.map(|sink| Monitor {
                            source: info.index,
                            sink,
                        })
                    }
                    ListResult::Error => inventory.failed = true,
                    ListResult::End => {}
                }
            });
        let observed = Rc::clone(&results);
        let programs = pulse
            .context
            .introspect()
            .get_sink_input_info_list(move |item| {
                let mut inventory = observed.borrow_mut();
                match item {
                    ListResult::Item(info) => {
                        let capturable = membership::capturable(info, own_client);
                        let program = Program {
                            eligible: capturable && !info.corked,
                            input: info.index,
                            sink: info.sink,
                            native: native_object(&info.proplist),
                            channels: info.sample_spec.channels,
                        };
                        inventory.programs.insert(info.index, ObservedProgram {
                            client: info.client,
                            uncorked: !info.corked,
                            program,
                            corked: capturable && info.corked,
                        });
                    }
                    ListResult::Error => inventory.failed = true,
                    _ => {}
                }
            });
        Some(Self {
            started: now,
            source,
            programs,
            results,
            expires: now + OPEN_TIMEOUT,
            changed_after_start: BTreeSet::new(),
        })
    }
    fn running(&self) -> bool {
        self.source.get_state() == OperationState::Running
            || self.programs.get_state() == OperationState::Running
    }
}
impl Drop for Query {
    fn drop(&mut self) {
        if self.source.get_state() == OperationState::Running {
            self.source.cancel();
        }
        if self.programs.get_state() == OperationState::Running {
            self.programs.cancel();
        }
    }
}
// PipeWire-Pulse holds a client's recorded data while other messages are
// pending on that client. Give each program its own socket so playback writes,
// inventory requests and other programs cannot starve this recording.
struct Tap {
    sound: Option<SoundStream>,
    client: Context,
    unmute: UnmuteFrontier,
    restoring: bool,
    expires: Instant,
    received_pcm: bool,
    cut: RecordingGuard,
    shadow: shadow_gate::Gate,
}

impl Tap {
    fn connect(pulse: &Pulse, now: Instant) -> io::Result<Self> {
        let server = pulse
            .context
            .get_server()
            .ok_or_else(|| pulse.error("The selected audio server is unavailable"))?;
        let mut client = Context::new(&pulse.mainloop, crate::APP_NAME)
            .ok_or_else(|| io::Error::other("Could not create the program capture client"))?;
        client
            .connect(Some(&server), context::FlagSet::NOAUTOSPAWN, None)
            .map_err(|_| context_error(&client, "Could not connect the program capture client"))?;
        Ok(Self {
            sound: None,
            unmute: UnmuteFrontier::default(),
            restoring: false,
            client,
            expires: now + OPEN_TIMEOUT,
            received_pcm: false,
            cut: RecordingGuard::default(),
            shadow: shadow_gate::Gate::default(),
        })
    }

    fn renew_recording(&mut self, now: Instant) -> bool {
        let Some(sound) = self.sound.as_mut() else {
            return false;
        };
        if sound.stream.get_state() != State::Ready || sound.stream.disconnect().is_err() {
            return false;
        }
        self.sound = None;
        self.expires = now + OPEN_TIMEOUT;
        self.received_pcm = false;
        true
    }

    fn ready(
        &mut self,
        device: &Device,
        source: u32,
        id: u32,
        now: Instant,
        now_ns: u64,
        verified_native_open: bool,
        is_fanout_monitor: impl FnOnce(u32) -> bool,
    ) -> io::Result<
        Option<(
            &mut SoundStream,
            &mut UnmuteFrontier,
            &mut RecordingGuard,
            &mut shadow_gate::Gate,
        )>,
    > {
        match self.client.get_state() {
            context::State::Ready => {}
            context::State::Failed | context::State::Terminated => {
                return Err(context_error(
                    &self.client,
                    "Program capture client disconnected",
                ));
            }
            _ if now < self.expires => return Ok(None),
            _ => {
                return Err(io::Error::other(
                    "Connecting the program capture client timed out",
                ));
            }
        }
        if self.sound.is_none() {
            self.cut.opened(now_ns);
            self.sound = Some(Pulse::open_stream(
                &mut self.client,
                device,
                true,
                MonitorActivity::FollowOutput,
                None,
                Some(id),
                &|| false,
            )?);
            if verified_native_open {
                // A new native Pulse direct recorder could not queue any PCM
                // before this create request. Later gain changes still arm it.
                self.unmute = UnmuteFrontier::default();
            }
        }
        let sound = self.sound.as_mut().unwrap();
        match sound.stream.get_state() {
            State::Ready if matches_direct_recording(
                sound.stream.get_monitor_stream(),
                id,
                sound.stream.get_device_index(),
                source,
                is_fanout_monitor,
            ) => {
                Ok(Some((
                    sound,
                    &mut self.unmute,
                    &mut self.cut,
                    &mut self.shadow,
                )))
            }
            State::Creating if now < self.expires => Ok(None),
            _ => Err(context_error(
                &self.client,
                "The program capture stream is unavailable",
            )),
        }
    }
}

impl Drop for Tap {
    fn drop(&mut self) {
        // Clear stream callbacks before closing the socket. Closing a private
        // context also cancels a stream create which has no server channel yet.
        drop(self.sound.take());
        self.client.disconnect();
    }
}

pub(super) struct ProgramMix {
    source: Option<Monitor>,
    levels: Levels,
    applied_gain: Option<[f64; CHANNELS]>,
    waiting_for_gain: Option<Instant>,
    allowed: BTreeSet<u32>,
    taps: BTreeMap<u32, Tap>,
    retry_after: BTreeMap<u32, Instant>,
    mixer: pcm::Mixer,
    query: Option<Query>,
    membership: Option<Membership>,
    graph: GraphWatch,
    graph_sink: Option<NativeObject>,
    graph_used: bool,
    graph_inventory_changed: bool,
    inventory_current: bool,
    route_confirmed: bool,
    program_nodes: BTreeMap<u32, Program>,
    collect_at: Instant,
    refresh: Instant,
    capture_wait: CaptureWait,
    failed: bool,
    pending: Option<capture_handoff::CaptureHandoff>,
    capture_cut: Option<Cut>,
    handoff_revision: Option<[u64; 2]>,
    gain_verified: bool,
    interval: ProgramInterval,
    mix_clock: Option<u64>,
    dormant: DormantRecorders,
}
impl Default for ProgramMix {
    fn default() -> Self {
        Self {
            source: None,
            levels: Levels::default(),
            applied_gain: None,
            waiting_for_gain: None,
            allowed: BTreeSet::new(),
            taps: BTreeMap::new(),
            retry_after: BTreeMap::new(),
            mixer: pcm::Mixer::default(),
            query: None,
            membership: None,
            graph: GraphWatch::default(),
            graph_sink: None,
            graph_used: false,
            graph_inventory_changed: false,
            inventory_current: false,
            route_confirmed: false,
            program_nodes: BTreeMap::new(),
            collect_at: Instant::now(),
            refresh: Instant::now(),
            capture_wait: CaptureWait::Ready,
            failed: false,
            pending: None,
            capture_cut: None,
            handoff_revision: None,
            gain_verified: false,
            interval: ProgramInterval::default(),
            mix_clock: None,
            dormant: DormantRecorders::default(),
        }
    }
}
impl ProgramMix {
    fn clear_interval(&mut self) {
        self.interval.clear();
        self.mix_clock = None;
    }

    fn invalidate_handoff(
        &mut self,
        history: Option<&mut capture_handoff::CaptureHandoff>,
        after_ns: u64,
    ) {
        self.pending = None;
        if let Some(history) = history {
            history.reset_isolated();
            self.mixer.discard_staged();
            for tap in self.taps.values_mut() {
                tap.shadow.arm(after_ns);
                tap.received_pcm = false;
            }
        }
    }
    fn begin_route_check(&mut self) {
        // A previous dispatch may have left another membership check in flight.
        self.route_confirmed = false;
    }

    pub(super) fn handoff_pending(&self) -> bool {
        !self.route_confirmed && self.taps.values().any(|tap| tap.received_pcm)
    }

    pub(super) fn warmed(&self) -> bool {
        self.route_confirmed
            && self.gain_verified
            && !self.failed
            && self.query.is_none()
            && !self.allowed.is_empty()
            && self.allowed.iter().all(|id| {
                self.taps.get(id).is_some_and(|tap| {
                    tap.received_pcm && tap.shadow.ready() && !tap.unmute.is_pending()
                })
            })
    }

    pub(super) fn quiet(&self) -> bool {
        self.route_confirmed
            && self.source.is_some()
            && !self.failed
            && self.query.is_none()
            && self.allowed.is_empty()
    }

    pub(super) fn finish_unaligned_transfer(&mut self, now_ns: u64) -> bool {
        let reopen = !self.quiet();
        // Later recorders can open with pre-cut PCM even on an empty output.
        self.renew_after(now_ns);
        reopen
    }

    pub(super) fn adopt(&mut self, history: capture_handoff::CaptureHandoff) {
        self.clear_interval();
        self.pending = Some(history);
    }

    // An ambiguous recording has no source-position checkpoint. Retire its
    // native sample queue, preserving verified clients, inventory and levels.
    pub(super) fn renew_after(&mut self, now_ns: u64) {
        self.clear_interval();
        self.dormant = DormantRecorders::default();
        self.membership = None;
        self.collect_at = Instant::now();
        let cut = Cut::new(now_ns);
        self.pending = None;
        self.capture_cut = Some(cut);
        self.capture_wait = CaptureWait::Ready;
        self.mixer.clear_inputs();
        let now = Instant::now();
        self.taps.retain(|id, tap| {
            if !self.allowed.contains(id) || !tap.received_pcm || !tap.renew_recording(now) {
                return false;
            }
            tap.cut.arm(cut);
            self.mixer.add(*id);
            true
        });
    }

    // The selected monitor is already running. Opening a direct recorder for a
    // newly audible member does not replace the admitted PCM's capture source.
    pub(super) fn continuing_program_capture(&self, bound_source: Option<u32>) -> bool {
        let now = Instant::now();
        self.interval.retains_admitted_pcm(self.gain_verified)
            && self.source_index().is_some_and(|id| Some(id) == bound_source)
            && self.inventory_current
            && self.route_confirmed
            && now < self.refresh
            && !self.failed
            && self.query.is_none()
            && self.membership.is_none()
            && self.pending.is_none()
            && (self.gain_verified
                || self.waiting_for_gain.is_some_and(|start| now - start < LEVEL_WAIT)
                    && self.levels.permits_pending_gain())
            && self.applied_gain.is_some_and(|gain| gain != [0.0; CHANNELS])
            && self.taps.iter().any(|(id, tap)| {
                self.allowed.contains(id) && tap.sound.as_ref().is_none_or(is_creating)
            })
    }

    pub(super) fn source_index(&self) -> Option<u32> {
        self.source.map(|m| m.source)
    }
    pub(super) fn stage_diagnostics(
        &self,
        now_ns: u64,
    ) -> (Option<BufferStage>, Option<CaptureDelivery>) {
        self.taps
            .iter()
            .filter(|(id, _)| self.allowed.contains(id))
            .filter_map(|(_, tap)| tap.sound.as_ref())
            .filter(|sound| sound.stream.get_state() == State::Ready)
            .find_map(|sound| {
                let stages = sound.presentation.stage_diagnostics(now_ns);
                stages.0.is_some().then_some(stages)
            })
            .unwrap_or((None, None))
    }
    fn remove(&mut self, id: u32) {
        self.mixer.remove(id);
        self.taps.remove(&id);
    }
    fn tap_failed(&mut self, id: u32, now: Instant, native: bool) {
        self.mix_clock = None;
        self.interval.revoke(id);
        self.remove(id);
        self.allowed.remove(&id);
        self.failed = true;
        let deadline = now + ENDPOINT_RETRY;
        if native {
            // One failing stream must not put another program's pending
            // route revalidation behind its own retry.
            self.refresh = self.refresh.min(deadline);
            self.retry_after.insert(id, deadline);
            if let Some(program) = self.program_nodes.get_mut(&id) {
                program.eligible = false;
            }
            if let Some(query) = &mut self.query {
                query.changed_after_start.insert(id);
            }
        } else {
            self.refresh = deadline;
        }
    }
    fn update(
        &mut self,
        pulse: &mut Pulse,
        device: &Device,
        events: InputEvents,
        now: Instant,
    ) -> bool {
        let mut changed = events.keys().any(|id| self.taps.contains_key(id));
        if !events.is_empty() {
            self.refresh = now;
        }
        for (id, change) in events {
            self.interval.changed(id, change);
            self.dormant.changed(id, change);
            if let Some(program) = self.program_nodes.get_mut(&id) {
                program.eligible = false;
            }
            // A direct PipeWire recording follows its program on a sink move.
            // Quarantine only the changed input; other programs keep playing.
            let already_quarantined = !self.allowed.remove(&id);
            if change != InputChange::CheckRoute || already_quarantined {
                // On reuse or a second change before verification there is
                // no reliable source association for the pending native PCM.
                self.remove(id);
            } else if self.taps.contains_key(&id) {
                self.mixer.suspend(id);
            }
            if let Some(query) = &mut self.query {
                query.changed_after_start.insert(id);
            }
        }
        if self
            .query
            .as_ref()
            .is_some_and(|query| !query.running() || now >= query.expires)
        {
            let query = self.query.take().unwrap();
            let result = query.results.borrow();
            let source = result.source.filter(|_| {
                !query.running()
                    && !result.failed
                    && query.source.get_state() == OperationState::Done
                    && query.programs.get_state() == OperationState::Done
            });
            let mut confirmed = BTreeSet::new();
            if let Some(selected) = source {
                confirmed.extend(result.eligible_programs().filter_map(|p| {
                    // Pulse reports one destination. Preserve known or parked
                    // native inputs here. Actual render links admit new ones.
                    let selected_here = if self.graph_sink.is_some() {
                        self.allowed.contains(&p.input) || self.taps.contains_key(&p.input)
                    } else {
                        selected.sink == p.sink
                    };
                    (selected_here && !query.changed_after_start.contains(&p.input)).then_some(p.input)
                }));
            }
            let mut program_nodes: BTreeMap<_, _> = result
                .eligible_programs()
                .filter(|p| !query.changed_after_start.contains(&p.input))
                .map(|p| (p.input, *p))
                .collect();
            for (id, program) in &program_nodes {
                if self.program_nodes.get(id).is_some_and(|old| {
                    old.native != program.native || old.channels != program.channels
                }) {
                    self.remove(*id);
                    changed = true;
                }
            }
            for id in &query.changed_after_start {
                if let Some(old) = self.program_nodes.get(id) {
                    program_nodes.insert(*id, *old);
                }
            }
            // A recorder can fail while its program stays on the same output.
            // A fresh inventory can authorize it again without another move.
            self.graph_inventory_changed |= (self.graph_sink.is_some() && source.is_some())
                || self.program_nodes != program_nodes;
            self.program_nodes = program_nodes;
            let source_changed = self.source != source;
            if source_changed {
                self.dormant = DormantRecorders::default();
                self.clear_interval();
                self.applied_gain = None;
                self.waiting_for_gain = None;
            }
            changed |= source_changed || self.allowed != confirmed;
            let obsolete: Vec<_> = self
                .taps
                .keys()
                .filter(|id| {
                    source.is_none()
                        || source_changed
                        || (!confirmed.contains(id) && !query.changed_after_start.contains(id))
                })
                .copied()
                .collect();
            for id in obsolete {
                self.remove(id);
            }
            for id in confirmed.difference(&self.allowed) {
                if self.taps.contains_key(id) {
                    // Revalidated on the same output. Continue the open native
                    // recording across a harmless volume or property change.
                    self.mixer.resume(*id);
                }
            }
            self.inventory_current = source.is_some() && query.changed_after_start.is_empty();
            if let Some(monitor) = source.filter(|_| self.inventory_current) {
                self.dormant.inventory(
                    monitor,
                    &result.programs,
                    self.levels.verified_buffered_capture(),
                    now,
                    airbridge_core::monotonic_ns(),
                );
            }
            self.source = source;
            self.allowed = confirmed;
            self.failed = self.source.is_none();
            let recheck_interval = source.filter(|_| self.inventory_current).is_some_and(|monitor| {
                self.interval.observe(&result.programs, monitor, query.started)
            });
            self.refresh = if recheck_interval || !query.changed_after_start.is_empty() {
                now
            } else {
                now + if self.failed {
                    ENDPOINT_RETRY
                } else if self.allowed.is_empty()
                    && result.eligible_programs().next().is_some()
                    && self.graph_sink.is_none()
                    && self.levels.check_program_routes()
                {
                    // A playing program can move back without a Pulse event.
                    // Use one inventory for the whole idle output.
                    Duration::from_millis(100)
                } else {
                    REFRESH
                }
            };
        }
        if self.query.is_none() && now >= self.refresh {
            self.inventory_current = false;
            self.query = Query::start(pulse, &device.name, now);
            self.refresh = now + ENDPOINT_RETRY;
        }
        changed
    }
    fn apply_membership(&mut self, confirmed: Option<&BTreeSet<u32>>, now: Instant) -> bool {
        let verified = |id: &u32| confirmed.is_some_and(|ids| ids.contains(id));
        let mut revoked = false;
        let mut revoke = |id: &u32| {
            if verified(id) {
                return true;
            }
            self.mixer.remove(*id);
            if let Some(query) = &mut self.query {
                query.changed_after_start.insert(*id);
            }
            revoked = true;
            false
        };
        self.allowed.retain(&mut revoke);
        // A quarantined input can still own parked PCM even when temporarily
        // absent from the allowed set. Drop its native queue on a scope change.
        self.taps.retain(|id, _| revoke(id));
        if revoked || confirmed.is_some_and(|ids| !ids.is_subset(&self.allowed)) {
            self.refresh = now;
        }
        revoked
    }

    fn confirm_membership(&mut self, confirmed: Option<&BTreeSet<u32>>, now: Instant) -> bool {
        let revoked = self.apply_membership(confirmed, now);
        if confirmed.is_some_and(|ids| ids == &self.allowed) {
            self.route_confirmed = self.inventory_current;
        } else {
            // A failed read or a newly visible program awaits a full inventory.
            self.route_confirmed = false;
            self.inventory_current = false;
            self.refresh = now;
        }
        revoked
    }

    fn confirm_graph_scope(&mut self, selected: Monitor, transferring: bool) {
        // A Pulse program claiming this sink but lacking a complete native
        // route may still have audible channels on the selected output.
        self.route_confirmed = self.graph_cohort_complete(selected, |program| {
            program.native.zip(self.graph_sink).is_some_and(|(node, sink)| {
                if transferring {
                    // One physical channel can be audible while the remaining
                    // links are negotiated. It cannot admit a tap.
                    self.graph.has_render_link(node, sink)
                } else {
                    self.retry_after.contains_key(&program.input)
                        && self.graph.member(node, sink, program.channels)
                }
            })
        });
    }

    fn graph_cohort_complete(
        &self,
        selected: Monitor,
        reaches_selected: impl Fn(&Program) -> bool,
    ) -> bool {
        self.inventory_current && self.program_nodes.values().all(|program| {
            self.allowed.contains(&program.input)
                || !program.eligible && !self.retry_after.contains_key(&program.input)
                || program.sink != selected.sink && !reaches_selected(program)
        })
    }

    fn apply_graph(&mut self, sink: NativeObject, now: Instant) -> bool {
        let waiting = self.retry_after.len();
        self.retry_after.retain(|_, deadline| now < *deadline);
        self.graph_inventory_changed |= self.retry_after.len() != waiting;
        let inventory_changed = std::mem::take(&mut self.graph_inventory_changed);
        let route_changes = self.graph.take_changes(sink);
        // Consume graph evidence even if a fresh Pulse inventory has already
        // filtered the departing member out after its cork/removal.
        self.interval.departed(&self.graph.take_departures(sink));
        let previous = self.graph_sink.replace(sink);
        let new_graph = previous != Some(sink);
        if new_graph {
            self.clear_interval();
        }
        if !new_graph && !route_changes.is_empty() {
            // PipeWire can change the first sink it reports through Pulse
            // without a Pulse subscription event. Refresh on the actual move.
            self.refresh = now;
        }
        if !new_graph && !inventory_changed && route_changes.is_empty() {
            return false;
        }
        let mut revoked = false;
        for (&input, program) in &self.program_nodes {
            let moved = program
                .native
                .is_some_and(|node| route_changes.contains(&node.id));
            let valid = program
                .native
                .is_some_and(|node| self.graph.member(node, sink, program.channels));
            if !valid || moved || new_graph {
                // A fresh recording excludes PCM from a trip away and back
                // even when both graph changes arrived in one dispatch.
                if self.taps.remove(&input).is_some() {
                    self.mixer.remove(input);
                    revoked = true;
                }
            }
            if !valid || !program.eligible || self.retry_after.contains_key(&input) {
                self.allowed.remove(&input);
            } else {
                // Pulse reports one destination. A native program can render
                // all its channels to two sinks, including the selected one.
                revoked |= self.allowed.insert(input);
            }
        }
        revoked || new_graph
    }

    fn discard_graph(&mut self, now: Instant) -> bool {
        self.clear_interval();
        self.route_confirmed = false;
        let changed = self.graph_sink.take().is_some() || !self.taps.is_empty();
        self.membership = None;
        if changed {
            self.apply_membership(None, now);
            self.refresh = now + ENDPOINT_RETRY;
        }
        changed
    }

    fn release(
        &mut self,
        session: &Session,
        signals: &Signals,
        mut staging: Option<&mut capture_handoff::CaptureHandoff>,
        hold: bool,
        now: Instant,
        now_ns: u64,
    ) {
        let mut samples = [0; PACKET_SAMPLES];
        let staged = staging.is_some();
        let warmed = staged && self.warmed();
        if let Some(pending) = &mut self.pending {
            let drained = pending.flush_pending(|data, stamp, provenance| {
                let len = data.len().min(PACKET_SAMPLES);
                if self
                    .capture_wait
                    .defer(now, session.capture_fragment_needs_drain(len))
                {
                    return 0;
                }
                // These samples were captured before the current membership.
                let prefix = provenance.slice_frames(0, len / CHANNELS)
                    .unwrap_or_else(|| provenance.unqualified_frames(len / CHANNELS));
                submit_capture(session, signals, &data[..len], stamp, &prefix)
            });
            if !drained {
                return;
            }
            self.pending = None;
        }
        let verified = !staged
            && self.inventory_current
            && self.route_confirmed
            && self.query.is_none()
            && self.membership.is_none()
            && !self.failed
            && self.gain_verified
            && self.applied_gain.is_some_and(|gain| gain != [0.0; CHANNELS])
            && !self.allowed.is_empty()
            && now < self.refresh;
        for _ in 0..CAPTURE_LIMIT / PACKET_BYTES {
            // Leave mixed audio queued while the encoder drains its current batch.
            if hold
                || staging.is_none()
                    && self
                        .capture_wait
                        .defer(now, session.capture_fragment_needs_drain(PACKET_SAMPLES))
            {
                break;
            }
            let (len, stamp, frame, provenance) = self.mixer.drain_positioned(now_ns, &mut samples);
            if len == 0 {
                break;
            }
            if let Some(history) = staging.as_deref_mut() {
                if self.mixer.take_handoff_discontinuity() {
                    history.reset_isolated();
                }
                if warmed {
                    history.record_isolated(&samples[..len], stamp, &provenance);
                } else {
                    // This block left the mixer without entering the history.
                    history.reset_isolated();
                }
                continue;
            }
            let pcm = &samples[..len];
            if signals.stop.load(Acquire) || signals.route_changed.load(Acquire) {
                break;
            }
            let accepted = if verified {
                let (accepted, receipt) = if let Some(frame) = frame {
                    let clock = *self.mix_clock.get_or_insert_with(|| {
                        static NEXT_CLOCK: AtomicU64 = AtomicU64::new(1);
                        NEXT_CLOCK.fetch_add(1, Relaxed)
                    });
                    session.push_capture_mix_interval_with_provenance(
                        pcm,
                        stamp,
                        airbridge_core::CaptureMixFrame { clock, frame },
                        &provenance,
                    )
                } else {
                    session.push_capture_interval_with_provenance(pcm, stamp, &provenance)
                };
                if let Some(receipt) = receipt {
                    self.interval.admitted(receipt, now, &self.allowed, &self.program_nodes);
                }
                accepted
            } else {
                submit_capture(session, signals, pcm, stamp, &provenance)
            };
            signals
                .dropped_frames
                .fetch_add(((pcm.len() - accepted) / CHANNELS) as u64, Relaxed);
        }
    }

    pub(super) fn drive(
        &mut self,
        pulse: &mut Pulse,
        device: &Device,
        events: InputEvents,
        session: &Session,
        signals: &Signals,
        mut staging: Option<&mut capture_handoff::CaptureHandoff>,
        transferring: bool,
    ) -> EndpointStatus {
        self.begin_route_check();
        if staging.is_some() || transferring {
            self.dormant = DormantRecorders::default();
            self.clear_interval();
        }
        let now = Instant::now();
        if signals.stop.load(Acquire) || signals.route_changed.load(Acquire) {
            return EndpointStatus::Opening;
        }
        let previous_source = self.source;
        let mut gain = self.levels.poll(pulse, previous_source, now);
        let changed = self.update(pulse, device, events, now);
        self.graph_inventory_changed |= changed;
        if self.source != previous_source {
            gain = self.levels.poll(pulse, self.source, now);
        }
        let revision = self.levels.revision();
        let now_ns = airbridge_core::monotonic_ns();
        if changed
            || self.handoff_revision != Some(revision)
            || self.gain_verified != gain.is_some()
            || gain.is_some() && self.applied_gain != gain
        {
            self.invalidate_handoff(staging.as_deref_mut(), now_ns);
        }
        self.handoff_revision = Some(revision);
        self.gain_verified = gain.is_some();
        let Some(selected) = self.source else {
            return if self.failed {
                EndpointStatus::Failed("The selected output monitor is unavailable.".into())
            } else {
                EndpointStatus::Opening
            };
        };
        let mut fresh_after_mute = false;
        let mut hold = false;
        if let Some(gain) = gain {
            let expired = self
                .waiting_for_gain
                .take()
                .is_some_and(|start| now - start >= LEVEL_WAIT);
            let new_recording = self.levels.take_fresh_recording();
            let mut muted = self.levels.take_observed_mute();
            if expired {
                muted.fill(true);
            }
            if self.applied_gain.is_some_and(|old| old != gain) {
                self.dormant.revoke();
            }
            if muted.contains(&true) || new_recording {
                self.dormant.revoke();
                self.clear_interval();
                self.invalidate_handoff(staging.as_deref_mut(), now_ns);
            }
            if self.applied_gain != Some(gain) || muted.contains(&true) {
                if let Some(old) = self.applied_gain {
                    let restored =
                        std::array::from_fn(|ch| (old[ch] == 0.0 || muted[ch]) && gain[ch] > 0.0);
                    if (old == [0.0; CHANNELS] || new_recording) && restored.contains(&true) {
                        // Both channels were silent or unverifiable. Fresh taps
                        // exclude the provider's entire previous recording queue.
                        fresh_after_mute = !self.taps.is_empty();
                        for id in self.taps.keys() {
                            self.mixer.remove(*id);
                        }
                        self.taps.clear();
                    } else if restored.contains(&true) {
                        self.mixer.silence_pending(restored);
                        for tap in self.taps.values_mut() {
                            tap.unmute.arm(restored, now_ns);
                        }
                    }
                }
                self.mixer.set_gain(gain);
                self.applied_gain = Some(gain);
            }
        } else if self.applied_gain.is_some() {
            // Preserve PCM across a prompt benign reply. If metadata stalls,
            // keep the capture clock moving instead of replaying a late burst.
            let start = *self.waiting_for_gain.get_or_insert(now);
            hold = now - start < LEVEL_WAIT;
            if !hold {
                self.mixer.set_gain([0.0; CHANNELS]);
            }
        }
        let use_fence = self.levels.check_program_routes();
        let mut native = false;
        if use_fence {
            let mut revoked = false;
            let sink_node = self.levels.native_sink(selected);
            // A provider without immutable native IDs can still verify ordinary
            // destinations through its Pulse API. Once the native graph has
            // qualified this source, losing that identity revokes its audio.
            let graph_cookie = self
                .levels
                .pipewire_cookie()
                .filter(|_| self.graph_used || sink_node.is_some());
            match self.graph.poll(graph_cookie) {
                GraphMode::Pending => return EndpointStatus::Running,
                GraphMode::Unavailable => {
                    if self.discard_graph(now) {
                        if let Some(history) = staging.as_deref_mut() {
                            history.reset_capture();
                        }
                        self.invalidate_handoff(staging.as_deref_mut(), now_ns);
                    }
                    return EndpointStatus::Opening;
                }
                GraphMode::Active => {
                    self.membership = None;
                    self.graph_used = true;
                    if let Some(sink) = sink_node {
                        native = true;
                        revoked = self.apply_graph(sink, now);
                        let verify_end = self.interval.armed() && self.allowed.is_empty();
                        self.confirm_graph_scope(selected, transferring || verify_end);
                    } else {
                        self.discard_graph(now);
                        if let Some(history) = staging.as_deref_mut() {
                            history.reset_capture();
                        }
                        self.invalidate_handoff(staging.as_deref_mut(), now_ns);
                        return EndpointStatus::Opening;
                    }
                }
                GraphMode::Fallback => {
                    if self.graph_sink.is_some() {
                        revoked = self.discard_graph(now);
                        self.inventory_current = false;
                        self.refresh = now;
                    }
                    if let Some(request) = &self.membership {
                        if request.running() && now < request.expires {
                            return EndpointStatus::Running;
                        }
                        let request = self.membership.take().unwrap();
                        revoked |= self.confirm_membership(request.confirmed(now).as_ref(), now);
                    } else {
                        self.route_confirmed = self.inventory_current;
                    }
                }
            }
            if revoked {
                if let Some(history) = staging.as_deref_mut() {
                    history.reset_capture();
                }
                self.invalidate_handoff(staging.as_deref_mut(), now_ns);
            }
        } else {
            self.route_confirmed = self.inventory_current && self.levels.provider_known();
        }
        // Only previously admitted PCM may finish here. Revoked native and
        // mixer queues have already been removed by the route checks above.
        if self.interval.armed()
            && self.quiet()
            && self.inventory_current
            && self.membership.is_none()
            && self.taps.is_empty()
            && self.pending.is_none()
            && now < self.refresh
            && gain.is_some_and(|g| g != [0.0; CHANNELS])
            && !signals.stop.load(Acquire)
            && !signals.route_changed.load(Acquire)
        {
            if let Some(receipt) = self.interval.finish() {
                session.finish_capture_interval(receipt);
            }
        }
        if staging.is_some() && !self.route_confirmed {
            // Leave prepared samples in their existing queues while the raw
            // monitor owns the encoder. The next approved cohort can use them.
            return EndpointStatus::Opening;
        }
        if self.applied_gain.is_none() {
            return if self.quiet() {
                EndpointStatus::Running
            } else {
                EndpointStatus::Opening
            };
        }
        if use_fence {
            // All PCM left in the mixer was copied before this confirmation or
            // belongs to an already approved batch. New reads happen below.
            self.release(session, signals, staging.as_deref_mut(), hold, now, now_ns);
            if now < self.collect_at {
                // Independent programs can wake the worker several times in
                // one fragment. Keep new audio in their bounded native FIFOs.
                return EndpointStatus::Running;
            }
        }
        // Native Pulse kills a direct recording when its sink input moves.
        // Other providers need the existing graph-fenced capture path.
        let eligible_provider = self.levels.permits_buffered_capture()
            && !use_fence
            && self.levels.provider_known()
            && staging.is_none()
            && !transferring;
        let verified_gain = gain.is_some_and(|g| g.iter().all(|v| *v > 0.0));
        if !eligible_provider || !verified_gain && (gain.is_some() || !hold) {
            self.dormant.revoke();
        } else if verified_gain {
            self.dormant.prepare(pulse, device, selected, session, now, now_ns);
        }
        let mut captured_pcm = false;
        let mut resumed = Vec::new();
        let pending = self
            .taps
            .values()
            .filter(|tap| tap.sound.as_ref().is_none_or(is_creating))
            .count();
        for id in self
            .allowed
            .iter()
            .filter(|id| !self.taps.contains_key(id))
            .take(MAX_OPENING.saturating_sub(pending))
            .copied()
            .collect::<Vec<_>>()
        {
            let warm = self.dormant.take(id).filter(|_| {
                self.route_confirmed
                    && self.inventory_current
                    && self.query.is_none()
                    && verified_gain
            });
            if warm.is_some() { resumed.push(id); }
            let recorder = warm.map(Ok).unwrap_or_else(|| Tap::connect(pulse, now));
            match recorder {
                Ok(mut tap) => {
                    tap.restoring = fresh_after_mute;
                    if let Some(cut) = self.capture_cut.filter(|_| tap.sound.is_none()) {
                        tap.cut.arm(cut);
                    }
                    self.taps.insert(id, tap);
                    self.mixer.add(id);
                }
                Err(_) => self.tap_failed(id, now, native),
            }
        }
        let mut ready = false;
        let mut closed = Vec::new();
        let mut tap_reopened = false;
        let mut creating = self
            .taps
            .values()
            .filter(|tap| tap.sound.as_ref().is_some_and(is_creating))
            .count();
        let mut discontinuity = false;
        let standby = staging.is_some();
        // A tap becoming ready later in this poll cannot retroactively supply
        // samples to an earlier mixed window made without that tap.
        let publish_batch = !standby || self.warmed();
        let mut withheld = false;
        let check_handoff = staging.is_some() || self.pending.is_some();
        for (&id, tap) in &mut self.taps {
            if !self.allowed.contains(&id) {
                continue;
            }
            if tap.cut.needs_renewal(now_ns)
                && tap
                    .sound
                    .as_ref()
                    .is_some_and(|sound| sound.stream.get_state() == State::Ready)
            {
                // A clockless or stale first recording cannot outwait its old
                // queue. Only this program needs a new native generation.
                if !tap.renew_recording(now) {
                    closed.push(id);
                    continue;
                }
                self.mixer.remove(id);
                self.mixer.add(id);
            }
            if tap.sound.is_none() && tap.client.get_state() == context::State::Ready {
                if creating >= MAX_OPENING {
                    ready |= tap.restoring;
                    continue;
                }
                creating += 1;
            }
            let restoring = tap.restoring;
            if standby && tap.sound.is_none() {
                // Native FIFO positions and timing belong to this new recorder.
                tap.shadow.arm(now_ns);
            }
            let is_fanout_monitor = |reported| {
                native && self.graph_sink.is_some_and(|sink| {
                    self.program_nodes.get(&id).is_some_and(|program| {
                        program.recognizes_fanout_monitor(reported, selected, |node, channels, index| {
                            self.graph.member_at_reported_sink(node, sink, channels, index)
                        })
                    })
                })
            };
            let verified_native_open = eligible_provider
                && verified_gain
                && self.route_confirmed
                && self.inventory_current
                && self.query.is_none()
                && self.pending.is_none();
            let (sound, unmute, cut, shadow) = match tap.ready(
                device,
                selected.source,
                id,
                now,
                now_ns,
                verified_native_open,
                is_fanout_monitor,
            ) {
                Ok(Some(pair)) => pair,
                Ok(None) => {
                    ready |= restoring;
                    continue;
                }
                Err(_) => {
                    closed.push(id);
                    continue;
                }
            };
            let mixer = &mut self.mixer;
            // Pulse may expose a graph period as many packet-sized peeks.
            // Align the first sample to the whole readable period on this tap.
            let ready_frames = sound
                .stream
                .readable_size()
                .unwrap_or(0)
                .saturating_sub(sound.capture_fragment_offset)
                / FRAME_BYTES;
            if ready_frames > 0 && cut.awaiting_clock() {
                sound.presentation.request_capture_clock(&mut sound.stream);
            }
            mixer.begin_batch(id, ready_frames, now_ns);
            let mut remaining = ready_frames;
            let mut delivered = false;
            let mut lost_native = false;
            let captured = sound.capture_to(
                session,
                signals,
                if staging.is_some() {
                    CapturePath::Standby
                } else if resumed.contains(&id) {
                    CapturePath::ResumedProgram
                } else {
                    CapturePath::Program
                },
                |data, timing, provenance, gap| {
                    discontinuity |= gap;
                    if gap {
                        mixer.invalidate_position(id);
                    }
                    if standby && gap {
                        shadow.arm(now_ns);
                        lost_native = true;
                        delivered = false;
                    }
                    if signals.stop.load(Acquire) || signals.route_changed.load(Acquire) {
                        return 0;
                    }
                    let frames = data.len() / CHANNELS;
                    remaining = remaining.saturating_sub(frames);
                    if !cut.admit(timing, airbridge_core::monotonic_ns)
                        || standby && (gap || !shadow.qualify(timing, now_ns))
                    {
                        withheld |= standby && !data.is_empty();
                        // Keep the first accepted slice anchored to what is
                        // still readable after consuming the rejected prefix.
                        mixer.begin_batch(id, remaining, now_ns);
                        return data.len();
                    }
                    unmute.mask(data, timing, now_ns);
                    delivered |= !data.is_empty() && gain.is_some() && !unmute.is_pending();
                    if publish_batch {
                        mixer.push(id, data, timing, now_ns, provenance);
                        captured_pcm |= !data.is_empty();
                    } else {
                        withheld |= !data.is_empty();
                        mixer.begin_batch(id, remaining, now_ns);
                    }
                    data.len()
                },
            );
            if check_handoff && sound.capture_discontinuity(session) {
                discontinuity = true;
                if standby {
                    shadow.arm(now_ns);
                    lost_native = true;
                    delivered = false;
                }
            }
            if captured.is_err() {
                closed.push(id);
            } else if unmute.needs_fresh_stream(now_ns) {
                // A provider without current capture timing needs a fresh stream
                // to establish a safe unmute boundary. Keep the peer route alive.
                match Tap::connect(pulse, now) {
                    Ok(mut replacement) => {
                        replacement.restoring = true;
                        if let Some(cut) = self.capture_cut {
                            replacement.cut.arm(cut);
                        }
                        *tap = replacement;
                        tap_reopened = true;
                        ready = true;
                    }
                    Err(_) => closed.push(id),
                }
            } else {
                ready = true;
                tap.received_pcm = delivered || tap.received_pcm && !lost_native;
            }
        }
        if tap_reopened || discontinuity || withheld {
            self.mix_clock = None;
        }
        if tap_reopened || !closed.is_empty() {
            self.invalidate_handoff(staging.as_deref_mut(), now_ns);
        }
        for id in closed {
            self.tap_failed(id, now, native);
        }
        if self.mixer.take_handoff_discontinuity() || discontinuity || withheld {
            self.pending = None;
            if let Some(history) = staging.as_deref_mut() {
                // A standby queue can hold both sides of a dropped fragment.
                // Raw capture still owns the encoder while the queue refills.
                self.mixer.discard_staged();
                history.reset_isolated();
            }
        }
        if use_fence {
            if captured_pcm {
                if native {
                    // Checkpoint after copying PCM so a move on the other
                    // socket cannot arrive after we release the copied batch.
                    if !self.graph.checkpoint() {
                        self.discard_graph(now);
                        if let Some(history) = staging.as_deref_mut() {
                            history.reset_capture();
                        }
                        self.invalidate_handoff(staging.as_deref_mut(), now_ns);
                        return EndpointStatus::Opening;
                    }
                } else {
                    self.membership = Some(Membership::start(pulse, selected.sink, now));
                }
                self.collect_at = now + PROGRAM_FRAGMENT;
            }
        } else {
            self.release(session, signals, staging, hold, now, now_ns);
        }
        if ready {
            EndpointStatus::Running
        } else if self.failed {
            EndpointStatus::Failed(
                "Could not isolate local playback on the selected output.".into(),
            )
        } else if self.allowed.is_empty() {
            // A quiet selected sink is healthy and waits for a new program.
            EndpointStatus::Running
        } else {
            EndpointStatus::Opening
        }
    }
}

#[cfg(test)]
mod handoff_tests {
    use super::*;

    #[test]
    fn failed_native_tap_rechecks_only_the_affected_program_after_backoff() {
        let now = Instant::now();
        let (failed, other) = (17, 31);
        let sink = NativeObject { id: 4, serial: 34 };
        let mut mix = ProgramMix::default();
        mix.graph_sink = Some(sink);
        mix.refresh = now + REFRESH;
        mix.allowed = BTreeSet::from([failed, other]);
        for input in [failed, other] {
            mix.program_nodes.insert(input, Program {
                eligible: true,
                input,
                sink: 4,
                native: Some(NativeObject { id: input, serial: u64::from(input) }),
                channels: 2,
            });
        }
        mix.tap_failed(failed, now, true);
        assert_eq!(mix.allowed, BTreeSet::from([other]));
        assert!(!mix.program_nodes[&failed].eligible);
        assert!(mix.program_nodes[&other].eligible);
        assert_eq!(mix.refresh, now + ENDPOINT_RETRY);
        assert_eq!(mix.retry_after.get(&failed), Some(&mix.refresh));
        mix.tap_failed(other, now + Duration::from_millis(50), true);
        assert_eq!(mix.refresh, now + ENDPOINT_RETRY);
        mix.apply_graph(sink, mix.refresh - Duration::from_millis(1));
        assert!(mix.retry_after.contains_key(&failed));
        mix.apply_graph(sink, mix.refresh);
        assert!(!mix.retry_after.contains_key(&failed));
        assert!(mix.retry_after.contains_key(&other));
        assert!(!mix.allowed.contains(&failed));
    }

    #[test]
    fn membership_revokes_parked_audio_and_pending_opens_but_keeps_another_program() {
        let mut mix = ProgramMix::default();
        let now = Instant::now();
        let now_ns = 1_000_000_000;
        let moved = 17;
        let retained = 31;
        let waiting_to_open = 46;
        let newly_visible = 52;
        mix.allowed = BTreeSet::from([moved, retained, waiting_to_open]);
        mix.mixer.add(moved);
        mix.mixer.add(retained);
        let provenance = CaptureProvenance::mix(4, Vec::new());
        mix.mixer.push(moved, &[101; 8], None, now_ns, &provenance);
        mix.mixer.push(retained, &[7; 8], None, now_ns, &provenance);

        let on_output = BTreeSet::from([retained, newly_visible]);
        assert!(mix.apply_membership(Some(&on_output), now));
        assert_eq!(mix.allowed, BTreeSet::from([retained]));
        assert_eq!(mix.refresh, now);
        let mut output = [0; 8];
        assert_eq!(mix.mixer.drain(now_ns, &mut output).0, output.len());
        assert_eq!(output, [7; 8]);

        let next = now + REFRESH;
        mix.refresh = next;
        let unchanged = BTreeSet::from([retained]);
        assert!(!mix.apply_membership(Some(&unchanged), now));
        assert_eq!(mix.refresh, next);

        let later_ns = now_ns + 1_000_000;
        mix.mixer.push(retained, &[37; 8], None, later_ns, &provenance);
        assert!(mix.apply_membership(None, now));
        assert!(mix.allowed.is_empty());
        assert_eq!(mix.mixer.drain(later_ns, &mut output).0, 0);
    }

    #[test]
    fn gain_change_discards_adopted_suffix_and_rejects_unverified_shadow_blocks() {
        let mut mix = ProgramMix::default();
        let mut history = capture_handoff::CaptureHandoff::default();
        mix.adopt(capture_handoff::CaptureHandoff::default());
        // Samples queued before a gain/source change must not be interpreted
        // as part of a freshly verified generation when the last tap warms.
        mix.mixer.add(1);
        mix.mixer.add(2);
        let provenance = CaptureProvenance::mix(4, Vec::new());
        mix.mixer.push(1, &[100; 8], None, 10_000_000, &provenance);
        mix.mixer.push(2, &[200; 8], None, 10_000_000, &provenance);
        history.record_isolated(&[300; 8], None, &provenance);
        mix.invalidate_handoff(Some(&mut history), 10_000_000);
        assert!(mix.pending.is_none());
        assert_eq!(history.history_lengths(), (0, 0));
        assert_eq!(mix.mixer.drain(15_000_000, &mut [0; 8]).0, 0);
        assert!(!mix.warmed());
    }

    #[test]
    fn cold_cut_covers_short_and_discontinuous_admissions_before_standby() {
        let now = Instant::now();
        let frame = [32, -32, 64, -64];
        for (accepted, discontinuity) in [(4, false), (2, false), (4, true)] {
            let mut sharing = ActiveCapture::default();
            let provenance = CaptureProvenance::mix(frame.len() / CHANNELS, Vec::new());
            sharing.observe(&frame, accepted, None, &provenance, discontinuity, now);
            assert!(!sharing.wants_recorders());
            let mut programs = None;
            assert!(sharing.transfer(&mut programs).is_none());
            let cut = programs.expect("cold program mixer").capture_cut.unwrap();
            let opened = airbridge_core::monotonic_ns();
            let mut early = RecordingGuard::default();
            let mut late = RecordingGuard::default();
            for guard in [&mut early, &mut late] {
                guard.arm(cut);
                guard.opened(opened);
            }
            let current = CaptureTiming {
                time_ns: opened,
                uncertainty_ns: 0,
            };
            let stale = CaptureTiming {
                time_ns: 1,
                uncertainty_ns: 0,
            };
            assert!(early.admit(Some(current), || opened));
            assert!(!late.admit(None, || opened));
            assert!(!late.admit(Some(stale), || opened));
        }
    }

    #[test]
    fn quiet_or_rejected_audio_does_not_arm_a_cut_on_a_new_route() {
        let now = Instant::now();
        for (samples, accepted, discontinuity) in [
            ([0, 0, 0, 0], 4, false),
            ([0, 0, 60, -60], 2, false),
            ([60, -60, 0, 0], 0, true),
        ] {
            let mut sharing = ActiveCapture::default();
            let provenance = CaptureProvenance::mix(samples.len() / CHANNELS, Vec::new());
            sharing.observe(&samples, accepted, None, &provenance, discontinuity, now);
            let mut programs = None;
            assert!(sharing.transfer(&mut programs).is_none());
            assert!(programs.is_none());
        }
    }
}

#[cfg(test)]
mod direct_recording_tests {
    use super::*;

    #[test]
    fn only_the_bound_program_and_certified_monitor_can_supply_audio() {
        let node = NativeObject { id: 26, serial: 70 };
        let program = Program {
            eligible: true,
            input: 70,
            sink: 61,
            native: Some(node),
            channels: 2,
        };
        let selected = Monitor { source: 51, sink: 51 };
        let matches = |program: Program, monitor: Monitor, direct, reported, native| {
            matches_direct_recording(direct, program.input, reported, monitor.source, |reported| {
                program.recognizes_fanout_monitor(reported, monitor, |object, channels, index| {
                    native && object == node && channels == 2 && index == 61
                })
            })
        };
        assert!(matches(program, selected, Some(70), Some(51), false));
        assert!(matches(program, selected, Some(70), Some(61), true));
        for (direct, reported) in [
            (None, Some(51)), (None, Some(61)), (Some(71), Some(61)),
            (Some(70), None), (Some(70), Some(68)), (Some(70), Some(u32::MAX)),
        ] {
            assert!(!matches(program, selected, direct, reported, true));
        }
        assert!(!matches(program, selected, Some(70), Some(61), false));
        for invalid in [
            Program { eligible: false, ..program },
            Program { native: None, ..program },
            Program { sink: 68, ..program },
        ] {
            assert!(!matches(invalid, selected, Some(70), Some(61), true));
        }
        assert!(!matches(
            program, Monitor { source: 53, sink: 51 }, Some(70), Some(61), true,
        ));
    }
}
