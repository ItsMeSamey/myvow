//! Authenticated peer-to-peer PCM transport for two devices on a LAN.
//!
//! Capture and playback callbacks exchange interleaved stereo PCM with workers through
//! bounded rings. A worker owns UDP reception and reordering; another owns audio sending.

pub mod discovery;
mod ring;
mod wire;

use std::fmt;
use std::io;
use std::net::{SocketAddr, UdpSocket};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use ring::SampleRing;
use socket2::SockRef;
use wire::{Frame, Kind, ReplayWindow, Wire, AUDIO_BYTES, MAX_FRAME};
use zeroize::Zeroize;

pub const SAMPLE_RATE: u32 = 48_000;
pub const CHANNELS: usize = 2;
pub const PACKET_FRAMES: usize = 120;
const PACKET_SAMPLES: usize = PACKET_FRAMES * CHANNELS;
const HEARTBEAT: Duration = Duration::from_millis(350);
const LINK_TIMEOUT: Duration = Duration::from_secs(3);
const CHALLENGE_TIMEOUT: Duration = Duration::from_secs(2);
const REORDER_SLOTS: usize = 64;

#[derive(Clone)]
pub struct PairingKey([u8; 32]);

impl PairingKey {
    pub fn generate() -> io::Result<Self> {
        Ok(Self(random_bytes()?))
    }
}

impl Drop for PairingKey {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

impl fmt::Debug for PairingKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PairingKey(REDACTED)")
    }
}

impl fmt::Display for PairingKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for byte in self.0 {
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

impl FromStr for PairingKey {
    type Err = io::Error;

    fn from_str(value: &str) -> io::Result<Self> {
        let value = value.trim().as_bytes();
        let invalid = || {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "Pairing key must have 64 hexadecimal characters",
            )
        };
        if value.len() != 64 {
            return Err(invalid());
        }
        let mut key = Self([0; 32]);
        let digit = |byte| match byte {
            b'0'..=b'9' => Some(byte - b'0'),
            b'a'..=b'f' => Some(byte - b'a' + 10),
            b'A'..=b'F' => Some(byte - b'A' + 10),
            _ => None,
        };
        for (output, pair) in key.0.iter_mut().zip(value.as_chunks::<2>().0) {
            let high = digit(pair[0]).ok_or_else(invalid)?;
            let low = digit(pair[1]).ok_or_else(invalid)?;
            *output = (high << 4) | low;
        }
        Ok(key)
    }
}

pub(crate) fn random_bytes<const N: usize>() -> io::Result<[u8; N]> {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes)
        .map_err(|e| io::Error::other(format!("System randomness failed: {e}")))?;
    Ok(bytes)
}

#[derive(Clone, Copy, Debug)]
pub enum Mode {
    Host,
    Join(SocketAddr),
}

#[derive(Debug)]
pub struct Config {
    pub bind: SocketAddr,
    pub mode: Mode,
    pub key: PairingKey,
    /// Playout target, in 2.5 ms packets. Valid values are 1 through 8.
    pub jitter_packets: usize,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Stats {
    pub peer: Option<SocketAddr>,
    pub sent_packets: u64,
    pub received_packets: u64,
    pub lost_packets: u64,
    pub late_packets: u64,
    pub playback_underruns: u64,
    pub queued_frames: usize,
    pub rtt_ms: Option<f32>,
    pub dropped_capture_frames: u64,
    pub dropped_playback_frames: u64,
}

pub struct Session {
    inner: Arc<Shared>,
    workers: Mutex<Option<[JoinHandle<()>; 2]>>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Peer {
    addr: SocketAddr,
    epoch: [u8; 16],
}

struct Shared {
    socket: UdpSocket,
    addr: SocketAddr,
    mode: Mode,
    wire: Wire,
    start: Instant,
    stopped: AtomicBool,
    connected: AtomicBool,
    peer: Mutex<Option<Peer>>,
    tx_thread: OnceLock<thread::Thread>,
    capture: SampleRing,
    playback: SampleRing,
    playback_floor: AtomicUsize,
    capture_writing: AtomicBool,
    playback_reading: AtomicBool,
    playout_primed: AtomicBool,
    jitter_packets: usize,
    sent: AtomicU64,
    received: AtomicU64,
    lost: AtomicU64,
    late: AtomicU64,
    underruns: AtomicU64,
    dropped_capture: AtomicU64,
    dropped_playback: AtomicU64,
    rtt_micros: AtomicU64,
}

impl Session {
    pub fn start(config: Config) -> io::Result<Self> {
        Self::validate_config(&config)?;
        let socket = UdpSocket::bind(config.bind)?;
        Self::start_bound(config, socket)
    }

    /// Start with an already bound UDP socket. The local address must match
    /// `config.bind`. A port of zero accepts any bound port at that address.
    pub fn start_with_socket(config: Config, socket: UdpSocket) -> io::Result<Self> {
        Self::validate_config(&config)?;
        let addr = socket.local_addr()?;
        let mut expected = config.bind;
        if expected.port() == 0 {
            expected.set_port(addr.port());
        }
        if addr.port() == 0 || addr != expected {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "UDP socket local address must match the configured bind address",
            ));
        }
        Self::start_bound(config, socket)
    }

    fn validate_config(config: &Config) -> io::Result<()> {
        if !(1..=8).contains(&config.jitter_packets) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Playout target must be between 1 and 8 packets",
            ));
        }
        if let Mode::Join(peer) = config.mode {
            if peer.port() == 0
                || peer.ip().is_unspecified()
                || peer.is_ipv4() != config.bind.is_ipv4()
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Enter a peer address with a port matching the local IP version",
                ));
            }
        }

        Ok(())
    }

    fn start_bound(config: Config, socket: UdpSocket) -> io::Result<Self> {
        socket.set_nonblocking(false)?;
        socket.set_read_timeout(Some(Duration::from_millis(40)))?;
        socket.set_write_timeout(Some(Duration::from_millis(2)))?;
        let fd = SockRef::from(&socket);
        let _ = fd.set_recv_buffer_size(64 * 1024);
        let _ = fd.set_send_buffer_size(16 * 1024);
        // EF is a hint. Routers and OS policies can ignore or remap it.
        if config.bind.is_ipv4() {
            let _ = fd.set_tos_v4(46 << 2);
        } else {
            let _ = fd.set_tclass_v6(46 << 2);
        }

        let addr = socket.local_addr()?;
        let wire = Wire::new(&config.key, matches!(config.mode, Mode::Host))?;
        let inner = Arc::new(Shared {
            socket,
            addr,
            mode: config.mode,
            wire,
            start: Instant::now(),
            stopped: AtomicBool::new(false),
            connected: AtomicBool::new(false),
            peer: Mutex::new(None),
            tx_thread: OnceLock::new(),
            capture: SampleRing::new(2048),
            playback: SampleRing::new(4096),
            playback_floor: AtomicUsize::new(0),
            capture_writing: AtomicBool::new(false),
            playback_reading: AtomicBool::new(false),
            playout_primed: AtomicBool::new(false),
            jitter_packets: config.jitter_packets,
            sent: AtomicU64::new(0),
            received: AtomicU64::new(0),
            lost: AtomicU64::new(0),
            late: AtomicU64::new(0),
            underruns: AtomicU64::new(0),
            dropped_capture: AtomicU64::new(0),
            dropped_playback: AtomicU64::new(0),
            rtt_micros: AtomicU64::new(0),
        });
        let tx_state = Arc::clone(&inner);
        let tx = thread::Builder::new()
            .name("airbridge-send".into())
            .spawn(move || transmit(&tx_state))?;
        let _ = inner.tx_thread.set(tx.thread().clone());

        let rx_state = Arc::clone(&inner);
        let rx = match thread::Builder::new()
            .name("airbridge-receive".into())
            .spawn(move || receive(&rx_state))
        {
            Ok(worker) => worker,
            Err(error) => {
                inner.stopped.store(true, Ordering::Release);
                inner.wake_sender();
                let _ = tx.join();
                return Err(error);
            }
        };
        Ok(Self {
            inner,
            workers: Mutex::new(Some([tx, rx])),
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.inner.addr
    }

    /// Push whole stereo frames, returning the number of samples queued.
    /// Capture before authentication is discarded, with no pre-connection recording.
    pub fn push_capture(&self, samples: &[i16]) -> usize {
        let s = &self.inner;
        if !s.connected.load(Ordering::Acquire) {
            return 0;
        }
        let Some(_guard) = CallbackGuard::acquire(&s.capture_writing) else {
            return 0;
        };
        let accepted = s.capture.push(samples);
        if s.capture.len() >= PACKET_SAMPLES {
            s.wake_sender();
        }
        s.dropped_capture.fetch_add(
            ((samples.len() - accepted) / CHANNELS) as u64,
            Ordering::Relaxed,
        );
        accepted
    }

    /// Read available PCM and fill the rest of the device buffer with silence.
    pub fn pull_playback(&self, samples: &mut [i16]) -> usize {
        let s = &self.inner;
        let Some(_guard) = CallbackGuard::acquire(&s.playback_reading) else {
            samples.fill(0);
            return 0;
        };
        if !s.connected.load(Ordering::Acquire) {
            s.playback.discard(usize::MAX);
            s.playout_primed.store(false, Ordering::Relaxed);
            samples.fill(0);
            return 0;
        }

        s.playback
            .discard_before(s.playback_floor.load(Ordering::Acquire));
        let target = s.jitter_packets * PACKET_SAMPLES;
        let available = s.playback.len();
        if !s.playout_primed.load(Ordering::Relaxed) {
            if available < target.max(samples.len().min(PACKET_SAMPLES * 8)) {
                samples.fill(0);
                return 0;
            }
            s.playout_primed.store(true, Ordering::Relaxed);
        }

        // Independent device clocks can accumulate excess PCM. Drop whole old packets
        // only once the excess is larger than the normal callback and playout target.
        let high_watermark = samples.len().saturating_add(target + 2 * PACKET_SAMPLES);
        if available > high_watermark {
            let drop = ((available - high_watermark) / PACKET_SAMPLES + 1) * PACKET_SAMPLES;
            s.playback.discard(drop);
            s.dropped_playback
                .fetch_add((drop / CHANNELS) as u64, Ordering::Relaxed);
        }

        let delivered = s.playback.pop(samples);
        samples[delivered..].fill(0);
        if delivered < (samples.len() & !1) {
            s.playout_primed.store(false, Ordering::Relaxed);
            s.underruns.fetch_add(1, Ordering::Relaxed);
        }
        delivered
    }

    pub fn stats(&self) -> Stats {
        let s = &self.inner;
        let rtt = s.rtt_micros.load(Ordering::Relaxed);
        Stats {
            peer: s.current_peer().map(|p| p.addr),
            sent_packets: s.sent.load(Ordering::Relaxed),
            received_packets: s.received.load(Ordering::Relaxed),
            lost_packets: s.lost.load(Ordering::Relaxed),
            late_packets: s.late.load(Ordering::Relaxed),
            playback_underruns: s.underruns.load(Ordering::Relaxed),
            queued_frames: s.playback.len().min(4096) / CHANNELS,
            rtt_ms: (rtt != 0).then(|| rtt.saturating_sub(1) as f32 / 1000.0),
            dropped_capture_frames: s.dropped_capture.load(Ordering::Relaxed),
            dropped_playback_frames: s.dropped_playback.load(Ordering::Relaxed),
        }
    }
    /// Stop transport and join its workers on the calling control thread.
    pub fn shutdown(&self) {
        let mut workers = self.workers.lock().unwrap();
        let Some([tx, rx]) = workers.take() else {
            return;
        };
        self.inner.stopped.store(true, Ordering::Release);
        self.inner.wake_sender();
        let _ = tx.join();
        let _ = rx.join();
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct CallbackGuard<'a>(&'a AtomicBool);

impl<'a> CallbackGuard<'a> {
    fn acquire(flag: &'a AtomicBool) -> Option<Self> {
        flag.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .ok()?;
        Some(Self(flag))
    }
}

impl Drop for CallbackGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl Shared {
    fn wake_sender(&self) {
        if let Some(thread) = self.tx_thread.get() {
            thread.unpark();
        }
    }

    fn current_peer(&self) -> Option<Peer> {
        *self.peer.lock().unwrap()
    }

    fn set_peer(&self, peer: Option<Peer>) {
        *self.peer.lock().unwrap() = peer;
        self.playback_floor
            .store(self.playback.write_cursor(), Ordering::Release);
        self.connected.store(peer.is_some(), Ordering::Release);
        self.rtt_micros.store(0, Ordering::Relaxed);
        self.playout_primed.store(false, Ordering::Relaxed);
        self.wake_sender();
    }

    fn send(&self, to: SocketAddr, kind: Kind, payload: &[u8]) -> bool {
        let mut packet = [0; MAX_FRAME];
        let Some(data) = self.wire.seal(kind, payload, &mut packet) else {
            return false;
        };
        self.socket
            .send_to(data, to)
            .is_ok_and(|size| size == data.len())
    }

    fn elapsed_micros(&self) -> u64 {
        self.start.elapsed().as_micros() as u64
    }
}

fn transmit(s: &Shared) {
    let mut heartbeat = Instant::now();
    let mut previous = None;
    let mut sequence = 0u64;
    let mut pcm = [0; PACKET_SAMPLES];
    let mut body = [0; AUDIO_BYTES];
    while !s.stopped.load(Ordering::Acquire) {
        let peer = s.current_peer();
        if previous != peer {
            if previous.is_some() {
                s.capture.discard(usize::MAX);
            }
            sequence = 0;
            previous = peer;
            heartbeat = Instant::now();
        }

        if let Some(peer) = peer {
            if heartbeat <= Instant::now() {
                s.send(peer.addr, Kind::Ping, &s.elapsed_micros().to_le_bytes());
                heartbeat = Instant::now() + HEARTBEAT;
            }
            // Keep control messages and shutdown responsive while a large capture burst drains.
            for _ in 0..8 {
                if s.capture.len() < PACKET_SAMPLES {
                    break;
                }
                if s.capture.pop(&mut pcm) != PACKET_SAMPLES {
                    break;
                }
                body[..8].copy_from_slice(&sequence.to_le_bytes());
                for (sample, out) in pcm.iter().zip(body[8..].as_chunks_mut::<2>().0) {
                    out.copy_from_slice(&sample.to_le_bytes());
                }
                if s.send(peer.addr, Kind::Audio, &body) {
                    s.sent.fetch_add(1, Ordering::Relaxed);
                }
                sequence = sequence.wrapping_add(1);
            }
            if s.capture.len() >= PACKET_SAMPLES {
                continue;
            }
        } else {
            s.capture.discard(usize::MAX);
            if heartbeat <= Instant::now() {
                if let Mode::Join(destination) = s.mode {
                    s.send(destination, Kind::Hello, &[]);
                }
                heartbeat = Instant::now() + HEARTBEAT;
            }
        }
        thread::park_timeout(heartbeat.saturating_duration_since(Instant::now()));
    }
}

struct Pending {
    peer: Peer,
    challenge: [u8; 16],
    issued: Instant,
}

struct Receiver {
    peer: Option<Peer>,
    pending: Option<Pending>,
    last_seen: Instant,
    replay: ReplayWindow,
    first_counter: u64,
    accepted_challenge: Option<[u8; 16]>,
    audio: ReorderBuffer,
}

impl Receiver {
    fn connect(&mut self, s: &Shared, peer: Peer, first_counter: u64, challenge: [u8; 16]) {
        self.peer = Some(peer);
        self.last_seen = Instant::now();
        self.replay = ReplayWindow::default();
        self.replay.accept(first_counter);
        self.first_counter = first_counter;
        self.accepted_challenge = Some(challenge);
        self.audio = ReorderBuffer::default();
        s.set_peer(Some(peer));
    }

    fn expire(&mut self, s: &Shared) {
        if self.peer.is_some() && self.last_seen.elapsed() >= LINK_TIMEOUT {
            self.peer = None;
            self.pending = None;
            self.accepted_challenge = None;
            self.audio = ReorderBuffer::default();
            s.set_peer(None);
        }
    }

    fn handle(&mut self, s: &Shared, addr: SocketAddr, frame: Frame<'_>) {
        let peer = Peer {
            addr,
            epoch: frame.epoch,
        };

        if let Some(bound) = self.peer {
            if bound != peer {
                return;
            }
            if frame.nonce_sequence <= self.first_counter
                || !self.replay.accept(frame.nonce_sequence)
            {
                return;
            }
            self.last_seen = Instant::now();
            match frame.kind {
                Kind::Audio => self.audio.ingest(s, frame.payload),
                Kind::Ping => {
                    s.send(addr, Kind::Pong, frame.payload);
                }
                Kind::Pong => {
                    let sent_at = u64::from_le_bytes(frame.payload.try_into().unwrap());
                    if let Some(rtt) = s
                        .elapsed_micros()
                        .checked_sub(sent_at)
                        .filter(|t| *t < 3_000_000)
                    {
                        s.rtt_micros.store(rtt + 1, Ordering::Relaxed);
                    }
                }
                Kind::Hello if matches!(s.mode, Mode::Host) => {
                    if let Some(challenge) = self.accepted_challenge {
                        send_established(s, peer, challenge);
                    }
                }
                _ => {}
            }
            // Only packets from the authenticated session refresh the liveness timer.
            return;
        }

        match (s.mode, frame.kind) {
            (Mode::Host, Kind::Hello) => {
                let pending_matches = self
                    .pending
                    .as_ref()
                    .is_some_and(|p| p.peer == peer && p.issued.elapsed() < CHALLENGE_TIMEOUT);
                if !pending_matches {
                    let Ok(challenge) = random_bytes() else {
                        return;
                    };
                    self.pending = Some(Pending {
                        peer,
                        challenge,
                        issued: Instant::now(),
                    });
                }
                let pending = self.pending.as_ref().unwrap();
                let mut body = [0; 32];
                body[..16].copy_from_slice(&peer.epoch);
                body[16..].copy_from_slice(&pending.challenge);
                s.send(addr, Kind::Challenge, &body);
            }
            (Mode::Host, Kind::Confirm)
                if self.pending.as_ref().is_some_and(|p| {
                    p.peer == peer
                        && p.issued.elapsed() < CHALLENGE_TIMEOUT
                        && p.challenge == frame.payload
                }) =>
            {
                let challenge = self.pending.take().unwrap().challenge;
                send_established(s, peer, challenge);
                self.connect(s, peer, frame.nonce_sequence, challenge);
            }
            (Mode::Join(expected), Kind::Challenge)
                if addr == expected && frame.payload[..16] == s.wire.epoch =>
            {
                let challenge = frame.payload[16..].try_into().unwrap();
                self.pending = Some(Pending {
                    peer,
                    challenge,
                    issued: Instant::now(),
                });
                s.send(addr, Kind::Confirm, &challenge);
            }
            (Mode::Join(expected), Kind::Established)
                if addr == expected
                    && frame.payload[..16] == s.wire.epoch
                    && self.pending.as_ref().is_some_and(|p| {
                        p.peer == peer
                            && p.issued.elapsed() < CHALLENGE_TIMEOUT
                            && p.challenge == frame.payload[16..]
                    }) =>
            {
                let challenge = self.pending.take().unwrap().challenge;
                self.connect(s, peer, frame.nonce_sequence, challenge);
            }
            _ => {}
        }
    }
}

fn send_established(s: &Shared, peer: Peer, challenge: [u8; 16]) {
    let mut body = [0; 32];
    body[..16].copy_from_slice(&peer.epoch);
    body[16..].copy_from_slice(&challenge);
    s.send(peer.addr, Kind::Established, &body);
}

fn receive(s: &Shared) {
    let mut receiver = Receiver {
        peer: None,
        pending: None,
        last_seen: Instant::now(),
        replay: ReplayWindow::default(),
        first_counter: 0,
        accepted_challenge: None,
        audio: ReorderBuffer::default(),
    };
    // Leave headroom so a truncated oversized datagram is never accepted as a valid frame.
    let mut packet = [0; MAX_FRAME + 1];
    while !s.stopped.load(Ordering::Acquire) {
        receiver.expire(s);
        match s.socket.recv_from(&mut packet) {
            Ok((len, addr)) => {
                if receiver.peer.is_some_and(|p| p.addr != addr)
                    || matches!(s.mode, Mode::Join(expected) if addr != expected)
                {
                    continue;
                }
                if let Some(frame) = s.wire.open(&mut packet[..len]) {
                    receiver.handle(s, addr, frame);
                }
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::TimedOut
                        | io::ErrorKind::WouldBlock
                        | io::ErrorKind::Interrupted
                ) => {}
            Err(_) => thread::sleep(Duration::from_millis(5)),
        }
    }
}

struct Block {
    sequence: u64,
    samples: [i16; PACKET_SAMPLES],
}

struct ReorderBuffer {
    slots: [Option<Block>; REORDER_SLOTS],
    next: Option<u64>,
    latest: u64,
    last_frame: [i16; CHANNELS],
}

impl Default for ReorderBuffer {
    fn default() -> Self {
        Self {
            slots: std::array::from_fn(|_| None),
            next: None,
            latest: 0,
            last_frame: [0; CHANNELS],
        }
    }
}

impl ReorderBuffer {
    fn ingest(&mut self, shared: &Shared, body: &[u8]) {
        let sequence = u64::from_le_bytes(body[..8].try_into().unwrap());
        let next = *self.next.get_or_insert(sequence);
        if sequence < next {
            shared.late.fetch_add(1, Ordering::Relaxed);
            return;
        }
        if sequence - next >= REORDER_SLOTS as u64 {
            shared.lost.fetch_add(sequence - next, Ordering::Relaxed);
            *self = Self::default();
            self.next = Some(sequence);
        }

        let slot = &mut self.slots[sequence as usize % REORDER_SLOTS];
        if slot
            .as_ref()
            .is_some_and(|block| block.sequence == sequence)
        {
            return;
        }
        let mut samples = [0; PACKET_SAMPLES];
        for (out, bytes) in samples.iter_mut().zip(body[8..].as_chunks::<2>().0) {
            *out = i16::from_le_bytes(*bytes);
        }
        *slot = Some(Block { sequence, samples });
        self.latest = self.latest.max(sequence);
        shared.received.fetch_add(1, Ordering::Relaxed);
        self.drain(shared);
    }

    fn drain(&mut self, shared: &Shared) {
        let mut sequence = self.next.unwrap();
        loop {
            let slot = &mut self.slots[sequence as usize % REORDER_SLOTS];
            if slot
                .as_ref()
                .is_some_and(|block| block.sequence == sequence)
            {
                let block = slot.take().unwrap();
                self.last_frame
                    .copy_from_slice(&block.samples[PACKET_SAMPLES - CHANNELS..]);
                self.enqueue(shared, &block.samples);
            } else if self.latest.saturating_sub(sequence) >= shared.jitter_packets as u64 {
                shared.lost.fetch_add(1, Ordering::Relaxed);
                // A short ramp to silence avoids a discontinuity at a lost packet boundary.
                let mut concealment = [0; PACKET_SAMPLES];
                for (frame, frame_samples) in concealment
                    .as_chunks_mut::<CHANNELS>()
                    .0
                    .iter_mut()
                    .enumerate()
                {
                    let gain = (PACKET_FRAMES - 1 - frame) as i32;
                    for (out, previous) in frame_samples.iter_mut().zip(self.last_frame) {
                        *out = (i32::from(previous) * gain / PACKET_FRAMES as i32) as i16;
                    }
                }
                self.enqueue(shared, &concealment);
                self.last_frame = [0; CHANNELS];
            } else {
                break;
            }
            let Some(next) = sequence.checked_add(1) else {
                self.next = Some(sequence);
                return;
            };
            sequence = next;
        }
        self.next = Some(sequence);
    }

    fn enqueue(&self, shared: &Shared, pcm: &[i16]) {
        let inserted = shared.playback.push(pcm);
        shared.dropped_playback.fetch_add(
            ((pcm.len() - inserted) / CHANNELS) as u64,
            Ordering::Relaxed,
        );
    }
}

#[cfg(test)]
mod tests;
