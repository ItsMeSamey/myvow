use super::*;
use airbridge_core::CaptureInterval;

pub(super) struct ObservedProgram {
    pub(super) client: Option<u32>,
    pub(super) uncorked: bool,
    pub(super) program: Program,
    pub(super) corked: bool,
}

#[derive(Default)]
pub(super) struct ProgramInterval {
    last: Option<(CaptureInterval, Instant)>,
    members: Vec<Program>,
    observed: Option<Disposition>,
    changed_members: Vec<u32>,
    completed: bool,
}

impl ProgramInterval {
    pub(super) fn armed(&self) -> bool {
        self.last.is_some()
    }

    // An interval sealed at verified gain can still be in the sender FIFO
    // when the next program wakes the output and triggers a new gain query.
    pub(super) fn retains_admitted_pcm(&self, gain_verified: bool) -> bool {
        self.completed || (gain_verified && self.armed() && self.changed_members.is_empty())
    }

    pub(super) fn clear(&mut self) {
        self.completed = false;
        self.last = None;
        self.members.clear();
        self.observed = None;
        self.changed_members.clear();
    }

    pub(super) fn revoke(&mut self, input: u32) {
        if self.members.iter().any(|p| p.input == input) {
            self.clear();
        }
    }

    pub(super) fn departed(&mut self, programs: &BTreeSet<NativeObject>) {
        // Corked/removed inputs may already be absent from program_nodes. The
        // admitted cohort, not today's eligible list, owns this final PCM.
        if self.members.iter().any(|member| {
            member.native.is_some_and(|native| programs.contains(&native))
        }) {
            self.clear();
        }
    }

    pub(super) fn changed(&mut self, input: u32, event: InputChange) {
        if !self.members.iter().any(|member| member.input == input) {
            return;
        }
        // Reuse, or a second event before revalidation, could conceal a move
        // or mute followed by removal. A single change can be a normal cork.
        if event == InputChange::Reopen || self.changed_members.contains(&input) {
            self.clear();
        } else {
            self.changed_members.push(input);
            self.observed = None;
        }
    }

    pub(super) fn admitted(
        &mut self,
        receipt: CaptureInterval,
        now: Instant,
        allowed: &BTreeSet<u32>,
        programs: &BTreeMap<u32, Program>,
    ) {
        // All chunks released by this dispatch use the same verified members.
        if self.last.is_none_or(|(_, at)| at != now) {
            self.members.clear();
            self.members
                .extend(allowed.iter().filter_map(|id| programs.get(id)).copied());
        }
        if self.members.is_empty() || self.members.len() != allowed.len() {
            self.clear();
            return;
        }
        self.completed = false;
        self.last = Some((receipt, now));
        self.observed = None;
        self.changed_members.clear();
    }

    // Only a complete, unfiltered server inventory can distinguish a stream
    // that disappeared from one that was muted, moved or temporarily excluded.
    // Return true to repeat a query that started before the last admitted PCM.
    pub(super) fn observe(
        &mut self,
        inputs: &BTreeMap<u32, ObservedProgram>,
        monitor: Monitor,
        started: Instant,
    ) -> bool {
        let Some((_, admitted)) = self.last else {
            return false;
        };
        let observation = disposition(&self.members, inputs, monitor);
        if started < admitted {
            return observation != Disposition::Playing;
        }
        self.changed_members.clear();
        if observation == Disposition::Revoked {
            self.clear();
        } else {
            self.observed = Some(observation);
        }
        false
    }

    pub(super) fn finish(&mut self) -> Option<CaptureInterval> {
        // A still-playing member on a definitively empty selected output has
        // left its approved route. An older inventory cannot settle either case.
        let ended = self.observed? == Disposition::Ended;
        let receipt = self.last.filter(|_| ended).map(|(receipt, _)| receipt);
        self.clear();
        self.completed = receipt.is_some();
        receipt
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Disposition {
    Playing,
    Ended,
    Revoked,
}

// An absent stream has left the server. A paused stream must still name
// the same output and identity.
fn disposition(
    members: &[Program],
    inputs: &BTreeMap<u32, ObservedProgram>,
    monitor: Monitor,
) -> Disposition {
    let mut disposition = Disposition::Ended;
    for old in members {
        let Some(input) = inputs.get(&old.input) else {
            continue;
        };
        let current = input.program;
        if current.native != old.native
            || current.channels != old.channels
            || current.sink != old.sink
        {
            return Disposition::Revoked;
        }
        if current.eligible {
            disposition = Disposition::Playing;
        } else if !input.corked || current.sink != monitor.sink {
            return Disposition::Revoked;
        }
    }
    disposition
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_last_cork_or_global_removal_ends_an_admitted_program_mix() {
        let monitor = Monitor { source: 5, sink: 4 };
        let first = Program {
            input: 11,
            native: Some(NativeObject { id: 7, serial: 38 }),
            eligible: true,
            channels: 2,
            sink: monitor.sink,
        };
        let other = Program { input: 12, ..first };
        let members = [first, other];
        let paused = Program {
            eligible: false,
            ..first
        };
        let mut inputs = BTreeMap::from([
            (
                first.input,
                ObservedProgram {
                    client: Some(1),
                    uncorked: false,
                    program: paused,
                    corked: true,
                },
            ),
            (
                other.input,
                ObservedProgram {
                    client: Some(1),
                    uncorked: false,
                    program: other,
                    corked: false,
                },
            ),
        ]);
        assert_eq!(
            disposition(&members, &inputs, monitor),
            Disposition::Playing
        );
        inputs.remove(&other.input);
        assert_eq!(disposition(&members, &inputs, monitor), Disposition::Ended);

        for (program, corked) in [
            (paused, false),                       // muted, managed or otherwise excluded
            (Program { sink: 8, ..paused }, true), // corked after a move
            (
                Program {
                    native: Some(NativeObject { id: 7, serial: 81 }),
                    ..paused
                },
                true,
            ),
            (
                Program {
                    channels: 1,
                    ..paused
                },
                true,
            ),
        ] {
            inputs.insert(first.input, ObservedProgram { client: Some(1), uncorked: !corked, program, corked });
            assert_eq!(
                disposition(&members, &inputs, monitor),
                Disposition::Revoked
            );
        }
        inputs.clear();
        assert_eq!(disposition(&members, &inputs, monitor), Disposition::Ended);
    }
    #[test]
    fn finishing_waits_for_fresh_inventory_and_consumes_only_one_current_receipt() {
        use airbridge_core::{Config, Mode, PairingKey};

        let key = PairingKey::generate().unwrap();
        let bind = "127.0.0.1:0".parse().unwrap();
        let sender = Session::start(Config {
            bind,
            mode: Mode::Host,
            key: key.clone(),
        })
        .unwrap();
        let _peer = Session::start(Config {
            bind,
            mode: Mode::Join(sender.local_addr()),
            key,
        })
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !sender.has_authenticated_peer() {
            assert!(
                Instant::now() < deadline,
                "loopback peer did not authenticate"
            );
            thread::sleep(Duration::from_millis(1));
        }

        let monitor = Monitor { source: 5, sink: 4 };
        let member = Program {
            input: 11,
            sink: monitor.sink,
            channels: 2,
            native: None,
            eligible: true,
        };
        let allowed = BTreeSet::from([member.input]);
        let programs = BTreeMap::from([(member.input, member)]);
        let now = Instant::now();
        let mut interval = ProgramInterval::default();
        let admit = |interval: &mut ProgramInterval| {
            let (written, receipt) = sender.push_capture_interval(&[9, 0], None);
            assert_eq!(written, 2);
            interval.admitted(receipt.unwrap(), now, &allowed, &programs);
        };
        let absent = BTreeMap::new();

        admit(&mut interval);
        interval.changed(member.input, InputChange::Removed);
        assert!(interval.observe(&absent, monitor, now - Duration::from_millis(1)));
        assert!(interval.finish().is_none());
        assert!(interval.armed());
        assert!(!interval.observe(&absent, monitor, now));
        assert!(interval.finish().is_some());
        assert!(interval.finish().is_none());

        admit(&mut interval);
        interval.changed(member.input, InputChange::CheckRoute);
        interval.changed(member.input, InputChange::Removed);
        assert!(!interval.armed());
        assert!(!interval.observe(&absent, monitor, now));
        assert!(interval.finish().is_none());
    }
}
