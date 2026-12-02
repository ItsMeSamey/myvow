//! Serial Session replay of directional return-path loss.
use super::*;
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;

const GAP_START: u64 = 1_200;
const GAP_END: u64 = GAP_START + 3_500;
const FINISH: u64 = 5_800;
const INGRESS_MS: u64 = 5;
const CALLBACK_FRAMES: usize = 192;

struct Sealed {
    at: u64,
    kind: Kind,
    bytes: Vec<u8>,
}

#[derive(Default)]
struct Hooks {
    at: Option<Instant>,
    endpoints: Vec<Arc<Shared>>,
    sent: Vec<(usize, Kind, Vec<u8>)>,
    wake: bool,
}
thread_local! {
    static HOOKS: RefCell<Option<Hooks>> = const { RefCell::new(None) };
}

pub(crate) fn control_time() -> Option<Instant> {
    HOOKS.with(|slot| slot.borrow().as_ref()?.at)
}

pub(crate) fn reverse_handoff(s: &Shared, kind: Kind, packet: &[u8]) -> Option<io::Result<usize>> {
    HOOKS.with(|slot| {
        let mut slot = slot.borrow_mut();
        let hooks = slot.as_mut()?;
        let index = hooks
            .endpoints
            .iter()
            .position(|endpoint| std::ptr::eq(endpoint.as_ref(), s))?;
        hooks.at?;
        hooks.sent.push((index, kind, packet.to_vec()));
        Some(Ok(packet.len()))
    })
}

pub(crate) fn sender_wake(s: &Shared) {
    HOOKS.with(|slot| {
        let mut slot = slot.borrow_mut();
        if let Some(hooks) = slot.as_mut() {
            if hooks.at.is_some()
                && hooks
                    .endpoints
                    .first()
                    .is_some_and(|tx| std::ptr::eq(tx.as_ref(), s))
            {
                hooks.wake = true;
            }
        }
    });
}

fn at_time<T>(at: Instant, f: impl FnOnce() -> T) -> T {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            HOOKS.with(|slot| slot.borrow_mut().as_mut().unwrap().at = None);
        }
    }
    HOOKS.with(|slot| assert!(slot.borrow_mut().as_mut().unwrap().at.replace(at).is_none()));
    let _reset = Reset;
    f()
}

pub(crate) fn with_control_clock<T>(at: Instant, f: impl FnOnce() -> T) -> T {
    struct Reset(Option<Hooks>);
    impl Drop for Reset {
        fn drop(&mut self) {
            HOOKS.with(|slot| *slot.borrow_mut() = self.0.take());
        }
    }

    let prior = HOOKS.with(|slot| slot.borrow_mut().replace(Hooks::default()));
    let _reset = Reset(prior);
    at_time(at, f)
}

fn seal(s: &Shared, kind: Kind, body: &[u8]) -> Vec<u8> {
    let mut packet = [0; wire::MAX_WIRE_FRAME];
    s.wire.seal(kind, body, &mut packet).unwrap().to_vec()
}

fn bound(from: &Session, to: &Session, at: Instant) -> Receiver {
    let mut first = seal(&from.inner, Kind::Hello, &[]);
    let first = to.inner.wire.open(&mut first).unwrap();
    let mut receiver = Receiver {
        activity: ReceiveActivity::default(),
        peer: None,
        pending: None,
        last_seen: at,
        replay: ReplayWindow::default(),
        first_counter: 0,
        latest_bound_counter: 0,
        expired_peer: None,
        feedback_counter: 0,
        opus: codec::Playback::new(codec::PrimaryDecoder::new().unwrap(), at)
            .with_protection_floor(to.inner.preferences.policy().protection.strength()),
        quality: quality::QualitySample::default(),
        returns: Default::default(),
    };
    to.inner.stopped.store(false, Ordering::Release);
    let peer = Peer {
        addr: from.local_addr(),
        epoch: first.epoch,
    };
    at_time(at, || {
        receiver.connect(&to.inner, peer, first.nonce_sequence, || {})
    });
    receiver
}

fn player() -> MediaPlayer {
    MediaPlayer {
        id: 9,
        name: "Directional replay".into(),
        title: Some("Continuity".into()),
        artist: None,
        playback: MediaPlayback::Paused,
        can_play: true,
        can_pause: true,
        can_next: false,
        can_previous: false,
        can_seek_backward: false,
        can_seek_forward: false,
        can_rewind: false,
        can_fast_forward: false,
        position_ms: None,
        duration_ms: None,
        seek_token: None,
    }
}

const MARKERS: [(u64, [f64; 2]); 3] = [
    (4_230, [877.0, 1331.0]),
    (4_390, [1229.0, 719.0]),
    (4_550, [643.0, 1579.0]),
];

fn capture(slot: u64) -> [i16; codec::FRAME_SAMPLES] {
    let frequencies = MARKERS
        .iter()
        .find(|(begin, _)| (*begin..*begin + 90).contains(&slot))
        .map_or([401.0, 563.0], |(_, frequencies)| *frequencies);
    std::array::from_fn(|i| {
        let frame = slot as usize * SAMPLE_RATE as usize / 1000 + i / CHANNELS;
        let angle =
            frame as f64 * frequencies[i % CHANNELS] * std::f64::consts::TAU / SAMPLE_RATE as f64;
        (angle.sin() * 10_000.0) as i16
    })
}

struct Callback {
    at: u64,
    route: u64,
    supplied: usize,
    pcm: [i16; CALLBACK_FRAMES * CHANNELS],
}

fn tone_fraction(samples: &[i16], lane: usize, frequency: f64) -> f64 {
    let mut energy = 0.0;
    let mut real = 0.0;
    let mut imag = 0.0;
    let samples = samples.chunks_exact(CHANNELS);
    let n = samples.len() as f64;
    for (i, stereo) in samples.enumerate() {
        let sample = f64::from(stereo[lane]);
        let angle = i as f64 * frequency * std::f64::consts::TAU / SAMPLE_RATE as f64;
        energy += sample * sample;
        real += sample * angle.cos();
        imag += sample * angle.sin();
    }
    if energy > 0.0 {
        2.0 * (real * real + imag * imag) / (n * energy)
    } else {
        0.0
    }
}

fn marker_count(callbacks: &[Callback], route: u64) -> usize {
    MARKERS
        .into_iter()
        .filter(|&(capture_at, frequencies)| {
            callbacks.windows(5).any(|window| {
                (capture_at + 25..capture_at + 110).contains(&window[0].at)
                    && window.iter().enumerate().all(|(i, cb)| {
                        cb.route == route
                            && cb.supplied == CALLBACK_FRAMES * CHANNELS
                            && cb.at == window[0].at + 4 * i as u64
                    })
                    && {
                        let pcm: Vec<_> = window
                            .iter()
                            .flat_map(|cb| cb.pcm.iter().copied())
                            .collect();
                        frequencies
                            .iter()
                            .enumerate()
                            .all(|(lane, hz)| tone_fraction(&pcm, lane, *hz) > 0.55)
                    }
            })
        })
        .count()
}

#[derive(Clone, Copy, Debug)]
enum Network {
    ReverseGap,
    SustainedReverse,
    BothDirections,
    SilentForward,
    ControlOnly,
    SameSocketContinuation,
}

struct Trace {
    callbacks: Vec<Callback>,
    peer_at_start: Option<Peer>,
    tx_generation: u64,
    route: u64,
    samples: Vec<(u64, bool, bool, u64, u64, bool)>,
    pings: Vec<(u64, [u8; 8])>,
    pongs: Vec<(u64, [u8; 8])>,
    actual_codec: Option<SendCodec>,
    delivered_returns: Vec<(u64, Kind)>,
    last_pre_gap_receipt: Option<u64>,
    command_claims: Vec<(u64, u64)>,
    command_results: Vec<(u64, MediaActionStatus)>,
    rtt_exposed: Vec<u64>,
    recovery_hellos: Vec<u64>,
    recovery_primaries: Vec<u64>,
}

fn deliver(
    receiver: &mut Receiver,
    s: &Shared,
    peer: SocketAddr,
    origin: Instant,
    mut packet: Sealed,
) -> Option<[u8; 8]> {
    let at = origin + Duration::from_millis(packet.at);
    let frame = s.wire.open(&mut packet.bytes).unwrap();
    assert_eq!(frame.kind, packet.kind);
    let echo = matches!(frame.kind, Kind::Ping | Kind::Pong)
        .then(|| frame.payload[..8].try_into().unwrap());
    at_time(at, || {
        receiver.handle_received(s, peer, frame, EvidenceTime::model(at), Some(at))
    });
    echo
}

fn run(codec: SendCodec, legacy: bool, network: Network) -> Trace {
    let local = SocketAddr::from(([127, 0, 0, 1], 0));
    let key = PairingKey::generate().unwrap();
    let rx = Session::start(Config {
        bind: local,
        mode: Mode::Host,
        key: key.clone(),
    })
    .unwrap();
    rx.shutdown();
    let tx = Session::start(Config {
        bind: local,
        mode: Mode::Join(rx.local_addr()),
        key,
    })
    .unwrap();
    tx.shutdown();
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            HOOKS.with(|slot| {
                slot.borrow_mut().take();
            });
        }
    }
    HOOKS.with(|slot| {
        assert!(slot
            .borrow_mut()
            .replace(Hooks {
                endpoints: vec![tx.inner.clone(), rx.inner.clone()],
                ..Hooks::default()
            })
            .is_none())
    });
    let _reset = Reset;
    let s = &tx.inner;
    let r = &rx.inner;
    if legacy {
        s.return_path.legacy();
    }
    if matches!(network, Network::SameSocketContinuation) {
        tx.enable_same_socket_continuation();
    }
    let origin = Instant::now();
    let mut reverse = bound(&rx, &tx, origin);
    let mut forward = bound(&tx, &rx, origin);
    let peer_at_start = reverse.peer;
    let tx_generation = s.audio_evidence.link_generation.load(Ordering::Acquire);
    let route = r.playout.recovery_epoch();
    tx.set_send_codec_preference(SendCodecPreference {
        codec,
        lc3_channels: SendChannels::Stereo,
        opus_channels: SendChannels::Stereo,
        ..SendCodecPreference::default()
    })
    .unwrap();
    at_time(origin, || rx.publish_media(vec![player()]).unwrap());
    let mut trace = Trace {
        callbacks: Vec::new(),
        peer_at_start,
        tx_generation,
        route,
        samples: Vec::new(),
        pings: Vec::new(),
        pongs: Vec::new(),
        actual_codec: None,
        delivered_returns: Vec::new(),
        last_pre_gap_receipt: None,
        command_claims: Vec::new(),
        command_results: Vec::new(),
        rtt_exposed: Vec::new(),
        recovery_hellos: Vec::new(),
        recovery_primaries: Vec::new(),
    };
    let queues = RefCell::new([VecDeque::<Sealed>::new(), VecDeque::<Sealed>::new()]);
    let now = Cell::new(Duration::ZERO);
    let time = |ms| origin + Duration::from_millis(ms);
    let recovery_hellos = RefCell::new(Vec::new());
    let recovery_primaries = RefCell::new(Vec::new());
    let admit = |side: usize, at: u64, kind: Kind, bytes| {
        let blackout = at >= GAP_START && (!matches!(network, Network::ReverseGap) || at < GAP_END);
        let terminal_control =
            side == 1 && kind == Kind::MediaAck && matches!(network, Network::ControlOnly);
        if terminal_control
            || !(blackout && (side == 1 || matches!(network, Network::BothDirections)))
        {
            queues.borrow_mut()[side].push_back(Sealed {
                at: at + INGRESS_MS,
                kind,
                bytes,
            });
        }
    };
    let send = |addr, kind, body: &[u8]| {
        assert_eq!(addr, rx.local_addr());
        let elapsed = now.get().as_nanos().div_ceil(1_000_000);
        if s.return_path.recovering(tx_generation) {
            match kind {
                Kind::Hello => recovery_hellos.borrow_mut().push(elapsed as u64),
                Kind::Lc3Audio | Kind::AfterSilence => recovery_primaries.borrow_mut().push(elapsed as u64),
                Kind::Lc3Repeat | Kind::AfterSilenceRepeat => {
                    panic!("unconfirmed same-socket recovery must send primary only")
                }
                _ => {}
            }
        }
        admit(0, elapsed as u64, kind, seal(s, kind, body));
        true
    };
    let mut stale_pong = None;
    let control_times = [4_220, 4_840, 5_420];
    let mut command_status = MediaActionStatus::Idle;
    let last_pre_gap_receipt = Cell::new(None::<u64>);
    let final_command_receipt = Cell::new(None::<u64>);
    let mut applied_commands = 0;
    let end_tick = if matches!(network, Network::ControlOnly | Network::SameSocketContinuation) {
        8_600
    } else {
        FINISH
    };
    let expected_cutoff = || match network {
        Network::ReverseGap if !legacy => None,
        Network::ReverseGap | Network::SilentForward => {
            last_pre_gap_receipt.get().map(|at| at + 3_000)
        }
        Network::SustainedReverse | Network::BothDirections => {
            last_pre_gap_receipt.get().map(|at| at + 4_050)
        }
        Network::SameSocketContinuation => last_pre_gap_receipt.get().map(|at| at + 7_350),
        Network::ControlOnly => final_command_receipt.get().map(|at| at + 3_000),
    };
    let mut step = |tick| {
        let at = time(tick);
        if tick == 4_250 && matches!(network, Network::SustainedReverse) {
            let bytes = stale_pong.clone().expect("pre-gap authentic Pong");
            deliver(
                &mut reverse,
                s,
                rx.local_addr(),
                origin,
                Sealed {
                    at: tick,
                    kind: Kind::Pong,
                    bytes,
                },
            );
        }
        for side in 0..2 {
            loop {
                let packet = {
                    let mut queues = queues.borrow_mut();
                    let queue = &mut queues[side];
                    if queue.front().is_none_or(|p| p.at > tick) {
                        break;
                    }
                    queue.pop_front().unwrap()
                };
                let kind = packet.kind;
                if side == 1 {
                    trace.delivered_returns.push((tick, kind));
                }
                if side == 1 && tick < GAP_START && kind == Kind::Pong {
                    stale_pong = Some(packet.bytes.clone());
                }
                let echoed = if side == 0 {
                    deliver(&mut forward, r, tx.local_addr(), origin, packet)
                } else {
                    let before = reverse.last_seen;
                    let echoed = deliver(&mut reverse, s, rx.local_addr(), origin, packet);
                    if tick < GAP_START + INGRESS_MS
                        && reverse.peer == peer_at_start
                        && reverse.last_seen == at
                        && reverse.last_seen > before
                    {
                        last_pre_gap_receipt.set(Some(tick));
                    }
                    echoed
                };
                if let Some(echo) = echoed {
                    if side == 0 && kind == Kind::Ping {
                        trace.pings.push((tick, echo));
                    }
                    if side == 1 && kind == Kind::Pong {
                        trace.pongs.push((tick, echo));
                    }
                }
            }
        }
        at_time(at, || {
            reverse.return_tick(s, EvidenceTime::model(at));
            forward.return_tick(r, EvidenceTime::model(at));
            reverse.schedule_opus(s, at);
            forward.schedule_opus(r, at);
            if matches!(network, Network::ControlOnly) {
                if control_times.contains(&tick) {
                    assert!(s.return_path.unconfirmed());
                    tx.request_media_action(9, MediaAction::Play).unwrap();
                    assert_eq!(tx.media_action_status(), MediaActionStatus::Pending);
                }
                for command in rx.take_media_controls() {
                    assert_eq!(command.player_id, 9);
                    assert_eq!(command.action, MediaAction::Play);
                    trace.command_claims.push((tick, command.request_id));
                    rx.complete_media_control(command.request_id, MediaControlResult::Applied);
                }
            }
            if tick == 0 || tick % 350 == 0 {
                if let Some(peer) = forward.peer {
                    r.send_heartbeat(
                        peer.addr,
                        None,
                        false,
                        Some(at),
                        || true,
                        |addr, kind, body| r.send(addr, kind, body),
                        r.audio_evidence.link_generation.load(Ordering::Acquire),
                    );
                }
            }
            if let Some(peer) = forward.peer {
                r.media
                    .transmit(peer.epoch, at, |kind, body| r.send(peer.addr, kind, body));
            }
        });
        for (side, kind, sealed) in
            HOOKS.with(|slot| std::mem::take(&mut slot.borrow_mut().as_mut().unwrap().sent))
        {
            admit(side, tick, kind, sealed);
        }
        if tick == GAP_START - 1 {
            trace.actual_codec = s
                .sent_encoding
                .lock()
                .unwrap()
                .as_ref()
                .map(|encoding| encoding.codec);
        }
        if tick % 4 == 1 {
            let mut pcm = [0; CALLBACK_FRAMES * CHANNELS];
            let supplied = rx.pull_playback(&mut pcm);
            trace.callbacks.push(Callback {
                at: tick,
                supplied,
                route: r.playout.recovery_epoch(),
                pcm,
            });
        }
        let stats = tx.stats();
        let status = tx.media_action_status();
        if status != command_status {
            if matches!(network, Network::ControlOnly) && status == MediaActionStatus::Applied {
                applied_commands += 1;
                if applied_commands == control_times.len() {
                    final_command_receipt.set(Some(tick));
                }
            }
            trace.command_results.push((tick, status));
            command_status = status;
        }
        if stats.rtt_ms.is_some() {
            trace.rtt_exposed.push(tick);
        }
        let same_peer = reverse.peer == peer_at_start && stats.peer == Some(rx.local_addr());
        let generation = s.audio_evidence.link_generation.load(Ordering::Acquire);
        let cutoff = expected_cutoff();
        if cutoff.is_none_or(|end| tick < end) {
            assert!(same_peer && generation == tx_generation,
                "early binding change: codec={codec:?} network={network:?} legacy={legacy} tick={tick} cutoff={cutoff:?} peer={:?} generation={generation}/{tx_generation}",
                stats.peer);
        } else if cutoff == Some(tick) {
            assert!(stats.peer.is_none() && generation != tx_generation,
                "old binding not retired at cutoff: codec={codec:?} network={network:?} legacy={legacy} tick={tick} peer={:?} generation={generation}/{tx_generation}",
                stats.peer);
        }

        let native = r.audio_evidence.original_frames.load(Ordering::Relaxed);
        let card_present = tx
            .remote_media()
            .players
            .iter()
            .any(|item| item.id == 9 && item.title.as_deref() == Some("Continuity"));
        trace.samples.push((
            tick,
            same_peer,
            stats.return_unconfirmed,
            generation,
            native,
            card_present,
        ));
    };
    let push = |slot| {
        let pcm = if slot >= GAP_START && matches!(network, Network::SilentForward) {
            [0; codec::FRAME_SAMPLES]
        } else {
            capture(slot)
        };
        if slot == GAP_START + 10 {
            let minimum = GAP_START - HEARTBEAT.as_millis() as u64;
            assert!(last_pre_gap_receipt.get().is_some_and(|at| at >= minimum),
                "missing final pre-gap return: codec={codec:?} network={network:?} legacy={legacy} tick={slot} last={:?}",
                last_pre_gap_receipt.get());
        }
        let cutoff = expected_cutoff();
        let before_peer = tx.stats().peer;
        let connected = s.connected.load(Ordering::Acquire);
        let accepted = at_time(origin + now.get(), || {
            tx.push_capture_with::<CHANNELS>(&pcm, || origin + now.get(), |_, _| {})
        });
        let context = || {
            format!(
            "codec={codec:?} network={network:?} legacy={legacy} capture_tick_ms={slot} worker={:?} cutoff={cutoff:?} peer={before_peer:?} connected={connected} source={} generation={} started_generation={tx_generation} capture_expired={} capture_queued_scalars={} callback_conflict_frames={}",
            now.get(), s.capture_source.load(Ordering::Acquire),
            s.audio_evidence.link_generation.load(Ordering::Acquire),
            s.capture_expired.load(Ordering::Acquire), s.capture.len(),
            s.audio_evidence.capture_callback_conflict_frames.load(Ordering::Acquire),
        )
        };
        if cutoff.is_some_and(|cutoff| slot >= cutoff) && before_peer.is_none() {
            assert!(
                !connected && accepted == 0,
                "retired capture admitted audio: {}",
                context()
            );
        } else {
            assert!(
                connected && before_peer.is_some() && accepted == pcm.len(),
                "expected full live capture, accepted={accepted}/{}: {}",
                pcm.len(),
                context()
            );
        }
    };
    step(0);
    push(0);
    let mut advanced = 0;
    let mut next_capture = 10;
    let mut zero_waits = 0;
    transmit_with_clock(
        s,
        codec::PrimaryEncoder::new().unwrap(),
        |addr, kind, body, allowed| {
            allowed.is_none_or(|scope| scope(AudioAttempt::First)) && send(addr, kind, body)
        },
        send,
        || origin + now.get(),
        |delay| {
            let previous = now.get();
            let elapsed = (previous + delay).min(Duration::from_millis(next_capture));
            let mut end = elapsed;
            while Duration::from_millis(advanced + 1) <= elapsed {
                advanced += 1;
                step(advanced);
                let woke = HOOKS
                    .with(|slot| std::mem::take(&mut slot.borrow_mut().as_mut().unwrap().wake));
                if woke {
                    end = Duration::from_millis(advanced);
                    break;
                }
            }
            if end == previous {
                zero_waits += 1;
                assert!(zero_waits <= 32, "ordinary TX did not settle at {end:?}");
            } else {
                zero_waits = 0;
            }
            now.set(end);
            if end == Duration::from_millis(next_capture) {
                if next_capture == end_tick {
                    s.stopped.store(true, Ordering::Release);
                } else {
                    push(next_capture);
                    next_capture += 10;
                }
            }
        },
        true,
    );
    trace.last_pre_gap_receipt = last_pre_gap_receipt.get();
    trace.recovery_hellos = recovery_hellos.into_inner();
    trace.recovery_primaries = recovery_primaries.into_inner();
    trace
}

#[test]
fn same_socket_continuation_keeps_primary_audio_and_paces_reauthentication_until_the_fixed_cutoff() {
    for codec in [SendCodec::Lc3, SendCodec::Opus] {
        let trace = run(codec, false, Network::SameSocketContinuation);
        let anchor = trace.last_pre_gap_receipt.unwrap();
        let starts = anchor + 4_050;
        let ends = anchor + 7_350;
        assert_eq!(trace.actual_codec, Some(codec));
        assert!(trace.recovery_primaries.len() >= 300);
        assert!(trace.recovery_primaries.iter().all(|&at| (starts..=ends).contains(&at)));
        assert!((21..=22).contains(&trace.recovery_hellos.len()));
        assert!(trace.recovery_hellos.windows(2).all(|pair| pair[1] - pair[0] >= 150));
        let mut held = trace.samples.iter().filter(|&&(at, ..)| (starts..ends).contains(&at));
        let first = held.next().unwrap();
        let last = held.next_back().unwrap();
        assert!(first.1 && first.2 && first.5 && last.1 && last.2 && last.5);
        assert!(last.4 - first.4 >= 280 * 480);
        assert!(!trace.rtt_exposed.iter().any(|at| (starts..ends).contains(at)));
        assert!(!trace.samples.iter().find(|&&(at, ..)| at == ends).unwrap().1);
    }
}

#[test]
fn reverse_blackout_preserves_bound_primary_audio_and_media_until_a_matching_return() {
    for codec in [SendCodec::Lc3, SendCodec::Opus] {
        let baseline = run(codec, true, Network::ReverseGap);
        let candidate = run(codec, false, Network::ReverseGap);
        assert_eq!(baseline.actual_codec, Some(codec));
        assert_eq!(candidate.actual_codec, Some(codec));
        assert!(baseline.peer_at_start.is_some() && candidate.peer_at_start.is_some());
        assert!(
            baseline
                .samples
                .iter()
                .any(|&(t, same, _, _, _, _)| { (4_100..GAP_END).contains(&t) && !same }),
            "legacy sender must expire during the gap"
        );
        assert!(candidate
            .samples
            .iter()
            .filter(|&&(at, ..)| (GAP_START..GAP_END).contains(&at))
            .all(|&(_, same, _, generation, _, media)| same
                && generation == candidate.tx_generation
                && media));
        assert!(candidate
            .samples
            .iter()
            .any(|&(at, _, unconfirmed, _, _, _)| {
                (4_100..GAP_END).contains(&at) && unconfirmed
            }));
        let guarded: Vec<_> = candidate
            .callbacks
            .iter()
            .filter(|cb| (4_150..GAP_END).contains(&cb.at))
            .collect();
        assert!(!guarded.is_empty());
        assert!(guarded.iter().all(|cb| {
            cb.route == candidate.route && cb.supplied == CALLBACK_FRAMES * CHANNELS
        }));
        assert_eq!(
            marker_count(&candidate.callbacks, candidate.route),
            MARKERS.len()
        );
        assert!(marker_count(&baseline.callbacks, baseline.route) < MARKERS.len());
        let native_before = candidate
            .samples
            .iter()
            .find(|&&(at, ..)| at == 4_250)
            .unwrap()
            .4;
        let native_after = candidate
            .samples
            .iter()
            .find(|&&(at, ..)| at == 4_650)
            .unwrap()
            .4;
        assert!(
            native_after - native_before >= 36 * 480,
            "new native audio should reach the real playback worker"
        );
        let cleared = candidate
            .samples
            .windows(2)
            .find(|pair| pair[1].0 >= GAP_END && pair[0].2 && !pair[1].2 && pair[1].1)
            .expect("return must be confirmed on the old binding")[1]
            .0;
        assert!(
            candidate.pongs.iter().any(|&(at, echo)| at == cleared
                && candidate
                    .pings
                    .iter()
                    .any(|&(issued, original)| issued < at && original == echo)),
            "clearing the warning requires a real matched probe return"
        );
    }
}

#[test]
fn reverse_probe_replay_cannot_clear_grace_and_sustained_loss_still_expires() {
    let trace = run(SendCodec::Lc3, false, Network::SustainedReverse);
    let replay = trace.samples.iter().find(|&&(at, ..)| at == 4_250).unwrap();
    assert!(
        replay.1 && replay.2,
        "old authentic Pong must not clear the unconfirmed return"
    );
    let last_ingress = trace.last_pre_gap_receipt.unwrap();
    assert!(last_ingress < GAP_START + INGRESS_MS);
    let cutoff = last_ingress + 4_050;
    let before = trace
        .samples
        .iter()
        .find(|&&(at, ..)| at == cutoff - 1)
        .unwrap();
    let retired = trace
        .samples
        .iter()
        .find(|&&(at, ..)| at == cutoff)
        .unwrap();
    assert!(before.1 && before.2);
    assert!(
        !retired.1,
        "continuous local primary writes must not slide the hard cutoff"
    );
}

#[test]
fn silence_cannot_arm_grace_and_two_way_loss_cannot_confirm_return() {
    let silent = run(SendCodec::Lc3, false, Network::SilentForward);
    assert!(!silent
        .samples
        .iter()
        .any(|&(_, _, warning, _, _, _)| warning));
    assert!(silent
        .samples
        .iter()
        .any(|&(at, same, _, _, _, _)| { (4_100..GAP_END).contains(&at) && !same }));
    let two_way = run(SendCodec::Lc3, false, Network::BothDirections);
    assert!(two_way
        .samples
        .iter()
        .any(|&(at, same, _, _, _, _)| at > GAP_END && !same));
    assert!(!two_way
        .samples
        .windows(2)
        .any(|pair| { pair[1].0 >= GAP_START && pair[0].2 && !pair[1].2 && pair[1].1 }));
}

#[test]
fn fresh_terminal_media_acks_keep_the_old_binding_and_spent_warning_through_probe_cutoff() {
    let trace = run(SendCodec::Lc3, false, Network::ControlOnly);
    let returns: Vec<_> = trace
        .delivered_returns
        .iter()
        .copied()
        .filter(|&(at, _)| at >= GAP_START + INGRESS_MS)
        .collect();
    assert_eq!(returns.len(), 3);
    assert!(returns.iter().all(|&(_, kind)| kind == Kind::MediaAck));
    let claimed: Vec<_> = trace
        .command_claims
        .iter()
        .map(|&(_, request)| request)
        .collect();
    assert_eq!(claimed.len(), 3);
    assert!(claimed.windows(2).all(|pair| pair[0] != pair[1]));
    let applied: Vec<_> = trace
        .command_results
        .iter()
        .filter_map(|&(at, status)| (status == MediaActionStatus::Applied).then_some(at))
        .collect();
    assert_eq!(
        applied,
        returns.iter().map(|&(at, _)| at).collect::<Vec<_>>()
    );
    let last_before_gap = trace.last_pre_gap_receipt.unwrap();
    let original_cutoff = last_before_gap + 4_050;
    assert!(applied[0] < original_cutoff && applied[2] > original_cutoff);
    let final_idle = applied[2] + 3_000;
    assert!(trace
        .samples
        .iter()
        .filter(|&&(at, ..)| (applied[0]..final_idle).contains(&at))
        .all(|&(_, same, spent, generation, _, media)| same
            && spent
            && generation == trace.tx_generation
            && media));
    assert!(!trace
        .rtt_exposed
        .iter()
        .any(|&at| (applied[0]..final_idle).contains(&at)));
    assert!(trace
        .samples
        .iter()
        .any(|&(at, same, ..)| at == final_idle && !same));
}
