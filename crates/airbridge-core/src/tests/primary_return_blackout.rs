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
    custody: Option<std::rc::Rc<RefCell<Custody>>>,
}
thread_local! {
    static HOOKS: RefCell<Option<Hooks>> = const { RefCell::new(None) };
}

thread_local! {
    static BEFORE_PLAYBACK_READ: RefCell<Option<Box<dyn FnOnce(&Shared)>>> = const { RefCell::new(None) };
}

pub(crate) fn on_before_playback_read(f: impl FnOnce(&Shared) + 'static) {
    BEFORE_PLAYBACK_READ.with(|slot| assert!(slot.borrow_mut().replace(Box::new(f)).is_none()));
}

pub(crate) fn before_playback_read(s: &Shared) {
    let hook = BEFORE_PLAYBACK_READ.with(|slot| slot.borrow_mut().take());
    if let Some(hook) = hook { hook(s); }
}

thread_local! {
    static EVIDENCE_TIME: Cell<Option<EvidenceTime>> = const { Cell::new(None) };
}

pub(crate) fn test_evidence_time() -> Option<EvidenceTime> {
    EVIDENCE_TIME.with(Cell::get)
}

pub(crate) fn with_evidence_time<T>(evidence: EvidenceTime, f: impl FnOnce() -> T) -> T {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            EVIDENCE_TIME.with(|state| state.set(None));
        }
    }
    EVIDENCE_TIME.with(|state| assert!(state.replace(Some(evidence)).is_none()));
    let _reset = Reset;
    f()
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum ConflictStage {
    Busy,
    Scoped,
}

thread_local! {
    static PLAYBACK_CONFLICT: RefCell<Option<(ConflictStage, Box<dyn FnOnce(&Shared)>)>> =
        const { RefCell::new(None) };
}

pub(crate) fn on_playback_conflict(stage: ConflictStage, f: impl FnOnce(&Shared) + 'static) {
    PLAYBACK_CONFLICT.with(|slot| assert!(slot.borrow_mut().replace((stage, Box::new(f))).is_none()));
}

pub(crate) fn playback_conflict(stage: ConflictStage, s: &Shared) {
    let hook = PLAYBACK_CONFLICT.with(|slot| {
        let mut slot = slot.borrow_mut();
        slot.take_if(|(expected, _)| *expected == stage)
    });
    if let Some((_, hook)) = hook { hook(s); }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PlaybackReadPath {
    NoRender,
    Priming,
    Ordinary,
    Buffered,
    PausedFraction,
    Learned,
    RecoverySplice,
}

// A raw load can be a probe, a cached value, or a tap later suppressed.
// Only the existing direct support hook on an accepted callback earns credit.
struct WatchedRead {
    ring: *const ring::SampleRing,
    ranges: Vec<std::ops::Range<usize>>,
    nominal_end: usize,
    nominal_loads: std::collections::BTreeSet<usize>,
    overlay_loads: std::collections::BTreeSet<usize>,
    extra_loads: std::collections::BTreeSet<usize>,
    cached_loads: std::collections::BTreeSet<usize>,
    path: PlaybackReadPath,
    source_frames: std::ops::Range<usize>,
    untouched_frames: std::ops::Range<usize>,
    buffered: Vec<BufferedContribution>,
}

struct BufferedContribution {
    input: usize,
    output: usize,
    value: i16,
}

thread_local! {
    static WATCHED_READ: RefCell<Option<WatchedRead>> = const { RefCell::new(None) };
}

pub(crate) fn observed_playback_path(path: PlaybackReadPath) {
    WATCHED_READ.with(|slot| {
        if let Some(read) = slot.borrow_mut().as_mut() {
            read.path = path;
        }
    });
}

pub(crate) fn observed_playback_smoothing(
    source_frames: std::ops::Range<usize>,
    untouched_frames: std::ops::Range<usize>,
) {
    WATCHED_READ.with(|slot| {
        if let Some(read) = slot.borrow_mut().as_mut() {
            read.source_frames = source_frames;
            read.untouched_frames = untouched_frames;
        }
    });
}

pub(crate) fn watching_playback_source(ring: &ring::SampleRing, cursor: Option<usize>) -> bool {
    WATCHED_READ.with(|slot| slot.borrow().as_ref().is_some_and(|read| {
        std::ptr::eq(read.ring, ring) && match cursor {
            Some(cursor) => cursor < read.nominal_end
                && read.ranges.iter().any(|range| range.contains(&cursor)),
            None => !read.ranges.is_empty(),
        }
    }))
}

pub(crate) fn observed_buffered_contribution(input: usize, output: usize, value: i16) {
    WATCHED_READ.with(|slot| {
        if let Some(read) = slot.borrow_mut().as_mut() {
            read.buffered.push(BufferedContribution { input, output, value });
        }
    });
}

pub(crate) fn observed_playback_operand(
    ring: &ring::SampleRing, cursor: usize, overlaid: bool, cached: bool,
) {
    WATCHED_READ.with(|slot| {
        let mut slot = slot.borrow_mut();
        let Some(read) = slot.as_mut() else { return; };
        if !std::ptr::eq(read.ring, ring)
            || !read.ranges.iter().any(|range| range.contains(&cursor))
        {
            return;
        }
        if overlaid {
            read.overlay_loads.insert(cursor);
        } else if cached {
            read.cached_loads.insert(cursor);
        } else if cursor >= read.nominal_end {
            read.extra_loads.insert(cursor);
        } else {
            read.nominal_loads.insert(cursor);
        }
    });
}

fn watch_playback<T>(
    ring: &ring::SampleRing, ranges: Vec<std::ops::Range<usize>>, f: impl FnOnce() -> T,
) -> (T, WatchedRead) {
    WATCHED_READ.with(|slot| {
        assert!(slot.borrow_mut().replace(WatchedRead {
            ring, ranges, nominal_end: ring.nominal_write_cursor(),
            nominal_loads: Default::default(), overlay_loads: Default::default(), extra_loads: Default::default(), cached_loads: Default::default(),
            path: PlaybackReadPath::NoRender, source_frames: 0..0,
            untouched_frames: 0..0, buffered: Vec::new(),
        }).is_none());
    });
    let output = f();
    let observed = WATCHED_READ.with(|slot| slot.borrow_mut().take().unwrap());
    (output, observed)
}

pub(crate) fn control_time() -> Option<Instant> {
    HOOKS.with(|slot| slot.borrow().as_ref()?.at)
}

// The fixture pairs exact synthetic input ranges with authenticated primary
// nonces, native output publications, and the callback's real FIFO support.
#[derive(Default)]
struct Custody {
    captured: Vec<std::ops::Range<u64>>,
    sent: Vec<PrimaryCustody>,
    admitted: Vec<(u64, u64)>,
    decoded: Vec<NativeCustody>,
    rendered: Vec<(u64, std::ops::Range<usize>)>,
    watched_ranges: Vec<std::ops::Range<usize>>,
    watched_reads: Vec<WatchedCallback>,
    host: Option<CommitCustody>,
    join: Option<CommitCustody>,
    reorder: Option<(u64, u64)>,
}

struct NativeCustody {
    sequence: u64,
    range: std::ops::Range<usize>,
    binding: u64,
    route: u64,
}

struct WatchedCallback {
    at: u64,
    read_before: usize,
    read_after: usize,
    write_before: usize,
    floor: usize,
    route: u64,
    supplied: usize,
    binding: u64,
    dropped: usize,
    exact_support: Vec<std::ops::Range<usize>>,
    buffered_support: Vec<usize>,
    callback_accepted: bool,
    observed: WatchedRead,
}

struct PrimaryCustody {
    at: u64,
    sequence: u64,
    nonce: u64,
    sealed_read: u64,
    handoff: Option<CaptureHandoff>,
    generation: u64,
}

struct CaptureHandoff {
    codec: SendCodec,
    input: std::ops::Range<u64>,
}

impl PrimaryCustody {
    fn input(&self) -> Option<&std::ops::Range<u64>> {
        self.handoff.as_ref().map(|handoff| &handoff.input).filter(|input| !input.is_empty())
    }
}

struct CommitCustody {
    at: u64,
    nonce: u64,
    capture: std::ops::Range<u64>,
    capture_after: u64,
    dropped_capture: u64,
    playback: std::ops::Range<usize>,
    new_floor: usize,
    old_generation: u64,
    new_generation: u64,
}

fn custody() -> Option<std::rc::Rc<RefCell<Custody>>> {
    HOOKS.with(|slot| slot.borrow().as_ref()?.custody.clone())
}

pub(crate) fn custody_primary_handoff(
    sequence: u64, start: usize, captured: usize, codec: SendCodec, flushing: bool, padded: bool,
) {
    let Some(custody) = custody() else { return; };
    let mut custody = custody.borrow_mut();
    let reordered = custody.reorder;
    let primary = custody.sent.last_mut().expect("the relay must have witnessed this handoff");
    let input = start as u64..(start + captured) as u64;
    let context = || format!(
        "at_ms={} codec={codec:?} generation={} sequence={sequence} nonce={} input={input:?} captured={captured} flushing={flushing} padded={padded}",
        primary.at, primary.generation, primary.nonce,
    );
    assert!(primary.handoff.is_none(), "handoff already matched: {}", context());
    assert_eq!(primary.sequence, sequence, "{}", context());
    assert_eq!(primary.sealed_read, input.end, "{}", context());
    assert!(!padded, "capture custody requires unpadded input: {}", context());
    if flushing {
        assert_eq!(captured, 0, "codec flush consumed capture: {}", context());
        assert_ne!(reordered, Some((sequence, primary.nonce)), "held source was a flush: {}", context());
    } else {
        assert_eq!(captured, codec::FRAME_SAMPLES, "capture custody requires a full native block: {}", context());
    }
    primary.handoff = Some(CaptureHandoff { codec, input });
}

#[cfg(feature = "receive-burst-diagnostics")]
pub(crate) fn custody_observing() -> bool {
    HOOKS.with(|slot| slot.borrow().as_ref().is_some_and(|hooks| hooks.custody.is_some()))
}

#[cfg(feature = "receive-burst-diagnostics")]
pub(crate) fn custody_publish(s: &Shared, cursor: usize, written: usize, source: Option<codec::DecodedSource>) {
    let Some(source) = source.filter(|source| source.arrival == 1 && source.decision == 1) else {
        return;
    };
    if written != codec::FRAME_SAMPLES {
        return;
    }
    HOOKS.with(|slot| {
        let slot = slot.borrow();
        let Some(hooks) = slot.as_ref() else { return; };
        if hooks.endpoints.get(1).is_some_and(|host| std::ptr::eq(host.as_ref(), s)) {
            if let Some(custody) = &hooks.custody {
                let mut custody = custody.borrow_mut();
                let range = cursor..cursor + written;
                if let Some(join) = &custody.join {
                    let matching = custody.sent.iter().filter(|sent| {
                        sent.sequence == source.sequence && sent.generation == join.new_generation
                    });
                    let mut matching = matching.filter_map(PrimaryCustody::input);
                    if matching.next().is_some_and(|input| join.capture.contains(&input.start))
                        && matching.next().is_none()
                    {
                        custody.watched_ranges.push(range.clone());
                    }
                }
                custody.decoded.push(NativeCustody {
                    sequence: source.sequence, range,
                    binding: s.audio_evidence.link_generation.load(Ordering::Acquire),
                    route: s.playout.recovery_epoch(),
                });
            }
        }
    });
}

fn primary_sequence(kind: Kind, body: &[u8]) -> Option<u64> {
    let audio = match kind {
        Kind::Lc3Audio => body,
        Kind::AfterSilence => silence_run::FollowingAudio::read(body)?.audio,
        #[cfg(feature = "audio-latency")]
        Kind::TaggedLc3 => &body[latency::TAG_BYTES..],
        _ => return None,
    };
    let word = u32::from_le_bytes(audio.get(..4)?.try_into().ok()?);
    Some(u64::from(word & codec::SEQUENCE_MASK))
}

fn sealed_nonce(bytes: &[u8]) -> u64 {
    u64::from_le_bytes(bytes[24..32].try_into().unwrap())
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
        established_retry: None,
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
    SameSocketReauthentication { reordered: bool },
    SameSocketPong,
}

impl Network {
    fn observes_custody(self) -> bool {
        matches!(self, Self::SameSocketReauthentication { .. } | Self::SameSocketPong)
    }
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
    custody: Option<Custody>,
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
    let source = custody().and_then(|_| primary_sequence(frame.kind, frame.payload));
    let nonce = frame.nonce_sequence;
    let received = s.received.load(Ordering::Relaxed);
    let echo = matches!(frame.kind, Kind::Ping | Kind::Pong)
        .then(|| frame.payload[..8].try_into().unwrap());
    at_time(at, || {
        receiver.handle_received(s, peer, frame, EvidenceTime::model(at), Some(at))
    });
    if let Some(sequence) = source {
        let host = HOOKS.with(|slot| slot.borrow().as_ref().unwrap().endpoints
            .get(1).is_some_and(|host| std::ptr::eq(host.as_ref(), s)));
        if host && s.received.load(Ordering::Relaxed) > received {
            custody().unwrap().borrow_mut().admitted.push((sequence, nonce));
        }
    }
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
    let custody_trace = network.observes_custody().then(|| std::rc::Rc::new(RefCell::new(Custody::default())));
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
                custody: custody_trace.clone(),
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
    if matches!(network, Network::SameSocketContinuation) || network.observes_custody() {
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
        custody: None,
    };
    let queues = RefCell::new([VecDeque::<Sealed>::new(), VecDeque::<Sealed>::new()]);
    let now = Cell::new(Duration::ZERO);
    let time = |ms| origin + Duration::from_millis(ms);
    let recovery_hellos = RefCell::new(Vec::new());
    let recovery_primaries = RefCell::new(Vec::new());
    const REAUTH_RELEASE: u64 = 5_500;
    let held_original = RefCell::new(None::<Sealed>);
    let held_once = Cell::new(false);
    let admit = |side: usize, at: u64, kind: Kind, bytes| {
        let blackout = at >= GAP_START && (!matches!(network, Network::ReverseGap) || at < GAP_END);
        let terminal_control =
            side == 1 && kind == Kind::MediaAck && matches!(network, Network::ControlOnly);
        let reauth_control = side == 1 && at >= REAUTH_RELEASE
            && matches!(network, Network::SameSocketReauthentication { .. })
            && matches!(kind, Kind::Challenge | Kind::Established);
        let pong_control = side == 1 && at >= REAUTH_RELEASE
            && matches!(network, Network::SameSocketPong) && kind == Kind::Pong;
        if terminal_control || reauth_control || pong_control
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
        let bytes = seal(s, kind, body);
        if let Some(sequence) = custody_trace.as_ref().and_then(|_| primary_sequence(kind, body)) {
            let nonce = sealed_nonce(&bytes);
            let mut custody = custody_trace.as_ref().unwrap().borrow_mut();
            custody.sent.push(PrimaryCustody {
                at: elapsed as u64,
                sequence,
                nonce,
                sealed_read: s.capture.read_position(),
                handoff: None,
                generation: s.audio_evidence.link_generation.load(Ordering::Acquire),
            });
            if matches!(network, Network::SameSocketReauthentication { reordered: true })
                && elapsed >= u128::from(REAUTH_RELEASE) && custody.host.is_none()
                && !held_once.replace(true)
            {
                *held_original.borrow_mut() = Some(Sealed { at: elapsed as u64, kind, bytes });
                custody.reorder = Some((sequence, nonce));
                return true;
            }
        }
        admit(0, elapsed as u64, kind, bytes);
        true
    };
    let mut stale_pong = None;
    let control_times = [4_220, 4_840, 5_420];
    let mut command_status = MediaActionStatus::Idle;
    let last_pre_gap_receipt = Cell::new(None::<u64>);
    let final_command_receipt = Cell::new(None::<u64>);
    let mut applied_commands = 0;
    let end_tick = if network.observes_custody() || matches!(network, Network::ControlOnly | Network::SameSocketContinuation) {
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
        Network::SameSocketReauthentication { .. } | Network::SameSocketPong => None,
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
                let commit = custody_trace.as_ref().and_then(|custody| {
                    let endpoint = match (side, kind) {
                        (0, Kind::Confirm) => r,
                        (1, Kind::Established | Kind::Pong)
                            if tick >= REAUTH_RELEASE && custody.borrow().join.is_none() =>
                        {
                            // Make unread program PCM nonvacuous at the Join
                            // commit. It belongs to the already-active source.
                            let pcm = capture(tick);
                            at_time(at, || {
                                let written = tx.push_capture_with::<CHANNELS>(&pcm, || at, |start, written| {
                                    custody.borrow_mut().captured.push(start as u64..(start + written) as u64);
                                });
                                assert_eq!(written, pcm.len());
                            });
                            s
                        }
                        _ => return None,
                    };
                    let floor = endpoint.playback_floor.load(Ordering::Acquire);
                    Some((endpoint, CommitCustody {
                        at: tick,
                        nonce: sealed_nonce(&packet.bytes),
                        capture: endpoint.capture.read_position()..endpoint.capture.write_position(),
                        capture_after: endpoint.capture.read_position(),
                        dropped_capture: endpoint.dropped_capture.load(Ordering::Acquire),
                        playback: endpoint.playback.read_cursor().max(floor)..endpoint.playback.write_cursor(),
                        new_floor: floor,
                        old_generation: endpoint.audio_evidence.link_generation.load(Ordering::Acquire),
                        new_generation: 0,
                    }))
                });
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
                if let Some((endpoint, mut commit)) = commit {
                    commit.capture_after = endpoint.capture.read_position();
                    commit.dropped_capture = endpoint.dropped_capture.load(Ordering::Acquire) - commit.dropped_capture;
                    commit.new_floor = endpoint.playback_floor.load(Ordering::Acquire);
                    commit.new_generation = endpoint.audio_evidence.link_generation.load(Ordering::Acquire);
                    let custody = custody_trace.as_ref().unwrap();
                    if side == 0 {
                        assert!(custody.borrow_mut().host.replace(commit).is_none());
                        if let Some(mut delayed) = held_original.borrow_mut().take() {
                            delayed.at = tick;
                            deliver(&mut forward, r, tx.local_addr(), origin, delayed);
                        }
                    } else {
                        assert!(custody.borrow_mut().join.replace(commit).is_none());
                    }
                }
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
            let observe = (REAUTH_RELEASE - 300..REAUTH_RELEASE + 1_100).contains(&tick);
            let supplied = if let Some(custody) = custody_trace.as_ref().filter(|_| observe) {
                let entry = r.playback.demand_callback_entry(CALLBACK_FRAMES);
                let read_before = r.playback.read_cursor();
                let write_before = r.playback.nominal_write_cursor();
                let floor = r.playback_floor.load(Ordering::Acquire);
                let route = r.playout.recovery_epoch();
                let binding = r.audio_evidence.link_generation.load(Ordering::Acquire);
                let owner = r.playback_owner.active();
                let mut tentative = Vec::new();
                let pull = || rx.consume_playback_supported::<true, _>(
                    &mut pcm, true, entry,
                    |start, written, frame, _| tentative.push((frame, start..start + written)),
                    |rendered, observed| (rendered.samples, rendered.dropped_frames, observed),
                ).unwrap_or_default();
                let ranges = custody.borrow().watched_ranges.clone();
                let ((supplied, dropped, callback_accepted), observed) =
                    watch_playback(&r.playback, ranges, pull);
                let callback_accepted = callback_accepted
                    && r.playback_owner.active() == owner
                    && r.playout.recovery_epoch() == route
                    && r.audio_evidence.link_generation.load(Ordering::Acquire) == binding;
                let mut custody = custody.borrow_mut();
                let exact_support = if callback_accepted {
                    let surviving = observed.source_frames.start * CHANNELS
                        ..(observed.source_frames.end * CHANNELS).min(supplied);
                    tentative.into_iter().filter_map(|(frame, source)| {
                        // The unity-rate hook maps a whole direct-copy span;
                        // fractional taps map just one output frame each.
                        let output_start = frame * CHANNELS;
                        let start = output_start.max(surviving.start);
                        let end = (output_start + source.len()).min(surviving.end);
                        (start < end).then(|| {
                            source.start + (start - output_start)..source.start + (end - output_start)
                        })
                    }).collect::<Vec<_>>()
                } else {
                    Vec::new()
                };
                let buffered_support = if callback_accepted && observed.path == PlaybackReadPath::Buffered {
                    observed.buffered.iter().filter_map(|contribution| {
                        let output = contribution.output;
                        // The model uses default unity gain. Require the real
                        // scalar to be unchanged by the remaining callback.
                        (output < supplied
                            && observed.untouched_frames.contains(&(output / CHANNELS))
                            && pcm[output] == contribution.value).then_some(contribution.input)
                    }).collect::<std::collections::BTreeSet<_>>().into_iter().collect::<Vec<_>>()
                } else {
                    Vec::new()
                };
                custody.rendered.extend(exact_support.iter().cloned().map(|range| (tick, range)));
                custody.rendered.extend(buffered_support.iter().map(|&cursor| (tick, cursor..cursor + 1)));
                if !observed.ranges.is_empty() {
                    custody.watched_reads.push(WatchedCallback {
                        at: tick, read_before, read_after: r.playback.read_cursor(),
                        write_before, floor, route, binding, supplied, dropped, exact_support,
                        buffered_support, callback_accepted, observed,
                    });
                }
                supplied
            } else {
                rx.pull_playback(&mut pcm)
            };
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
        let expected_generation = custody_trace.as_ref().and_then(|custody| {
            custody.borrow().join.as_ref().map(|commit| commit.new_generation)
        }).unwrap_or(tx_generation);
        if cutoff.is_none_or(|end| tick < end) {
            assert!(same_peer && generation == expected_generation,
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
            tx.push_capture_with::<CHANNELS>(&pcm, || origin + now.get(), |start, written| {
                if let Some(custody) = &custody_trace {
                    custody.borrow_mut().captured.push(start as u64..(start + written) as u64);
                }
            })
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
    trace.custody = custody_trace.as_ref().map(|custody| std::mem::take(&mut *custody.borrow_mut()));
    trace
}

#[cfg(feature = "receive-burst-diagnostics")]
#[test]
fn full_same_socket_reauthentication_preserves_unread_capture_and_accounts_for_playout_reset() {
    use std::collections::BTreeSet;

    for codec in [SendCodec::Lc3, SendCodec::Opus] {
        for network in [
            Network::SameSocketPong,
            Network::SameSocketReauthentication { reordered: false },
            Network::SameSocketReauthentication { reordered: true },
        ] {
            let trace = run(codec, false, network);
            assert_eq!(trace.actual_codec, Some(codec));
            let custody = trace.custody.as_ref().unwrap();
            let mut startup_flushes = 0;
            for primary in &custody.sent {
                let handoff = primary.handoff.as_ref().expect("sealed primary needs terminal custody");
                if handoff.input.is_empty() {
                    if primary.at < GAP_START && handoff.codec == SendCodec::Lc3 {
                        startup_flushes += 1;
                    }
                    eprintln!(
                        "same-socket codec flush requested={codec:?} wire={:?} network={network:?} at_ms={} generation={} sequence={} nonce={} input_cursor={} captured_scalars=0",
                        handoff.codec, primary.at, primary.generation, primary.sequence,
                        primary.nonce, handoff.input.start,
                    );
                }
            }
            if codec == SendCodec::Opus {
                // Capture starts before the first authenticated Opus
                // capability arrives. The LC3 overlap is flushed with no input.
                assert!(startup_flushes != 0);
            } else {
                assert_eq!(startup_flushes, 0);
            }
            let join = custody.join.as_ref().unwrap();
            assert!(join.at < trace.last_pre_gap_receipt.unwrap() + 7_350);
            assert!(!join.capture.is_empty());
            assert_eq!(join.capture_after, join.capture.start);
            assert_eq!(join.dropped_capture, 0);
            let source_samples = codec::FRAME_SAMPLES as u64;
            let rendered: BTreeSet<_> = custody.rendered.iter()
                .flat_map(|(_, range)| range.clone()).collect();
            let mut input_at = join.capture.start;
            assert!(custody.captured.iter().any(|range| range.start == join.capture.start));
            for (primary, input) in custody.sent.iter().filter_map(|primary| {
                let input = primary.input()?;
                join.capture.contains(&input.start).then_some((primary, input))
            }) {
                assert_eq!(primary.generation, join.new_generation);
                assert_eq!(*input, input_at..input_at + source_samples);
                assert_eq!(custody.admitted.iter().filter(|entry| **entry == (primary.sequence, primary.nonce)).count(), 1);
                let output: Vec<_> = custody.decoded.iter()
                    .filter(|entry| entry.sequence == primary.sequence)
                    .collect();
                assert_eq!(output.len(), 1, "retained original must have one native publication");
                let native = output[0];
                let fifo = &native.range;
                let exact_supported = fifo.clone().filter(|sample| rendered.contains(sample)).count();
                eprintln!(
                    "retained callback custody codec={codec:?} network={network:?} join_ms={} ordinal={} nonce={} tx_generation={} rx_generation={} route={} capture={input:?} fifo={fifo:?} exact_supported_scalars={exact_supported}",
                    join.at, primary.sequence, primary.nonce, primary.generation, native.binding, native.route,
                );
                for callback in &custody.watched_reads {
                    let observed = &callback.observed;
                    let nominal_loads = observed.nominal_loads.range(fifo.clone()).count();
                    let overlay_loads = observed.overlay_loads.range(fifo.clone()).count();
                    let extra_loads = observed.extra_loads.range(fifo.clone()).count();
                    let cached_loads = observed.cached_loads.range(fifo.clone()).count();
                    let exact_support = callback.exact_support.iter()
                        .flat_map(|range| range.start.max(fifo.start)..range.end.min(fifo.end))
                        .collect::<BTreeSet<_>>().len();
                    let buffered_support = callback.buffered_support.iter().filter(|cursor| fifo.contains(*cursor)).count();
                    let overlaps_fifo = callback.read_before < fifo.end && callback.write_before > fifo.start;
                    if !overlaps_fifo && exact_support + buffered_support + nominal_loads + overlay_loads + extra_loads + cached_loads == 0 {
                        continue;
                    }
                    eprintln!(
                        "retained callback read at_ms={} rx_generation={} route={} read={}..{} write={} floor={} supplied_scalars={} trim_frames={} callback_accepted={} path={:?} source_frames={:?} direct_supported_scalars={} buffered_supported_scalars={} nominal_loads={} overlay_loads={} extra_loads={} cached_loads={}",
                        callback.at, callback.binding, callback.route, callback.read_before,
                        callback.read_after, callback.write_before, callback.floor, callback.supplied,
                        callback.dropped, callback.callback_accepted, observed.path, observed.source_frames, exact_support,
                        buffered_support, nominal_loads, overlay_loads, extra_loads, cached_loads,
                    );
                }
                assert!(exact_supported != 0, "retained source did not reach the callback");
                input_at = input.end;
            }
            assert!(input_at >= join.capture.end, "unread capture did not acquire forward custody");
            // The scope contains actual originals on both sides of the
            // reauthentication, in addition to the deliberately queued unit.
            assert!(custody.sent.iter().filter_map(PrimaryCustody::input)
                .any(|input| input.end == join.capture.start));
            assert!(custody.sent.iter().filter_map(PrimaryCustody::input)
                .any(|input| input.start >= join.capture.end));

            let window = join.capture.start.saturating_sub(8 * source_samples)
                ..join.capture.end + 8 * source_samples;
            for input in custody.captured.iter().filter(|input| window.contains(&input.start)) {
                let primary: Vec<_> = custody.sent.iter().filter(|primary| primary.input() == Some(input)).collect();
                assert!(primary.len() <= 1, "capture range was issued twice");
                let (wire_codec, sequence, nonce, admitted, decoded, supported) = primary.first().map_or(
                    (None, None, None, 0, 0, 0),
                    |primary| {
                        let admitted = custody.admitted.iter()
                            .filter(|entry| **entry == (primary.sequence, primary.nonce)).count();
                        let publications: Vec<_> = custody.decoded.iter()
                            .filter(|entry| entry.sequence == primary.sequence).collect();
                        let supported: usize = publications.iter().map(|entry| {
                            entry.range.clone().filter(|sample| rendered.contains(sample)).count()
                        }).sum();
                        (primary.handoff.as_ref().map(|handoff| handoff.codec),
                            Some(primary.sequence), Some(primary.nonce), admitted, publications.len(), supported)
                    },
                );
                eprintln!(
                    "same-socket source requested_codec={codec:?} wire_codec={wire_codec:?} network={network:?} input={input:?} sequence={sequence:?} nonce={nonce:?} admitted={admitted} native_publications={decoded} rendered_source_scalars={supported}"
                );
            }

            if let Some(host) = &custody.host {
                assert_ne!(join.old_generation, join.new_generation);
                assert_ne!(host.old_generation, host.new_generation);
                assert!(host.at < join.at);
                assert!(host.playback.start < host.new_floor);
                assert_eq!(host.new_floor, host.playback.end);
                assert!(custody.decoded.iter().any(|native| {
                    native.range.start < host.new_floor && native.range.end > host.playback.start
                }), "host reset must cross actual queued native PCM");
                let retired = host.playback.start..host.new_floor;
                assert!(custody.rendered.iter().filter(|(at, _)| *at >= host.at)
                    .all(|(_, range)| range.end <= retired.start || range.start >= retired.end),
                    "the retired host PCM must not appear in a later callback");
                if let Some((sequence, nonce)) = custody.reorder {
                    assert!(nonce < host.nonce);
                    assert!(!custody.admitted.contains(&(sequence, nonce)));
                }
                assert_eq!(custody.reorder.is_some(), matches!(network, Network::SameSocketReauthentication { reordered: true }));
                let mut missing_output = 0;
                let mut consecutive_short = 0;
                let mut longest_short = 0;
                for callback in trace.callbacks.iter()
                    .filter(|callback| (host.at..host.at + 150).contains(&callback.at))
                {
                    let shortage = CALLBACK_FRAMES - callback.supplied / CHANNELS;
                    missing_output += shortage;
                    consecutive_short = if shortage == 0 { 0 } else { consecutive_short + 1 };
                    longest_short = longest_short.max(consecutive_short);
                }
                eprintln!(
                    "same-socket custody codec={codec:?} network={network:?} confirm_ms={} established_ms={} preserved_capture_frames={} retired_playback_frames={} callback_shortfall_frames={missing_output} longest_short_callback_ms={}",
                    host.at, join.at, (join.capture.end - join.capture.start) / CHANNELS as u64,
                    retired.len() / CHANNELS, longest_short * 4,
                );
            } else {
                assert!(matches!(network, Network::SameSocketPong));
                assert_eq!(join.old_generation, join.new_generation);
                assert!(trace.rtt_exposed.iter().any(|&at| at == join.at));
            }
        }
    }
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

#[test]
fn receive_only_services_peer_watchdog_and_current_player_control_without_sending_pcm() {
    let bind = SocketAddr::from(([127, 0, 0, 1], 0));
    let key = PairingKey::generate().unwrap();
    let sink = Session::start(Config { bind, mode: Mode::Host, key: key.clone() }).unwrap();
    sink.shutdown();
    let source = Session::start(Config { bind, mode: Mode::Join(sink.local_addr()), key }).unwrap();
    source.shutdown();
    let s = &sink.inner;
    let r = &source.inner;
    HOOKS.with(|slot| {
        assert!(slot.borrow_mut().replace(Hooks {
            endpoints: vec![s.clone(), r.clone()],
            ..Hooks::default()
        }).is_none());
    });
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            HOOKS.with(|slot| {
                slot.borrow_mut().take();
            });
        }
    }
    let _reset = Reset;
    let origin = Instant::now();
    let instant = |ms| origin + Duration::from_millis(ms);
    let stamp = |ms| EvidenceTime::model(instant(ms));
    let relay = |receiver: &mut Receiver, target: &Shared, from, mut bytes: Vec<u8>, tick| {
        let frame = target.wire.open(&mut bytes).unwrap();
        let at = instant(tick);
        at_time(at, || receiver.handle_received(target, from, frame, EvidenceTime::model(at), Some(at)));
    };
    let mut inbound = bound(&source, &sink, origin);
    let mut remote = bound(&sink, &source, origin);
    let rx_generation = inbound.returns.generation;
    let remote_generation = remote.returns.generation;
    sink.enable_same_socket_continuation();
    let output_owner = sink.prepare_playback_owner().unwrap();
    output_owner.activate();
    at_time(origin, || {
        source.publish_media(vec![player()]).unwrap();
    });
    for tick in 0..=4 {
        let mut outgoing = None;
        r.media.transmit(s.wire.epoch, instant(tick * 35), |kind, body| {
            outgoing = Some(seal(r, kind, body));
            true
        });
        if let Some(packet) = outgoing {
            relay(&mut inbound, s, source.local_addr(), packet, 0);
        }
    }
    assert!(sink.remote_media().players.iter().any(|item| item.id == 9));

    let scope = s.return_scope(rx_generation, s.capture_source.load(Ordering::Acquire));
    for (term, check) in [(2_999, 3_000), (4_049, 4_050)] {
        s.return_path.primary(scope, stamp(term));
        inbound.return_tick_with(s, stamp(check), || stamp(check));
    }
    assert!(s.return_path.recovering(rx_generation));
    let mut codec = codec::PrimaryEncoder::new().unwrap();
    let plan = codec::PrimaryEncoding::new(64_000, 1);
    let mut sequence = 0;
    let mut native_audio = |inbound: &mut Receiver, tick| {
        let mut encoded = [0; codec::MAX_PACKET];
        let len = codec.encode(&capture(tick), plan, &mut encoded).unwrap();
        let header = codec::typed_header(sequence, true, 1, plan.format, false);
        sequence += 1;
        let packet = seal(r, Kind::Lc3Audio, &[&header[..], &encoded[..len]].concat());
        relay(inbound, s, source.local_addr(), packet, tick);
        at_time(instant(tick), || {
            inbound.schedule_opus(s, instant(tick));
            sink.pull_playback(&mut [0; 240 * CHANNELS]);
        });
    };
    for tick in (7_100..7_350).step_by(10) {
        native_audio(&mut inbound, tick);
    }
    relay(&mut remote, r, sink.local_addr(),
        seal(s, Kind::Ping, &7310u64.to_le_bytes()), 7_310);
    let last_before = remote.last_seen;
    let route = s.playout.recovery_epoch();
    let first_counter = inbound.first_counter;
    let native_before = s.audio_evidence.original_frames.load(Ordering::Acquire);
    let rendered_before = s.audio_evidence.render_pcm_frames.load(Ordering::Acquire);
    inbound.return_tick_with(s, stamp(7_350), || stamp(7_350));
    assert!(at_time(instant(7_350), || sink.stats().receive_only));
    at_time(instant(7_350), || sink.request_media_action(9, MediaAction::Pause)).unwrap();

    let now = Cell::new(7_350);
    let sends = RefCell::new(Vec::new());
    let put = |_: SocketAddr, kind, body: &[u8]| {
        sends.borrow_mut().push((kind, seal(s, kind, body)));
        true
    };
    let mut ping_count = 0;
    let mut replies = 0;
    let mut acted = 0;
    transmit_with_clock(s, codec::PrimaryEncoder::new().unwrap(),
        |addr, kind, body, allowed| allowed.is_none_or(|guard| guard(AudioAttempt::First)) &&
            put(addr, kind, body),
        put,
        || instant(now.get()),
        |_| {
            let tick = now.get();
            let sent = std::mem::take(&mut *sends.borrow_mut());
            for (kind, packet) in sent {
                assert!(!matches!(kind, Kind::Lc3Audio | Kind::Lc3Repeat
                    | Kind::AfterSilence | Kind::AfterSilenceRepeat | Kind::SilenceSpan));
                ping_count += usize::from(kind == Kind::Ping);
                relay(&mut remote, r, sink.local_addr(), packet, tick);
            }
            if (tick - 7_350) % 350 == 0 {
                relay(&mut inbound, s, source.local_addr(),
                    seal(r, Kind::Ping, &tick.to_le_bytes()), tick);
            }
            native_audio(&mut inbound, tick);
            let handoffs = HOOKS.with(|slot| {
                std::mem::take(&mut slot.borrow_mut().as_mut().unwrap().sent)
            });
            for (index, kind, bytes) in handoffs {
                if index == 0 {
                    replies += usize::from(kind == Kind::Pong);
                    relay(&mut remote, r, sink.local_addr(), bytes, tick);
                }
            }
            at_time(instant(tick), || {
                for request in source.take_media_controls() {
                    assert_eq!(request.action, MediaAction::Pause);
                    acted += 1;
                    source.complete_media_control(request.request_id, MediaControlResult::Applied);
                }
                remote.return_tick_with(r, stamp(tick), || stamp(tick));
                inbound.return_tick_with(s, stamp(tick), || stamp(tick));
                assert!(sink.stats().receive_only && !sink.has_authenticated_peer());
            });
            r.media.transmit(s.wire.epoch, instant(tick), |kind, body| {
                if kind == Kind::MediaAck {
                    relay(&mut inbound, s, source.local_addr(), seal(r, kind, body), tick);
                }
                true
            });
            assert_eq!(remote.returns.generation, remote_generation);
            assert_eq!(inbound.returns.generation, rx_generation);
            assert_eq!(inbound.first_counter, first_counter);
            if tick >= 11_350 {
                s.stopped.store(true, Ordering::Release);
            }
            now.set(tick + 10);
        },
        true,
    );
    assert!(instant(now.get()).saturating_duration_since(last_before) > LINK_TIMEOUT);
    assert!(ping_count >= 10 && replies >= 10);
    assert_eq!(acted, 1);
    assert_eq!(sink.media_action_status(), MediaActionStatus::Applied);
    assert!(s.audio_evidence.render_pcm_frames.load(Ordering::Acquire) > rendered_before + 48_000);
    assert_eq!(s.playout.recovery_epoch(), route);
    assert!(s.audio_evidence.original_frames.load(Ordering::Acquire) > native_before + 48_000);
}

#[cfg(any(target_os = "linux", target_os = "android"))]
#[test]
fn lost_first_established_retries_without_a_second_host_commit() {
    lost_established(false);
}

#[cfg(any(target_os = "linux", target_os = "android"))]
#[test]
fn exhausted_established_retry_recovers_before_cached_deadline() {
    lost_established(true);
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn lost_established(exhaust: bool) {
    let bind = SocketAddr::from(([127, 0, 0, 1], 0));
    let key = PairingKey::generate().unwrap();
    let host = Session::start(Config {
        bind,
        mode: Mode::Host,
        key: key.clone(),
    })
    .unwrap();
    host.shutdown();
    let join = Session::start(Config {
        bind,
        mode: Mode::Join(host.local_addr()),
        key,
    })
    .unwrap();
    join.shutdown();
    let origin = Instant::now();
    let fresh = || Receiver {
        activity: ReceiveActivity::default(),
        peer: None,
        pending: None,
        established_retry: None,
        last_seen: origin,
        replay: ReplayWindow::default(),
        first_counter: 0,
        latest_bound_counter: 0,
        expired_peer: None,
        feedback_counter: 0,
        opus: codec::Playback::new(codec::PrimaryDecoder::new().unwrap(), origin),
        quality: quality::QualitySample::default(),
        returns: Default::default(),
    };
    let mut hr = fresh();
    let mut jr = fresh();
    host.inner.stopped.store(false, Ordering::Release);
    join.inner.stopped.store(false, Ordering::Release);
    HOOKS.with(|slot| {
        assert!(
            slot.borrow_mut()
                .replace(Hooks {
                    endpoints: vec![host.inner.clone(), join.inner.clone()],
                    ..Hooks::default()
                })
                .is_none()
        )
    });
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            HOOKS.with(|slot| {
                slot.borrow_mut().take();
            });
        }
    }
    let _reset = Reset;
    let deliver =
        |receiver: &mut Receiver, target: &Session, sender: &Session, mut bytes: Vec<u8>, ms| {
            let frame = target.inner.wire.open(&mut bytes).unwrap();
            at_time(origin + Duration::from_millis(ms), || {
                receiver.handle(&target.inner, sender.local_addr(), frame)
            });
        };
    let take = |endpoint, kind| {
        HOOKS.with(|slot| {
            let mut slot = slot.borrow_mut();
            let sent = &mut slot.as_mut().unwrap().sent;
            let i = sent
                .iter()
                .position(|(e, k, _)| *e == endpoint && *k == kind)
                .expect("expected sealed control handoff");
            sent.remove(i).2
        })
    };
    deliver(
        &mut hr,
        &host,
        &join,
        seal(&join.inner, Kind::Hello, &[]),
        0,
    );
    deliver(&mut jr, &join, &host, take(0, Kind::Challenge), 1);
    let join_issued = jr.pending.as_ref().unwrap().issued;
    let confirm = take(1, Kind::Confirm);
    deliver(&mut hr, &host, &join, confirm.clone(), 2);
    let lost = take(0, Kind::Established);
    let generation = host
        .inner
        .audio_evidence
        .link_generation
        .load(Ordering::Acquire);
    let first_counter = hr.first_counter;
    let last_seen = hr.last_seen;
    let floor = host.inner.playback_floor.load(Ordering::Acquire);
    assert!(hr.peer.is_some());
    assert!(jr.peer.is_none());
    // Incidental reader contention must defer, not manufacture a new proof.
    let proof = hr.established_retry.as_ref().unwrap().proof.challenge;
    {
        let _peer_reader = host.inner.peer.lock().unwrap();
        deliver(
            &mut hr,
            &host,
            &join,
            seal(&join.inner, Kind::Hello, &[]),
            150,
        );
    }
    assert!(hr.pending.is_none());
    assert_eq!(
        hr.established_retry.as_ref().unwrap().proof.challenge,
        proof
    );
    assert_eq!(hr.established_retry.as_ref().unwrap().challenges, 0);
    HOOKS.with(|slot| assert!(slot.borrow().as_ref().unwrap().sent.is_empty()));
    // Actual fresh wire nonces, with the first final reply withheld.
    deliver(
        &mut hr,
        &host,
        &join,
        seal(&join.inner, Kind::Hello, &[]),
        300,
    );
    deliver(&mut jr, &join, &host, take(0, Kind::Challenge), 301);
    assert_eq!(
        jr.pending.as_ref().unwrap().issued,
        join_issued,
        "identical re-challenge cannot renew pending proof"
    );
    deliver(&mut hr, &host, &join, take(1, Kind::Confirm), 302);
    let retried = take(0, Kind::Established);
    assert_eq!(
        host.inner
            .audio_evidence
            .link_generation
            .load(Ordering::Acquire),
        generation,
        "lost final reply cannot cause another host audio reset"
    );
    assert_eq!(hr.first_counter, first_counter);
    assert_eq!(hr.last_seen, last_seen);
    assert_eq!(host.inner.playback_floor.load(Ordering::Acquire), floor);
    if !exhaust {
        deliver(&mut jr, &join, &host, retried, 303);
        let joined = join
            .inner
            .audio_evidence
            .link_generation
            .load(Ordering::Acquire);
        assert!(jr.peer.is_some());
        // Replayed Confirm and reordered original Established cannot commit twice.
        deliver(&mut hr, &host, &join, confirm, 304);
        deliver(&mut jr, &join, &host, lost, 305);
        assert_eq!(
            host.inner
                .audio_evidence
                .link_generation
                .load(Ordering::Acquire),
            generation
        );
        assert_eq!(
            join.inner
                .audio_evidence
                .link_generation
                .load(Ordering::Acquire),
            joined
        );
    } else {
        assert!(jr.peer.is_none());
    }
    // Stop and stale cached generation cannot emit even authenticated replies.
    host.inner.stopped.store(true, Ordering::Release);
    at_time(origin + Duration::from_millis(350), || {
        hr.established_retry
            .as_mut()
            .unwrap()
            .send(&host.inner, Kind::Established);
    });
    host.inner.stopped.store(false, Ordering::Release);
    let retry = hr.established_retry.as_mut().unwrap();
    retry.generation = generation.wrapping_add(1);
    at_time(origin + Duration::from_millis(351), || {
        retry.send(&host.inner, Kind::Established)
    });
    retry.generation = generation;
    assert_eq!(retry.replies, 1);
    HOOKS.with(|slot| assert!(slot.borrow().as_ref().unwrap().sent.is_empty()));
    let next_at = if exhaust {
        // Drop remaining retries, then recover before the original deadline.
        for ms in [450, 600, 750] {
            deliver(
                &mut hr,
                &host,
                &join,
                seal(&join.inner, Kind::Hello, &[]),
                ms,
            );
            let _lost = take(0, Kind::Challenge);
        }
        assert_eq!(hr.established_retry.as_ref().unwrap().challenges, 4);
        900
    } else {
        2_000
    };
    // The fixed original host deadline ends idempotence: a later legitimate
    // handshake gets a new challenge and follows the incumbent commit path.
    deliver(
        &mut hr,
        &host,
        &join,
        seal(&join.inner, Kind::Hello, &[]),
        next_at,
    );
    assert!(hr.established_retry.is_none());
    assert!(hr.pending.is_some());
    let next_challenge = take(0, Kind::Challenge);
    if exhaust {
        deliver(&mut jr, &join, &host, next_challenge, next_at + 1);
        deliver(&mut hr, &host, &join, take(1, Kind::Confirm), next_at + 2);
        deliver(
            &mut jr,
            &join,
            &host,
            take(0, Kind::Established),
            next_at + 3,
        );
        assert!(jr.peer.is_some());
    } else {
        let mut bytes = next_challenge;
        let frame = join.inner.wire.open(&mut bytes).unwrap();
        let next_proof = &frame.payload[16..];
        deliver(
            &mut hr,
            &host,
            &join,
            seal(&join.inner, Kind::Confirm, next_proof),
            next_at + 1,
        );
    }
    assert_eq!(
        host.inner
            .audio_evidence
            .link_generation
            .load(Ordering::Acquire),
        generation + 1
    );
    host.inner.stopped.store(true, Ordering::Release);
    join.inner.stopped.store(true, Ordering::Release);
}
