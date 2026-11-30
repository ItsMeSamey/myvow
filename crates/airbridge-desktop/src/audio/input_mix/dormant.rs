use super::*;

// Native Pulse directly monitors one immutable sink input. While another
// client renders, each corked recorder can still receive 48 kHz stereo zeros.
const MAX_DORMANT: usize = 2;
const ACTIVE_ALLOWANCE: Duration = Duration::from_secs(2);
const IDLE_ALLOWANCE: Duration = Duration::from_secs(6);

#[derive(Clone, Copy, PartialEq, Eq)]
enum DormantState {
    Corked,
    Checking,
    Uncorked,
}

struct Dormant {
    binding: Program,
    client: u32,
    state: DormantState,
    cut: Cut,
    expires: Option<Instant>,
    awake_until: Option<Instant>,
    tap: Option<Tap>,
}

impl Dormant {
    fn within_allowance(&mut self, suspended: bool, now: Instant, allowance: Duration) -> bool {
        if suspended {
            // DONT_INHIBIT_AUTO_SUSPEND leaves the native source asleep.
            self.expires = None;
            self.awake_until = None;
            return true;
        }
        // Intermittent activity can postpone server suspension. Keep a hard
        // bound on continuous native callbacks even if the sink keeps idling.
        let awake_until = *self
            .awake_until
            .get_or_insert(now + ACTIVE_ALLOWANCE + IDLE_ALLOWANCE);
        now < awake_until && now < *self.expires.get_or_insert(now + allowance)
    }
}

#[derive(Default)]
pub(super) struct DormantRecorders {
    recorders: BTreeMap<u32, Dormant>,
    changed_inputs: Vec<u32>,
    inventoried: bool,
    competing: bool,
}

impl DormantRecorders {
    fn allowance(&self) -> Duration {
        if self.competing {
            ACTIVE_ALLOWANCE
        } else {
            IDLE_ALLOWANCE
        }
    }

    pub(super) fn revoke(&mut self) {
        self.recorders.clear();
    }

    pub(super) fn changed(&mut self, id: u32, event: InputChange) {
        if let Some(old) = self.recorders.get_mut(&id) {
            if event == InputChange::CheckRoute && old.state == DormantState::Corked {
                old.state = DormantState::Checking;
            } else {
                self.recorders.remove(&id);
            }
        }
        self.changed_inputs.retain(|old| *old != id);
        if event != InputChange::Removed {
            if self.changed_inputs.len() == MAX_DORMANT {
                self.changed_inputs.remove(0);
            }
            self.changed_inputs.push(id);
        }
    }

    pub(super) fn inventory(
        &mut self,
        monitor: Monitor,
        inputs: &BTreeMap<u32, ObservedProgram>,
        resume_permitted: bool,
        now: Instant,
        now_ns: u64,
    ) {
        let was_competing = self.competing;
        self.competing = inputs
            .values()
            .any(|input| input.program.sink == monitor.sink && input.uncorked);
        let became_idle = was_competing && !self.competing;
        let allowance = self.allowance();
        self.recorders.retain(|id, dormant| {
            if let Some(end) = &mut dormant.expires {
                // A live recorder may see a brief competing stream just before
                // the sink goes idle. Give the server time to suspend it.
                if became_idle && now < *end {
                    *end = now + allowance;
                } else {
                    *end = (*end).min(now + allowance);
                }
            }
            let Some(input) = inputs.get(id) else {
                return false;
            };
            let binding = Program {
                eligible: false,
                ..input.program
            };
            if dormant.binding != binding || input.client != Some(dormant.client) {
                return false;
            }
            if input.corked {
                // A changed program which is corked again may have played or moved.
                return dormant.state == DormantState::Corked;
            }
            if resume_permitted && input.program.eligible && dormant.state != DormantState::Corked {
                dormant.state = DormantState::Uncorked;
                return true;
            }
            false
        });
        // Unchanged inventories cannot reopen expired recorders.
        for (&id, input) in inputs {
            if self.recorders.len() == MAX_DORMANT {
                break;
            }
            if self.recorders.contains_key(&id)
                || self.inventoried && !self.changed_inputs.contains(&id)
                || !input.corked
                || input.program.sink != monitor.sink
            {
                continue;
            }
            let Some(client) = input.client else { continue };
            self.recorders.insert(
                id,
                Dormant {
                    binding: input.program,
                    client,
                    state: DormantState::Corked,
                    expires: Some(now + allowance),
                    awake_until: Some(now + ACTIVE_ALLOWANCE + IDLE_ALLOWANCE),
                    cut: Cut::new(now_ns),
                    tap: None,
                },
            );
        }
        self.changed_inputs.clear();
        self.inventoried = true;
    }

    pub(super) fn prepare(
        &mut self,
        pulse: &Pulse,
        device: &Device,
        monitor: Monitor,
        session: &Session,
        now: Instant,
        now_ns: u64,
    ) {
        let allowance = self.allowance();
        self.recorders.retain(|&id, dormant| {
            let suspended = dormant
                .tap
                .as_ref()
                .and_then(|tap| tap.sound.as_ref())
                .is_some_and(|sound| {
                    sound.stream.get_state() == State::Ready
                        && sound.stream.is_suspended().ok() == Some(true)
                });
            if !dormant.within_allowance(suspended, now, allowance) {
                return false;
            }
            if dormant.state == DormantState::Checking {
                return true;
            }
            if dormant.tap.is_none() {
                if dormant.state != DormantState::Corked {
                    return false;
                }
                let Ok(mut tap) = Tap::connect(pulse, now) else {
                    return false;
                };
                tap.cut.arm(dormant.cut);
                dormant.tap = Some(tap);
            }
            let tap = dormant.tap.as_mut().unwrap();
            if tap.cut.needs_renewal(now_ns)
                && tap
                    .sound
                    .as_ref()
                    .is_some_and(|sound| sound.stream.get_state() == State::Ready)
            {
                if dormant.state != DormantState::Corked || !tap.renew_recording(now) {
                    return false;
                }
            }
            if suspended {
                return true;
            }
            match tap.ready(device, monitor.source, id, now, now_ns, false, |_| false) {
                Ok(Some((sound, _, cut, _))) => clear_dormant_silence(
                    sound,
                    cut,
                    session,
                    dormant.state == DormantState::Uncorked,
                ),
                Ok(None) => true,
                Err(_) => false,
            }
        });
    }

    pub(super) fn take(&mut self, id: u32) -> Option<Tap> {
        let dormant = self.recorders.remove(&id)?;
        let tap = dormant.tap?;
        let sound = tap.sound.as_ref()?;
        (dormant.state == DormantState::Uncorked
            && sound.stream.get_state() == State::Ready
            && sound.stream.get_monitor_stream() == Some(id))
        .then_some(tap)
    }
}

// A corked direct stream on an active Pulse sink receives zeros. Leave the
// first fragment containing any signal in its bounded native queue until a
// fresh inventory admits the same program on the selected output.
fn clear_dormant_silence(
    sound: &mut SoundStream,
    cut: &mut RecordingGuard,
    session: &Session,
    promoting: bool,
) -> bool {
    let available = sound.stream.readable_size().unwrap_or(0);
    if available == 0 || !promoting && !cut.awaiting_clock() && available < CAPTURE_MAX_BYTES / 2 {
        return true;
    }
    sound
        .presentation
        .poll_scoped(&mut sound.stream, session, false);
    if cut.awaiting_clock() {
        sound.presentation.request_capture_clock(&mut sound.stream);
    }
    let mut remaining = available.min(CAPTURE_MAX_BYTES);
    while remaining > 0 {
        let base = cut
            .awaiting_clock()
            .then(|| sound.observe_capture_cursor())
            .flatten();
        let len = match sound.stream.peek() {
            Ok(PeekResult::Data(bytes)) if bytes.iter().all(|byte| *byte == 0) => bytes.len(),
            Ok(PeekResult::Hole(len)) => len,
            Ok(_) => break,
            Err(_) => return false,
        };
        if let Some(stamp) = base
            .and_then(|b| sound.presentation.capture_fragment(b))
            .and_then(|fragment| fragment.stamp(0))
        {
            cut.admit(Some(stamp), airbridge_core::monotonic_ns);
        }
        if len == 0 {
            return false;
        }
        remaining = remaining.saturating_sub(len);
        if sound.stream.discard().is_err() {
            return false;
        }
        sound.capture_cursor.discarded(len);
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn program(id: u32, corked: bool) -> ObservedProgram {
        ObservedProgram {
            program: Program {
                eligible: !corked,
                input: id,
                sink: 4,
                native: None,
                channels: 2,
            },
            client: Some(id + 10),
            uncorked: !corked,
            corked,
        }
    }

    #[test]
    fn native_recorders_and_pending_changes_stay_bounded_across_idle_inventories() {
        let monitor = Monitor { source: 6, sink: 4 };
        let now = Instant::now();
        let mut dormant = DormantRecorders::default();
        let inputs: BTreeMap<_, _> = (1..=1_000).map(|id| (id, program(id, true))).collect();
        dormant.inventory(monitor, &inputs, true, now, 1);
        assert_eq!(dormant.recorders.len(), MAX_DORMANT);
        dormant.revoke();
        dormant.inventory(monitor, &inputs, true, now, 2);
        assert!(
            dormant.recorders.is_empty(),
            "periodic inventory after expiry"
        );
        for &id in inputs.keys() {
            dormant.changed(id, InputChange::CheckRoute);
        }
        assert_eq!(dormant.changed_inputs.len(), MAX_DORMANT);
        dormant.inventory(monitor, &inputs, true, now, 3);
        assert_eq!(
            dormant.recorders.keys().copied().collect::<Vec<_>>(),
            [999, 1_000]
        );
        dormant.changed(999, InputChange::Removed);
        assert!(!dormant.recorders.contains_key(&999));
    }

    #[test]
    fn a_retained_recorder_gets_its_idle_allowance_after_the_final_client_corks() {
        let monitor = Monitor { source: 6, sink: 4 };
        let mut dormant = DormantRecorders::default();
        let now = Instant::now();
        let playing = BTreeMap::from([(1, program(1, true)), (2, program(2, false))]);
        let quiet = BTreeMap::from([(1, program(1, true)), (2, program(2, true))]);
        dormant.inventory(monitor, &playing, true, now, 1);
        assert_eq!(dormant.recorders[&1].expires, Some(now + ACTIVE_ALLOWANCE));
        let stopped = now + Duration::from_secs(1);
        dormant.inventory(monitor, &quiet, true, stopped, 2);
        assert_eq!(
            dormant.recorders[&1].expires,
            Some(stopped + IDLE_ALLOWANCE)
        );
        dormant.inventory(monitor, &quiet, true, stopped + Duration::from_secs(1), 3);
        assert_eq!(
            dormant.recorders[&1].expires,
            Some(stopped + IDLE_ALLOWANCE)
        );
    }

    #[test]
    fn only_observed_native_suspension_resets_the_continuous_work_limit() {
        let monitor = Monitor { source: 6, sink: 4 };
        let mut dormant = DormantRecorders::default();
        let now = Instant::now();
        let playing = BTreeMap::from([(1, program(1, true)), (2, program(2, false))]);
        let quiet = BTreeMap::from([(1, program(1, true)), (2, program(2, true))]);
        for seconds in 0..8 {
            let time = now + Duration::from_secs(seconds);
            let inputs = if seconds % 2 == 0 { &playing } else { &quiet };
            dormant.inventory(monitor, inputs, true, time, seconds);
            let allowance = dormant.allowance();
            assert!(dormant
                .recorders
                .get_mut(&1)
                .unwrap()
                .within_allowance(false, time, allowance));
        }
        let time = now + ACTIVE_ALLOWANCE + IDLE_ALLOWANCE;
        let parked = dormant.recorders.get_mut(&1).unwrap();
        assert!(!parked.within_allowance(false, time, IDLE_ALLOWANCE));
        assert!(parked.within_allowance(true, time, IDLE_ALLOWANCE));
        assert!(parked.within_allowance(false, time + Duration::from_secs(120), ACTIVE_ALLOWANCE));
    }

    #[test]
    fn an_uncork_requires_one_event_and_the_same_eligible_program_and_output() {
        let monitor = Monitor { source: 6, sink: 4 };
        let now = Instant::now();
        for change in 0..8 {
            let mut dormant = DormantRecorders::default();
            let id = 21;
            dormant.inventory(
                monitor,
                &BTreeMap::from([(id, program(id, true))]),
                true,
                now,
                1,
            );
            let mut playing = program(id, false);
            if change != 1 {
                dormant.changed(id, InputChange::CheckRoute);
            }
            match change {
                2 => playing.client = Some(1024),
                3 => playing.program.sink = 9,
                4 => playing.program.eligible = false, // muted or managed
                5 => dormant.changed(id, InputChange::CheckRoute),
                6 => playing.program.channels = 1,
                _ => {}
            }
            dormant.inventory(
                monitor,
                &BTreeMap::from([(id, playing)]),
                change != 7,
                now,
                2,
            );
            assert_eq!(
                dormant
                    .recorders
                    .get(&id)
                    .map(|p| p.state == DormantState::Uncorked),
                if change == 0 { Some(true) } else { None },
                "case {change}"
            );
        }
    }
}
