use super::*;
use crate::receive_burst::{Control, Kind, Observer, ReceiveBurst, ReceiveBurstAuthorization};
use crate::{Config, Mode, PairingKey, Peer, Session, CHANNELS};
use std::sync::Arc;
use std::time::Duration;

const ROUTE: u64 = 9;
const FRAMES: usize = 192;
const TIME_MASK: u64 = (1 << 20) - 1;

struct Fixture {
    session: Session,
    observer: Observer,
    epoch: Instant,
}

impl Fixture {
    fn new() -> Self {
        let mut session = Session::start(Config {
            bind: "127.0.0.1:0".parse().unwrap(), mode: Mode::Host,
            key: PairingKey::generate().unwrap(),
        }).unwrap();
        session.shutdown();
        // Exercise the normal playback path with autonomous packet intake stopped.
        // Place pre-roll in the past so the fixture never waits on wall time.
        let epoch = Instant::now() - Duration::from_millis(550);
        let process_start_ns = crate::monotonic_ns().checked_sub(550_000_000).unwrap();
        let shared = Arc::get_mut(&mut session.inner).expect("workers joined");
        shared.start = epoch;
        shared.receive_burst = Control::new(epoch);
        shared.stopped.store(false, Release);
        shared.set_peer(Some(Peer { addr: "127.0.0.1:9909".parse().unwrap(), epoch: [1; 16] }));
        session.set_burst_output_route(ROUTE, false);
        let authorization = ReceiveBurstAuthorization {
            process_start_ms: 1_700_000_000_000,
            process_start_ns,
            audio_session: 4,
            expires_monotonic_ns: process_start_ns + 120_000_000_000,
            scope: session.receive_burst_scope().unwrap(),
        };
        assert!(session.inner.receive_burst.arm(authorization, Some(epoch + Duration::from_secs(120))));
        let mut observer = Observer::default();
        observer.begin(&session.inner.receive_burst, epoch, epoch, true).unwrap();
        Self { session, observer, epoch }
    }

    fn callback(&self) -> RenderObservation {
        self.session.pull_playback_timed_for_output(&mut [0; FRAMES * CHANNELS], ROUTE);
        let control = &self.session.inner.receive_burst;
        let probe = &control.render;
        let index = probe.issued.load(Acquire);
        probe.ring.get().unwrap()[index as usize % CAPACITY]
            .load(control.generation(), index)
            .expect("completed callback in the armed scope")
    }

    fn starve(&self) -> RenderObservation {
        // Leave 64 stereo frames for the sixth 192-frame hardware pull.
        let pcm = [700; (5 * FRAMES + 64) * CHANNELS];
        assert_eq!(self.session.inner.enqueue_playback(&pcm), pcm.len());
        for _ in 0..5 {
            assert_eq!(self.callback().scalars.delivered_frames, FRAMES as u64);
        }
        let partial = self.callback();
        assert!(partial.scalars.delivered_frames > 0 && partial.scalars.delivered_frames < FRAMES as u64);
        assert!(!partial.scalars.initial_prime);
        assert_eq!(self.session.stats().playback_underruns, 1);
        partial
    }

    fn original(&mut self, decision: Instant, sequence: u64, signal: bool) {
        self.observer.arrival(decision - Duration::from_millis(2), sequence, 1, 1, Kind::Accept, false);
        self.begin_poll(decision);
        self.observer.decision(decision, decision, sequence, (1, 1), Kind::Original, signal, || None);
        self.observer.finish(decision, false, &self.session.inner.receive_burst);
    }

    fn begin_poll(&mut self, now: Instant) {
        let shared = &self.session.inner;
        let control = &shared.receive_burst;
        if let Some(ordinal) = self.observer.begin(control, self.epoch, now, true) {
            self.observer.observe_poll(control, now, ordinal, || {
                let read = shared.playback.read_cursor() as u64;
                PollScalars {
                    observed_us: (now - self.epoch).as_micros() as u64,
                    read_before: read,
                    read_after: read,
                    write: shared.playback.write_cursor() as u64,
                    floor: shared.playback_floor.load(Acquire) as u64,
                    consuming: false,
                    recovery_frames: shared.playout.recovery_frames() as u64,
                }
            });
        }
    }

    fn poll(&mut self, now: Instant) {
        self.begin_poll(now);
        self.observer.finish(now, false, &self.session.inner.receive_burst);
    }

    fn before(&mut self, at: Instant, signal: bool) {
        self.original(at - Duration::from_millis(15), 70, signal);
        self.original(at - Duration::from_millis(5), 71, signal);
    }

    fn collect(&mut self, at: Instant) -> Option<ReceiveBurst> {
        self.poll(at + Duration::from_millis(450));
        self.session.inner.receive_burst.take()
    }
}

pub(super) fn clean_output_burst() -> ReceiveBurst {
    let mut f = Fixture::new();
    let short = f.starve();
    let at = f.epoch + Duration::from_micros(short.entered_us);
    // Replay on-time originals around the actual callback entry. The receiver
    // next observes the incident after the short hardware pull has returned.
    f.before(at, true);
    f.poll(at + Duration::from_millis(2));
    f.original(at + Duration::from_millis(5), 72, true);
    f.poll(at + Duration::from_millis(12));
    let burst = f.collect(at).expect("playback starvation on a clean link must produce an incident");
    assert_eq!(burst.trigger, at);
    assert_eq!(burst.route, ROUTE);
    assert_eq!(burst.repair, Default::default());
    let trigger = burst.words[burst.trigger_index];
    assert_eq!((trigger >> 20) & 15, 10);
    assert_eq!(trigger & TIME_MASK, 400_000);
    assert_eq!((trigger >> 24) & 1023, 1023);
    assert!(burst.words.windows(2).all(|pair| (pair[0] & TIME_MASK) <= (pair[1] & TIME_MASK)));
    assert!(burst.words.iter().all(|word| matches!((word >> 20) & 15, 0 | 1 | 4 | 10)));
    let companion = burst.render.as_ref().expect("callback companion");
    assert_eq!(companion.trigger_us, short.entered_us);
    assert!(companion.rows.contains(&short));

    let network = at + Duration::from_secs(2);
    f.poll(network - Duration::from_millis(10));
    f.observer.arrival(network, 150, 1, 1, Kind::Late, false);
    let second = f.collect(network).expect("later transport incident retains its allowance");
    assert_eq!(second.trigger, network);
    assert_eq!((second.words[second.trigger_index] >> 20) & 15, Kind::Late as u64);
    burst
}

#[test]
fn on_time_originals_and_a_short_android_callback_capture_the_output_incident() {
    clean_output_burst();
}

#[test]
fn finite_sounds_silence_and_delayed_restarts_do_not_claim_packet_continuity() {
    for (before, successor) in [
        (true, None), (true, Some((5, 72, false))),
        (false, Some((5, 72, true))), (true, Some((5, 76, true))),
        (true, Some((95, 72, true))),
    ] {
        let mut f = Fixture::new();
        let short = f.starve();
        let at = f.epoch + Duration::from_micros(short.entered_us);
        f.before(at, before);
        f.poll(at + Duration::from_millis(2));
        if let Some((ms, sequence, signal)) = successor {
            let received = at + Duration::from_millis(ms);
            f.original(received, sequence, signal);
            f.poll(received + Duration::from_millis(1));
        }
        assert!(f.collect(at).is_none(), "before={before}, successor={successor:?}");
    }
}

#[test]
fn startup_silence_and_replaced_routes_do_not_trigger_an_output_incident() {
    enum Case { InitialPrime, Healthy, Replaced }
    for case in [Case::InitialPrime, Case::Healthy, Case::Replaced] {
        let mut f = Fixture::new();
        let observation = match case {
            Case::InitialPrime => {
                let opening = f.callback();
                assert!(opening.scalars.initial_prime);
                opening
            }
            Case::Healthy => {
                let pcm = [100; crate::codec::MAX_SAMPLES];
                assert_eq!(f.session.inner.enqueue_playback(&pcm), pcm.len());
                let row = f.callback();
                assert_eq!(row.scalars.delivered_frames, FRAMES as u64);
                row
            }
            Case::Replaced => f.starve(),
        };
        let at = f.epoch + Duration::from_micros(observation.entered_us);
        f.before(at, true);
        if matches!(case, Case::Replaced) {
            f.session.set_burst_output_route(ROUTE + 1, false);
        }
        f.poll(at + Duration::from_millis(2));
        f.original(at + Duration::from_millis(5), 72, true);
        f.poll(at + Duration::from_millis(12));
        assert!(f.collect(at).is_none());
    }
}

#[test]
fn overlapping_transport_gap_has_priority_over_a_render_shortfall() {
    let mut f = Fixture::new();
    let short = f.starve();
    let at = f.epoch + Duration::from_micros(short.entered_us);
    f.before(at, true);
    f.poll(at + Duration::from_millis(2));
    f.original(at + Duration::from_millis(5), 72, true);
    let network = at + Duration::from_millis(21);
    f.observer.arrival(network, 73, 1, 1, Kind::Late, false);
    f.poll(network + Duration::from_millis(1));
    let burst = f.collect(network).expect("overlapping transport incident");
    assert_eq!(burst.trigger, network);
    assert_eq!((burst.words[burst.trigger_index] >> 20) & 15, Kind::Late as u64);
    assert!(f.session.inner.receive_burst.take().is_none());
}
