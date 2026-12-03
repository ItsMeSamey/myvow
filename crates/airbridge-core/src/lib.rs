//! Authenticated peer-to-peer stereo audio transport for two devices on a LAN.
//!
//! Capture and playback callbacks exchange interleaved stereo PCM with workers through
//! bounded rings. A worker owns UDP reception and reordering; another owns audio sending.

mod audio_preferences;
mod codec;
mod demand_output;
#[cfg(any(target_os = "linux", target_os = "android"))]
mod decode_wake;
mod diagnostics;
mod feedback_receipt;
mod feedback_wire;
mod evidence_time;
mod return_probe;
mod playback_owner;
pub use playback_owner::PlaybackOwner;
mod rtt_evidence;
use evidence_time::{Stamp as AgeStamp, Time as EvidenceTime};
#[cfg(feature = "audio-latency")]
mod latency;
#[cfg(all(feature = "sender-stage-diagnostics", not(target_os = "android")))]
mod sender_stage;
#[cfg(all(feature = "sender-stage-diagnostics", not(target_os = "android")))]
pub use sender_stage::{SenderSourceOrder, SenderStageObservation};
mod lc3;
mod liveness_queue;
mod transition_activity;
#[cfg(feature = "audio-latency")]
pub use latency::{
    monotonic_ns, CaptureTiming, DeviceFrameTime, LatencyBounds, LatencyEvent, LatencyObservation,
    LatencyOrigin, LatencyReading, LatencyScope, LatencySnapshot, PlaybackTiming,
};
pub mod discovery;
mod media;
mod playback_gain;
mod playback_preroll;
#[cfg(all(test, feature = "audio-latency"))]
mod peer_feedback_tests;
mod playout;
mod quality;
#[cfg(any(unix, test))]
mod ready_audio;
#[cfg(feature = "receive-burst-diagnostics")]
mod receive_burst;
#[cfg(all(feature = "audio-latency", feature = "receive-burst-diagnostics"))]
pub use receive_burst::ReceiveTimingWindow;
#[cfg(feature = "receive-burst-diagnostics")]
pub use receive_burst::{
    ReceiveBurst, ReceiveBurstAuthorization, ReceiveBurstScope, ReceiveRepairSummary,
};
#[cfg(feature = "receive-burst-diagnostics")]
mod render_probe;
#[cfg(feature = "receive-burst-diagnostics")]
pub use render_probe::{
    PollObservation, PollScalars, RenderEvidence, RenderObservation, RenderScalars, SourceClaim,
};
mod ring;
mod capture_grant;
pub use capture_grant::{
    CaptureAcquisition, CaptureDetailSnapshot, CaptureGrantSummary, CaptureProducer,
    CaptureProvenance, ProducerTicket, SendGrant,
};
mod capture_queue;
mod capture_interval;
#[cfg(all(test, feature = "audio-latency"))]
mod interval_tests;
use capture_interval::{CaptureEnd, CaptureReader, PaddedCapture};
mod send_codec_preference;
mod silence_run;
mod standby;
mod standby_delivery;
mod routes;
mod wire;

pub use audio_preferences::{
    CodecProfileRegister, AudioPolicyRequest, AudioPreferenceField, AudioPreferenceRegister, AudioPreferenceSnapshot,
    AudioPreferences, AudioProtectionPreference, AUDIO_PREFERENCE_MAX_REVISION,
};
pub use diagnostics::{AudioDiagnostics, AudioEvidence, TransitionAges};
pub use media::{
    MediaAction, MediaActionStatus, MediaControl, MediaControlResult, MediaEvents, MediaPlayback,
    MediaPlayer, MediaSeek, MediaSnapshot, MAX_MEDIA_ARTWORK_BYTES, MAX_MEDIA_ARTWORK_EDGE,
    MAX_MEDIA_PLAYERS, MEDIA_SEEK_SECONDS,
};
pub use playback_gain::{PLAYBACK_GAIN_MAX_PERCENT, PLAYBACK_GAIN_MIN_PERCENT};
pub use playback_preroll::PlaybackPreroll;
#[cfg(feature = "audio-latency")]
pub use playback_preroll::PlaybackStartup;
pub use routes::{
    AudioRoute, AudioRouteIntent, AudioRouteRequest, AudioRouteResult, AudioRouteStatus,
};
pub use send_codec_preference::{
    OpusSignal, SendChannels, SendCodec, SendCodecPreference, SEND_CODEC_BITRATES_KBPS,
};
use transition_activity::ReceiveActivity;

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
#[cfg(test)]
use wire::MAX_FRAME;
use wire::{Frame, Kind, ReplayWindow, Wire};
use zeroize::Zeroize;

const RX_ENCODING_MAX_AGE: Duration = Duration::from_secs(1);

pub const SAMPLE_RATE: u32 = 48_000;
pub const CHANNELS: usize = 2;
pub const PACKET_FRAMES: usize = 120;
const PACKET_SAMPLES: usize = PACKET_FRAMES * CHANNELS;
// Require both rejected program and elapsed time before expiring a full queue.
const CAPTURE_STALE_SAMPLES: usize = codec::MAX_SAMPLES * 2;
const CAPTURE_STALE_TIME: Duration = Duration::from_millis(
    CAPTURE_STALE_SAMPLES as u64 * 1000 / (SAMPLE_RATE as u64 * CHANNELS as u64),
);
const CAPTURE_BURST_SAMPLES: usize = codec::FRAME_SAMPLES * 3;
const PLAYOUT_TARGET_FRAMES: usize = codec::MAX_SAMPLES / CHANNELS;
// Ping timestamps are opaque cookies to the responder, including older peers.
// One bit advertises the initiating peer's decoder. An echoed Pong cannot
// advertise capability because a legacy peer echoes the same bytes.
const PING_OPUS_DECODER: u64 = 1 << 63;
const PING_CODEC_PROFILES: u64 = 1 << 62;
const PING_OPUS_REPEAT: u64 = 1 << 61;
const PING_CAPABILITIES: u64 = PING_OPUS_DECODER | PING_CODEC_PROFILES | PING_OPUS_REPEAT;
const HEARTBEAT: Duration = Duration::from_millis(350);
const HELLO_RETRY: Duration = Duration::from_millis(150);
const LINK_TIMEOUT: Duration = Duration::from_secs(3);
const CHALLENGE_TIMEOUT: Duration = Duration::from_secs(2);
const ACTIVE_RECEIVE_WAIT: Duration = Duration::from_millis(4);
const IDLE_RECEIVE_WAIT: Duration = Duration::from_millis(40);
// An active worker normally revisits decode after one short receive wait.
const RECEIVE_STALL_THRESHOLD: Duration = Duration::from_millis(12);

#[cfg(all(feature = "audio-latency", feature = "receive-burst-diagnostics"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OutputShortfall {
    /// Native link generation and completed output-scope revision.
    pub scope: (u64, u64),
    pub requested_frames: u32,
    pub furnished_frames: u32,
}

#[cfg(all(feature = "audio-latency", feature = "receive-burst-diagnostics"))]
#[derive(Default)]
struct OutputShortfallFence(AtomicU64);

#[cfg(all(feature = "audio-latency", feature = "receive-burst-diagnostics"))]
struct OutputShortfallChange<'a>(&'a AtomicU64);

#[cfg(all(feature = "audio-latency", feature = "receive-burst-diagnostics"))]
impl OutputShortfallFence {
    // A peer transition can nest a playout reset. Advancing the revision
    // even on entry distinguishes old callbacks after the changes finish.
    const ACTIVE: u64 = u16::MAX as u64;

    fn change(&self) -> OutputShortfallChange<'_> {
        self.0.fetch_add(Self::ACTIVE + 2, Ordering::AcqRel);
        OutputShortfallChange(&self.0)
    }

    fn current(&self) -> Option<u64> {
        let value = self.0.load(Ordering::Acquire);
        (value & Self::ACTIVE == 0).then_some(value)
    }
}

#[cfg(all(feature = "audio-latency", feature = "receive-burst-diagnostics"))]
impl Drop for OutputShortfallChange<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Release);
    }
}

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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SoftTimeoutState {
    Keep,
    Expired,
    RemoteDisconnected,
}

/// Result of attempting to retire a session whose previous peer went away.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UnboundRetirement {
    Bound(SocketAddr),
    Retired,
    RemoteDisconnected,
}

#[derive(Debug)]
pub struct Config {
    pub bind: SocketAddr,
    pub mode: Mode,
    pub key: PairingKey,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Stats {
    /// Monotonic observations frozen at the last authenticated link transition.
    #[cfg_attr(feature = "serde", serde(skip))]
    pub transition_ages: TransitionAges,
    pub peer: Option<SocketAddr>,
    #[cfg_attr(feature = "serde", serde(default))]
    pub remote_disconnected: bool,
    /// Current media binding is retained while its authenticated return path is unconfirmed.
    #[cfg_attr(feature = "serde", serde(default))]
    pub return_unconfirmed: bool,
    /// A live output owns the retained binding while outgoing audio and route starts are paused.
    #[cfg_attr(feature = "serde", serde(default))]
    pub receive_only: bool,
    pub sent_packets: u64,
    pub received_packets: u64,
    pub sent_signal_packets: u64,
    pub received_signal_packets: u64,
    pub lost_packets: u64,
    pub late_packets: u64,
    /// Peer-reported primary-delivery error in a resolved source cohort.
    /// Cohorts freeze every 250 ms; pending classification can delay a report.
    pub peer_error_permille: Option<u16>,
    /// Higher of the fresh inbound and peer-reported outbound audio error shares,
    /// in parts per thousand. Absent when neither direction has a recent sample.
    #[cfg_attr(feature = "serde", serde(default))]
    pub audio_error_permille: Option<u16>,
    pub playback_underruns: u64,
    pub queued_frames: usize,
    pub rtt_ms: Option<f32>,
    pub dropped_capture_frames: u64,
    pub dropped_playback_frames: u64,
    #[cfg_attr(feature = "serde", serde(default))]
    pub playback_recovery_pending_frames: usize,
    #[cfg_attr(feature = "serde", serde(default))]
    pub playback_recovery_spliced_frames: u64,
    /// Configured primary LC3 payload bitrate in bits per second. Excludes repair data and transport framing.
    #[cfg_attr(feature = "serde", serde(default))]
    pub lc3_target_bps: Option<u32>,
    /// Codec and primary payload target in bits per second of the most recent
    /// successful audio packet for the current link and capture source.
    #[cfg_attr(feature = "serde", serde(default))]
    pub tx_audio_encoding: Option<(SendCodec, u32)>,
    /// Encoding of a recent, successfully decoded primary from the current peer.
    #[cfg_attr(feature = "serde", serde(default))]
    pub rx_audio_encoding: Option<ReceivedAudioEncoding>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ReceivedAudioEncoding {
    pub codec: SendCodec,
    pub channels: u8,
    /// LC3 primary payload bits per second, excluding repair and framing bytes.
    /// The sender's Opus target cannot be inferred from its variable-size packets.
    pub bitrate_bps: Option<u32>,
}

/// The first stereo frame of a block on one continuous, selected-sink mix clock.
/// Renew the clock identity whenever that source timeline is replaced.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CaptureMixFrame {
    pub clock: u64,
    pub frame: u64,
}

/// The accepted end of an explicitly finishable capture interval.
#[cfg(feature = "audio-latency")]
#[derive(Clone, Copy, Debug)]
pub struct CaptureInterval {
    session: u64,
    source: u64,
    generation: u64,
    capture_generation: u64,
    end: u64,
    latest_capture_end_ns: Option<u64>,
    mix_end: Option<CaptureMixFrame>,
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

#[derive(Default)]
struct PeerAddress {
    retired_unbound: bool,
    transition_ages: TransitionAges,
    current: Option<Peer>,
    last_confirmed: Option<Peer>,
    pending_retry_until_us: u64,
    same_socket_retry_until_us: u64,
}

impl PeerAddress {
    fn bind(&mut self, peer: Option<Peer>, ages: TransitionAges) {
        // Repeated teardown keeps the original evidence until authentication
        // starts another generation with no observations.
        if peer.is_some() || self.current.is_some() {
            self.transition_ages = ages;
        }
        self.current = peer;
        if peer.is_some() {
            self.last_confirmed = peer;
        }
    }

    fn status(&self, remote_close: bool) -> (Option<SocketAddr>, bool, TransitionAges) {
        // The close marker may be raised before the receive worker retires the peer.
        (
            self.current.map(|p| p.addr),
            self.current.is_none() && remote_close,
            self.transition_ages,
        )
    }
}

#[derive(Default)]
struct CaptureWriteState {
    overrun: Option<CaptureOverrun>,
    end: Option<Arc<CaptureEnd>>,
}

// Capture provenance may name only a completely published binding. The audio
// generation itself changes earlier during authenticated peer publication.
const CAPTURE_BINDING_TRANSITION: u64 = u64::MAX;
// Absorbing proof-unavailable state after terminal Stop or counter exhaustion.
// It does not itself alter ordinary capture/transport admission.
const CAPTURE_BINDING_TERMINATED: u64 = u64::MAX - 1;

struct CaptureOverrun {
    first: Instant,
    last: Instant,
    samples: usize,
}

impl CaptureOverrun {
    fn observe(state: &mut Option<Self>, now: Instant, rejected: usize) -> bool {
        // Each callback can account for its own duration since the prior one.
        // Allow scheduling jitter of one half LC3 frame.
        let frames = (rejected / CHANNELS) as u64;
        let callback_ms = frames.saturating_mul(1000) / u64::from(SAMPLE_RATE);
        let continuity = Duration::from_millis(callback_ms + 5);
        if state.as_ref().is_some_and(|previous| {
            now.saturating_duration_since(previous.last) > continuity
        }) {
            *state = None;
        }
        let episode = state.get_or_insert(Self {
            first: now,
            last: now,
            samples: 0,
        });
        episode.samples = episode.samples.saturating_add(rejected.min(CAPTURE_STALE_SAMPLES));
        episode.last = now;
        episode.samples >= CAPTURE_STALE_SAMPLES
            && now.saturating_duration_since(episode.first) >= CAPTURE_STALE_TIME
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct SentEncoding {
    generation: u64,
    source: u64,
    codec: SendCodec,
    bitrate: u32,
}

struct Shared {
    socket: UdpSocket,
    addr: SocketAddr,
    mode: Mode,
    wire: Wire,
    start: Instant,
    #[cfg(feature = "audio-latency")]
    timing_origin: u64,
    #[cfg(feature = "audio-latency")]
    timing_session: u64,
    #[cfg(all(feature = "sender-stage-diagnostics", not(target_os = "android")))]
    sender_stages: sender_stage::Receipts,
    #[cfg(feature = "audio-latency")]
    latency: latency::Measurement,
    stopped: AtomicBool,
    connected: AtomicBool,
    bound_peer_present: AtomicBool,
    remote_disconnected: AtomicBool,
    peer: Mutex<PeerAddress>,
    media: media::MediaState,
    routes: routes::RouteState,
    preferences: audio_preferences::PreferenceState,
    send_codec: send_codec_preference::SendCodecState,
    audio_feedback: AtomicU64,
    feedback_receipt: feedback_receipt::FeedbackReceipt,
    local_quality_report: AtomicU64,
    peer_quality_report: AtomicU64,
    peer_opus_generation: AtomicU64,
    peer_opus_repeat_generation: AtomicU64,
    sent_encoding: Mutex<Option<SentEncoding>>,
    received_encoding: Mutex<Option<(ReceivedAudioEncoding, Instant)>>,
    tx_thread: OnceLock<thread::Thread>,
    capture: capture_queue::CaptureQueue,
    playback: SampleRing,
    playback_gain: playback_gain::PlaybackGain,
    playback_floor: AtomicUsize,
    playback_publication: Mutex<()>,
    playback_owner: playback_owner::State,
    capture_writing: Mutex<CaptureWriteState>,
    capture_reader: Mutex<CaptureReader>,
    capture_source: AtomicU64,
    capture_authority: capture_grant::Authority,
    capture_binding: AtomicU64,
    capture_expired: AtomicBool,
    playback_reading: AtomicBool,
    // Session lifetime, independent of peer/device reset and native write success.
    playback_source_claimed: AtomicBool,
    playback_startup_generation: AtomicU64,
    standby_delivery: standby_delivery::DeliveryState,
    playout: playout::Playout,
    sent: AtomicU64,
    received: AtomicU64,
    sent_signal: AtomicU64,
    received_signal: AtomicU64,
    lost: AtomicU64,
    late: AtomicU64,
    underruns: AtomicU64,
    audio_evidence: AudioEvidenceCounters,
    #[cfg(feature = "receive-burst-diagnostics")]
    receive_burst: receive_burst::Control,
    #[cfg(all(feature = "audio-latency", feature = "receive-burst-diagnostics"))]
    output_shortfall_fence: OutputShortfallFence,
    dropped_capture: AtomicU64,
    dropped_playback: AtomicU64,
    rtt_micros: AtomicU64,
    rtt_observed_ms: AtomicU64,
    rtt_evidence: rtt_evidence::Evidence,
    return_path: return_probe::Tx,
}

#[derive(Default)]
struct AudioEvidenceCounters {
    primary_wire_bytes: AtomicU64,
    history_payload_bytes: AtomicU64,
    repeat_wire_bytes: AtomicU64,
    repeat_packets: AtomicU64,
    repeat_deadline_expired: AtomicU64,
    original_frames: AtomicU64,
    fec_frames: AtomicU64,
    repeat_frames: AtomicU64,
    history_frames: AtomicU64,
    repair_after_deadline_frames: AtomicU64,
    plc_frames: AtomicU64,
    reorder_discarded_slots: AtomicU64,
    direct_expiry_discarded_slots: AtomicU64,
    retired_silent_frames: AtomicU64,
    render_pcm_frames: AtomicU64,
    render_starved_frames: AtomicU64,
    render_priming_frames: AtomicU64,
    render_startup_discarded_frames: AtomicU64,
    receive_worker_stall_us: AtomicU64,
    link_generation: AtomicU64,
    transmit_generation: AtomicU64,
    // Single transmit worker. Zero is unavailable, other values are session microseconds + 1.
    last_audio_submit: AtomicU64,
    tx_packet_ms: diagnostics::StageSample,
    tx_encode_us: diagnostics::StageSample,
    rx_decode: diagnostics::ReceiveStageSample,
    rx_quality: diagnostics::StageSample,
    #[cfg(feature = "audio-latency")]
    tx_capture_to_encode: diagnostics::StageBounds,
    capture_callback_conflict_frames: AtomicU64,
    render_callback_conflict_frames: AtomicU64,
    deadline_missing_slots: AtomicU64,
    deadline_miss_runs: AtomicU64,
    deadline_miss_multi_slot_runs: AtomicU64,
    deadline_miss_run_max_slots: AtomicU64,
}

impl AudioEvidenceCounters {
    /// Count successful audio handoffs, including fixed IP/UDP headers. A
    /// primary carrier's history is a subset of its bytes, never added twice.
    /// None identifies a standalone repeat; Some identifies a primary carrier.
    fn record_audio_handoff(
        &self,
        sent: bool,
        wire_bytes: usize,
        history_bytes: Option<usize>,
    ) -> bool {
        if sent {
            if let Some(history_bytes) = history_bytes {
                self.primary_wire_bytes
                    .fetch_add(wire_bytes as u64, Ordering::Relaxed);
                if history_bytes != 0 {
                    self.history_payload_bytes
                        .fetch_add(history_bytes as u64, Ordering::Relaxed);
                }
            } else {
                self.repeat_wire_bytes
                    .fetch_add(wire_bytes as u64, Ordering::Relaxed);
                self.repeat_packets.fetch_add(1, Ordering::Relaxed);
            }
        }
        sent
    }

    fn record_submit(&self, start: Instant, now: Instant) {
        let elapsed = now.saturating_duration_since(start).as_micros() as u64;
        self.last_audio_submit
            .store(elapsed.saturating_add(1), Ordering::Relaxed);
    }

    fn submit_age(&self, start: Instant, now: Instant, generation: u64) -> Option<u64> {
        if self.transmit_generation.load(Ordering::Acquire) != generation {
            return None;
        }
        let submitted = self
            .last_audio_submit
            .load(Ordering::Relaxed)
            .checked_sub(1)?;
        let now_us = now.checked_duration_since(start)?.as_micros() as u64;
        now_us.checked_sub(submitted).map(|us| us / 1000)
    }

    fn record_receive_interval(&self, previous_active: Option<Instant>, now: Instant) {
        if let Some(elapsed) = previous_active
            .map(|previous| now.saturating_duration_since(previous))
            .filter(|elapsed| *elapsed >= RECEIVE_STALL_THRESHOLD)
        {
            self.receive_worker_stall_us
                .fetch_add(elapsed.as_micros() as u64, Ordering::Relaxed);
        }
    }

    fn record_encode(&self, start: Instant, observed: Instant, samples: usize) {
        let now_ms = observed.saturating_duration_since(start).as_millis() as u64;
        if let Ok(elapsed_us) = u32::try_from(observed.elapsed().as_micros()) {
            self.tx_encode_us.record(now_ms, elapsed_us);
            self.tx_packet_ms
                .record(now_ms, (samples / codec::FRAME_SAMPLES * 10) as u32);
        }
    }

    fn reset_transmit_stages(&self, generation: u64) {
        self.last_audio_submit.store(0, Ordering::Relaxed);
        self.tx_encode_us.clear();
        self.tx_packet_ms.clear();
        #[cfg(feature = "audio-latency")]
        self.tx_capture_to_encode.clear();
        self.transmit_generation
            .store(generation, Ordering::Release);
    }

    fn reset_receive_stages(&self) {
        self.rx_decode.clear();
        self.rx_quality.clear();
    }

    fn record_decode(&self, start: Instant, evidence: codec::DecodeEvidence) {
        if let Some(timing) = evidence.primary_timing {
            self.rx_decode.record(start, timing);
        }
        for (counter, frames) in [
            (&self.original_frames, evidence.original_frames),
            (&self.retired_silent_frames, evidence.retired_silent_frames),
            (&self.fec_frames, evidence.fec_frames),
            (&self.repeat_frames, evidence.repeat_frames),
            (&self.history_frames, evidence.history_frames),
            (
                &self.repair_after_deadline_frames,
                evidence.repair_after_deadline_frames,
            ),
            (&self.plc_frames, evidence.plc_frames),
            (
                &self.reorder_discarded_slots,
                evidence.reorder_discarded_slots,
            ),
            (
                &self.direct_expiry_discarded_slots,
                evidence.direct_expiry_discarded_slots,
            ),
            (&self.deadline_missing_slots, evidence.deadline_misses.slots),
            (&self.deadline_miss_runs, evidence.deadline_misses.runs),
            (
                &self.deadline_miss_multi_slot_runs,
                evidence.deadline_misses.multi_slot_runs,
            ),
        ] {
            if frames != 0 {
                counter.fetch_add(frames, Ordering::Relaxed);
            }
        }
        if evidence.deadline_misses.longest_run_slots != 0 {
            self.deadline_miss_run_max_slots.fetch_max(
                evidence.deadline_misses.longest_run_slots,
                Ordering::Relaxed,
            );
        }
    }

    fn record_render(&self, requested_samples: usize, delivered: &playout::Rendered) {
        let rendered = delivered.samples / CHANNELS;
        if rendered != 0 {
            self.render_pcm_frames
                .fetch_add(rendered as u64, Ordering::Relaxed);
        }
        let missing = requested_samples / CHANNELS - rendered;
        if missing != 0 {
            let counter = if delivered.initial_prime {
                &self.render_priming_frames
            } else {
                &self.render_starved_frames
            };
            counter.fetch_add(missing as u64, Ordering::Relaxed);
        }
    }

    fn snapshot(&self, s: &Shared) -> AudioEvidence {
        let now_ms = s.elapsed_micros() / 1000;
        let tx_generation = self.transmit_generation.load(Ordering::Acquire);
        let mut evidence = AudioEvidence {
            primary_wire_bytes: self.primary_wire_bytes.load(Ordering::Relaxed),
            history_payload_bytes: self.history_payload_bytes.load(Ordering::Relaxed),
            repeat_wire_bytes: self.repeat_wire_bytes.load(Ordering::Relaxed),
            repeat_packets: self.repeat_packets.load(Ordering::Relaxed),
            repeat_deadline_expired: self.repeat_deadline_expired.load(Ordering::Relaxed),
            original_frames: self.original_frames.load(Ordering::Relaxed),
            fec_frames: self.fec_frames.load(Ordering::Relaxed),
            repeat_frames: self.repeat_frames.load(Ordering::Relaxed),
            history_frames: self.history_frames.load(Ordering::Relaxed),
            repair_after_deadline_frames: self.repair_after_deadline_frames.load(Ordering::Relaxed),
            plc_frames: self.plc_frames.load(Ordering::Relaxed),
            reorder_discarded_slots: self.reorder_discarded_slots.load(Ordering::Relaxed),
            direct_expiry_discarded_slots: self
                .direct_expiry_discarded_slots
                .load(Ordering::Relaxed),
            retired_silent_frames: self.retired_silent_frames.load(Ordering::Relaxed),
            render_pcm_frames: self.render_pcm_frames.load(Ordering::Relaxed),
            render_starved_frames: self.render_starved_frames.load(Ordering::Relaxed),
            render_priming_frames: self.render_priming_frames.load(Ordering::Relaxed),
            render_startup_discarded_frames: self
                .render_startup_discarded_frames
                .load(Ordering::Relaxed),
            receive_worker_stall_us: self.receive_worker_stall_us.load(Ordering::Relaxed),
            capture_fifo_frames: s.capture.len() / CHANNELS,
            playout_target_frames: s.playout_target_frames(),
            tx_packet_ms: self.tx_packet_ms.latest(now_ms),
            tx_encode_us: self.tx_encode_us.latest(now_ms),
            rx_decode: self.rx_decode.latest(now_ms),
            rx_quality: self
                .rx_quality
                .latest_with_age(now_ms)
                .map(|(value, age)| (value as u16, age)),
            #[cfg(feature = "audio-latency")]
            tx_capture_to_encode_us: self.tx_capture_to_encode.latest(
                s.timing_now(),
                s.latency.capture_after.load(Ordering::Acquire),
            ),
            #[cfg(not(feature = "audio-latency"))]
            tx_capture_to_encode_us: None,
            capture_callback_conflict_frames: self
                .capture_callback_conflict_frames
                .load(Ordering::Relaxed),
            render_callback_conflict_frames: self
                .render_callback_conflict_frames
                .load(Ordering::Relaxed),
            deadline_misses: codec::DeadlineMissEvidence {
                slots: self.deadline_missing_slots.load(Ordering::Relaxed),
                runs: self.deadline_miss_runs.load(Ordering::Relaxed),
                multi_slot_runs: self.deadline_miss_multi_slot_runs.load(Ordering::Relaxed),
                longest_run_slots: self.deadline_miss_run_max_slots.load(Ordering::Relaxed),
            },
        };
        if tx_generation != self.transmit_generation.load(Ordering::Acquire)
            || tx_generation != self.link_generation.load(Ordering::Acquire)
        {
            evidence.tx_packet_ms = None;
            evidence.tx_encode_us = None;
            evidence.tx_capture_to_encode_us = None;
        }
        evidence
    }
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
        let encoder = codec::PrimaryEncoder::new()?;
        let decoder = codec::PrimaryDecoder::new()?;
        socket.set_nonblocking(false)?;
        socket.set_read_timeout(Some(IDLE_RECEIVE_WAIT))?;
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
        let capture_authority = capture_grant::Authority::new(wire.epoch);
        let start = Instant::now();
        let inner = Arc::new(Shared {
            socket,
            addr,
            mode: config.mode,
            wire,
            start,
            #[cfg(feature = "audio-latency")]
            timing_origin: monotonic_ns(),
            #[cfg(feature = "audio-latency")]
            timing_session: latency::session_id(),
            #[cfg(all(feature = "sender-stage-diagnostics", not(target_os = "android")))]
            sender_stages: sender_stage::Receipts::default(),
            #[cfg(feature = "audio-latency")]
            latency: latency::Measurement::default(),
            stopped: AtomicBool::new(false),
            connected: AtomicBool::new(false),
            bound_peer_present: AtomicBool::new(false),
            remote_disconnected: AtomicBool::new(false),
            peer: Mutex::new(PeerAddress::default()),
            media: media::MediaState::default(),
            routes: routes::RouteState::default(),
            preferences: audio_preferences::PreferenceState::default(),
            send_codec: send_codec_preference::SendCodecState::default(),
            audio_feedback: AtomicU64::new(0),
            feedback_receipt: feedback_receipt::FeedbackReceipt::default(),
            local_quality_report: AtomicU64::new(0),
            peer_quality_report: AtomicU64::new(0),
            peer_opus_generation: AtomicU64::new(0),
            peer_opus_repeat_generation: AtomicU64::new(0),
            sent_encoding: Mutex::new(None),
            received_encoding: Mutex::new(None),
            tx_thread: OnceLock::new(),
            capture: capture_queue::CaptureQueue::new(4096),
            playback: SampleRing::playback(playout::BUFFER_SAMPLES),
            playback_gain: playback_gain::PlaybackGain::new(),
            playback_floor: AtomicUsize::new(0),
            playback_publication: Mutex::new(()),
            playback_owner: playback_owner::State::default(),
            capture_writing: Mutex::new(CaptureWriteState::default()),
            capture_reader: Mutex::new(CaptureReader::default()),
            capture_source: AtomicU64::new(0),
            capture_authority,
            capture_binding: AtomicU64::new(0),
            capture_expired: AtomicBool::new(false),
            playback_reading: AtomicBool::new(false),
            playback_source_claimed: AtomicBool::new(false),
            playback_startup_generation: AtomicU64::new(0),
            standby_delivery: standby_delivery::DeliveryState::default(),
            playout: playout::Playout::new(),
            sent: AtomicU64::new(0),
            received: AtomicU64::new(0),
            sent_signal: AtomicU64::new(0),
            received_signal: AtomicU64::new(0),
            lost: AtomicU64::new(0),
            late: AtomicU64::new(0),
            underruns: AtomicU64::new(0),
            audio_evidence: AudioEvidenceCounters::default(),
            #[cfg(feature = "receive-burst-diagnostics")]
            receive_burst: receive_burst::Control::new(start),
            #[cfg(all(feature = "audio-latency", feature = "receive-burst-diagnostics"))]
            output_shortfall_fence: OutputShortfallFence::default(),
            dropped_capture: AtomicU64::new(0),
            dropped_playback: AtomicU64::new(0),
            rtt_micros: AtomicU64::new(0),
            rtt_observed_ms: AtomicU64::new(0),
            rtt_evidence: rtt_evidence::Evidence::default(),
            return_path: Default::default(),
        });
        let tx_state = Arc::clone(&inner);
        let tx = thread::Builder::new()
            .name("airbridge-send".into())
            .spawn(move || {
                transmit_guarded(
                    &tx_state,
                    encoder,
                    |addr, kind, payload, retry| {
                        tx_state.send_with_retry(addr, kind, payload, retry, |packet| {
                            tx_state.socket.send_to(packet, addr)
                        })
                    },
                    |addr, kind, payload, allowed| tx_state.try_send_audio_repeat_guarded(addr, kind, payload, allowed),
                )
            })?;
        let _ = inner.tx_thread.set(tx.thread().clone());

        let rx_state = Arc::clone(&inner);
        let rx = match thread::Builder::new()
            .name("airbridge-receive".into())
            .spawn(move || receive(&rx_state, decoder))
        {
            Ok(worker) => worker,
            Err(error) => {
                inner.retire_capture_provenance();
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

    /// Opt a selected, offer-scoped session into bounded same-socket recovery.
    pub fn enable_same_socket_continuation(&self) {
        self.inner.return_path.enable();
    }

    /// Prepare an owner for a selected native output. Activate only after that device starts.
    /// Dropping or revoking the owner permanently invalidates that output instance.
    pub fn prepare_playback_owner(&self) -> Option<PlaybackOwner> {
        if self.inner.return_path.enabled() {
            PlaybackOwner::prepare(&self.inner)
        } else {
            None
        }
    }

    /// The incumbent output is still receiving, but ordinary bidirectional authority is paused.
    pub fn is_receive_only(&self) -> bool {
        self.inner.retained_playback_live()
    }

    /// Whether a retained receiver has no outgoing audio authorization.
    pub fn is_outgoing_paused(&self) -> bool {
        self.inner.playback_owner.retained()
    }

    /// Fence the outgoing source before a platform stop or replacement can block.
    pub fn revoke_capture_handoff(&self) {
        let s = &self.inner;
        // Retire provenance before platform shutdown can block. Only completed
        // source/peer publication can expose a successor authority.
        let _ = s.capture_authority.retire();
        s.return_path
            .revoke_source(s.capture_source.load(Ordering::Acquire));
        s.wake_sender();
    }

    /// Cheap readiness hint. A retained socket still needs a current authenticated peer.
    pub fn has_authenticated_peer(&self) -> bool {
        self.inner.connected.load(Ordering::Acquire) && !self.inner.stopped.load(Ordering::Acquire)
    }

    /// Whether the last completed peer binding should keep local audio devices open.
    /// Capture admission can pause while a binding is replaced.
    pub fn has_bound_peer(&self) -> bool {
        self.inner.bound_peer_present.load(Ordering::Acquire)
            && !self.inner.stopped.load(Ordering::Acquire)
    }

    /// Whether an established transport is worth keeping after the app's soft timeout.
    pub fn keep_socket_after_soft_timeout(&self) -> bool {
        let s = &self.inner;
        let peer = s.peer.lock().unwrap();
        s.soft_timeout_state(&peer) == SoftTimeoutState::Keep
    }

    /// Read the current transport decision without waiting for a peer update.
    pub fn try_soft_timeout_state(&self) -> Option<SoftTimeoutState> {
        let s = &self.inner;
        let peer = s.try_peer_address()?;
        Some(s.soft_timeout_state(&peer))
    }

    /// Confirm an established transport's soft timeout and retire it atomically.
    /// A current binding or eligible same-socket recovery keeps the session.
    /// Contention defers the decision. The caller joins workers separately.
    pub fn try_retire_expired_transport(&self) -> Option<SoftTimeoutState> {
        let s = &self.inner;
        let mut address = s.try_peer_address()?;
        let state = s.soft_timeout_state(&address);
        if state != SoftTimeoutState::Keep {
            address.retired_unbound = true;
            s.retire_capture_provenance();
            s.stopped.store(true, Ordering::Release);
            drop(address);
            s.wake_sender();
        }
        Some(state)
    }

    /// Retire this session on a confirmed absence or accepted Goodbye.
    /// A pending same-socket retry is not a binding. Contention defers the decision.
    /// Ordinary shutdown joins the workers separately, outside the peer lock.
    pub fn try_retire_if_unbound(&self) -> Option<UnboundRetirement> {
        let s = &self.inner;
        let mut address = s.try_peer_address()?;
        // An accepted Goodbye is published before the receiver clears its binding.
        let goodbye = s.remote_disconnected.load(Ordering::Acquire);
        if !goodbye {
            if let Some(peer) = address.current {
                return Some(UnboundRetirement::Bound(peer.addr));
            }
        }
        address.retired_unbound = true;
        s.retire_capture_provenance();
        s.stopped.store(true, Ordering::Release);
        drop(address);
        s.wake_sender();
        Some(if goodbye {
            UnboundRetirement::RemoteDisconnected
        } else {
            UnboundRetirement::Retired
        })
    }

    /// Discard audio queued for an old output route before starting a replacement device.
    pub fn reset_playback(&self) {
        self.inner.reset_playback();
    }

    /// Retire a stopped input before its replacement starts. Both platform
    /// source owners have quiesced at this point. The short lock only covers
    /// PCM consumption; capture callbacks never acquire it.
    pub fn retire_capture_source(&self) {
        self.revoke_capture_handoff();
        let s = &self.inner;
        {
            let mut reader = s.capture_reader.lock().unwrap();
            let mut writer = s.capture_writing.lock().unwrap();
            // A separate transition inside the owner lock prevents an earlier
            // revoke completion from reopening a newer concurrent retirement.
            let authority = s.capture_authority.retire();
            *writer = CaptureWriteState::default();
            reader.clear(&s.capture);
            s.capture.discard(usize::MAX);
            s.capture_expired.store(false, Ordering::Release);
            #[cfg(feature = "audio-latency")]
            self.reset_capture_timing();
            s.capture_source.fetch_add(1, Ordering::Release);
            if let Some(authority) = authority.filter(|_| !s.stopped.load(Ordering::Acquire)) {
                s.capture_authority.publish(authority);
            }
        }
        s.wake_sender();
    }

    /// Push whole stereo frames, returning the number of samples queued.
    /// Capture before authentication is discarded, with no pre-connection recording.
    pub fn push_capture(&self, samples: &[i16]) -> usize {
        self.push_capture_with::<CHANNELS>(samples, Instant::now, |_, _| {})
    }

    /// Snapshot destination authority before acquiring a native buffer. A retired
    /// snapshot stays retired; later publication cannot adopt a successor grant.
    pub fn capture_grant(&self) -> SendGrant {
        let s = &self.inner;
        let grant = s.capture_authority.grant();
        let source = s.capture_source.load(Ordering::Acquire);
        let ready = !s.stopped.load(Ordering::Acquire)
            && s.bound_peer_present.load(Ordering::Acquire)
            && !s.return_path.source_revoked(source);
        grant.restrict(ready
            && s.capture_authority.status(grant) == capture_grant::GrantStatus::Current)
    }

    /// A native activation may open only after its selected owner is committed.
    /// Retain this original grant through open/start and compare it again before
    /// starting callbacks; never reticket audio buffered by an opened backend.
    /// Same-peer transport renewal preserves this grant's source authority.
    pub fn capture_activation_grant(&self) -> Option<SendGrant> {
        let s = &self.inner;
        let before = s.capture_binding.load(Ordering::Acquire);
        if before == 0 || before >= CAPTURE_BINDING_TERMINATED {
            return None;
        }
        let grant = self.capture_grant();
        (s.capture_binding.load(Ordering::Acquire) == before
            && s.capture_authority.status(grant) == capture_grant::GrantStatus::Current)
            .then_some(grant)
    }

    /// A pending provider must stop waiting after permanent lifetime retirement,
    /// including the terminal authority fence before worker shutdown is visible.
    /// Initial authentication and transient same-peer publication are not ended.
    pub fn capture_activation_ended(&self) -> bool {
        self.inner.capture_authority.is_terminated()
            || self.inner.stopped.load(Ordering::Acquire)
    }

    pub fn begin_capture(&self, producer: &CaptureProducer) -> CaptureAcquisition {
        self.begin_capture_with_grant(producer, self.capture_grant())
    }

    /// Native callbacks use the grant installed before their stream started.
    /// These atomic observations neither grant permission nor measure driver age.
    pub fn begin_capture_with_grant(&self, producer: &CaptureProducer, grant: SendGrant) -> CaptureAcquisition {
        let s = &self.inner;
        let before = s.capture_binding.load(Ordering::Acquire);
        let acquired = CaptureAcquisition::new(producer, grant,
            (before != 0 && before < CAPTURE_BINDING_TERMINATED).then_some(before));
        if s.capture_binding.load(Ordering::Acquire) != before {
            acquired.withhold_binding()
        } else {
            acquired
        }
    }

    pub fn push_capture_with_provenance(&self, samples: &[i16], provenance: &CaptureProvenance) -> usize {
        self.push_capture_with_start_and_provenance::<CHANNELS>(
            samples, None, None, Some(provenance), Instant::now, |_, _| {},
        )
    }

    /// A pull-based source can leave its next fragment with the provider while the
    /// sender drains a burst. An oversized fragment must still make progress.
    pub fn capture_fragment_needs_drain(&self, samples: usize) -> bool {
        let queued = self.inner.capture.stored_len();
        queued >= codec::MAX_SAMPLES
            && samples != 0
            && samples <= CAPTURE_BURST_SAMPLES
            && queued > CAPTURE_BURST_SAMPLES - samples
    }

    #[cfg(feature = "audio-latency")]
    pub fn push_capture_timed(&self, samples: &[i16], timing: CaptureTiming) -> usize {
        self.push_capture_marked::<CHANNELS>(samples, self.capture_origin(timing))
    }

    #[cfg(feature = "audio-latency")]
    pub fn push_capture_timed_with_provenance(&self, samples: &[i16], timing: CaptureTiming, provenance: &CaptureProvenance) -> usize {
        self.push_capture_marked_with_provenance::<CHANNELS>(
            samples, self.capture_origin(timing), None, Some(provenance), |_, _| {},
        )
    }

    #[cfg(feature = "audio-latency")]
    fn capture_origin(&self, timing: CaptureTiming) -> Option<latency::CaptureOrigin> {
        timing.time_ns.checked_sub(self.inner.timing_origin)
            .filter(|_| timing.uncertainty_ns <= latency::MAX_CAPTURE_UNCERTAINTY_NS)
            .map(|time_ns| latency::CaptureOrigin::Timed(CaptureTiming { time_ns, ..timing }))
    }

    /// Admit stereo PCM and return a receipt for the exact prefix the FIFO accepted.
    #[cfg(feature = "audio-latency")]
    pub fn push_capture_interval(
        &self,
        samples: &[i16],
        timing: Option<CaptureTiming>,
    ) -> (usize, Option<CaptureInterval>) {
        self.admit_capture_interval(samples, timing, None)
    }

    #[cfg(feature = "audio-latency")]
    pub fn push_capture_interval_with_provenance(&self, samples: &[i16], timing: Option<CaptureTiming>, provenance: &CaptureProvenance) -> (usize, Option<CaptureInterval>) {
        self.admit_capture_interval_with_provenance(samples, timing, None, Some(provenance))
    }

    /// Admit a selected program mix with its original positions on the sink
    /// clock. The optional capture stamp independently describes timing error.
    #[cfg(feature = "audio-latency")]
    pub fn push_capture_mix_interval(
        &self,
        samples: &[i16],
        timing: Option<CaptureTiming>,
        position: CaptureMixFrame,
    ) -> (usize, Option<CaptureInterval>) {
        self.admit_capture_interval(samples, timing, Some(position))
    }

    #[cfg(feature = "audio-latency")]
    pub fn push_capture_mix_interval_with_provenance(&self, samples: &[i16], timing: Option<CaptureTiming>, position: CaptureMixFrame, provenance: &CaptureProvenance) -> (usize, Option<CaptureInterval>) {
        self.admit_capture_interval_with_provenance(samples, timing, Some(position), Some(provenance))
    }

    #[cfg(feature = "audio-latency")]
    fn admit_capture_interval(
        &self,
        samples: &[i16],
        timing: Option<CaptureTiming>,
        position: Option<CaptureMixFrame>,
    ) -> (usize, Option<CaptureInterval>) {
        self.admit_capture_interval_with_provenance(samples, timing, position, None)
    }

    #[cfg(feature = "audio-latency")]
    fn admit_capture_interval_with_provenance(
        &self,
        samples: &[i16],
        timing: Option<CaptureTiming>,
        position: Option<CaptureMixFrame>,
        provenance: Option<&CaptureProvenance>,
    ) -> (usize, Option<CaptureInterval>) {
        let s = &self.inner;
        let origin = timing.and_then(|timing| self.capture_origin(timing));
        let mut receipt = None;
        let accepted = self.push_capture_marked_with_provenance::<CHANNELS>(samples, origin, position, provenance, |_, written| {
            if written != 0 {
                receipt = Some(CaptureInterval {
                    session: s.timing_session,
                    source: s.capture_source.load(Ordering::Acquire),
                    generation: s.audio_evidence.link_generation.load(Ordering::Acquire),
                    capture_generation: s.capture.idle_generation(),
                    end: s.capture.write_position().wrapping_add(written as u64),
                    mix_end: position.and_then(|start| {
                        start.frame.checked_add((written / CHANNELS) as u64)
                            .map(|frame| CaptureMixFrame { frame, ..start })
                    }),
                    latest_capture_end_ns: timing.filter(|_| origin.is_some()).and_then(|stamp| {
                        let frames = (written / CHANNELS) as u128;
                        let duration = u64::try_from(frames * 1_000_000_000 / u128::from(SAMPLE_RATE)).ok()?;
                        stamp.time_ns.checked_add(stamp.uncertainty_ns)?.checked_add(duration)
                    }),
                });
            }
        });
        (accepted, receipt)
    }

    /// Finish the last accepted interval after its source has confirmed end of input.
    /// The sender drains the prefix in order, including a partial native codec unit.
    #[cfg(feature = "audio-latency")]
    pub fn finish_capture_interval(&self, interval: CaptureInterval) {
        self.finish_capture_interval_at(interval, Instant::now());
    }

    #[cfg(feature = "audio-latency")]
    fn finish_capture_interval_at(&self, interval: CaptureInterval, confirmed: Instant) {
        let s = &self.inner;
        let mut reader = s.capture_reader.lock().unwrap();
        let mut writer = s.capture_writing.lock().unwrap();
        if !s.stopped.load(Ordering::Acquire)
            && s.connected.load(Ordering::Acquire)
            && !s.capture_expired.load(Ordering::Acquire)
            && s.timing_session == interval.session
            && s.capture_source.load(Ordering::Acquire) == interval.source
            && s.audio_evidence.link_generation.load(Ordering::Acquire) == interval.generation
            && s.capture.idle_generation() == interval.capture_generation
            && s.capture.write_position() == interval.end
        {
            let end = Arc::new(CaptureEnd::new(
                interval.end, confirmed, interval.latest_capture_end_ns, interval.mix_end,
            ));
            reader.finish(&s.capture, Arc::clone(&end));
            writer.end = Some(end);
            // The next interval needs its own proof. This also consumes the
            // receipt even if the sender has already removed its boundary.
            s.capture.revoke_idle();
            s.wake_sender();
        }
    }

    #[cfg(feature = "audio-latency")]
    pub fn set_native_capture_timing_route(&self, route: u64, retire: bool) {
        let s = &self.inner;
        if route == 0 {
            return;
        }
        if retire {
            if s.latency
                .native_capture_route
                .compare_exchange(route, 0, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
            {
                self.reset_capture_timing();
            }
        } else {
            self.reset_capture_timing();
            s.latency
                .native_capture_route
                .store(route, Ordering::Release);
        }
    }

    /// An earlier sender clock observation in the session's monotonic coordinate.
    /// Keep it for the *next* callback. The current callback may already have started.
    #[cfg(feature = "audio-latency")]
    pub fn observe_native_capture_witness(&self, route: u64) -> u64 {
        let s = &self.inner;
        if route != 0
            && s.latency.native_capture_route.load(Ordering::Acquire) == route
            && s.latency.peer_support.load(Ordering::Acquire)
        {
            let tick = s.latency.native_sender_tick.load(Ordering::Acquire);
            if tick >= s.latency.capture_after.load(Ordering::Acquire) {
                return tick;
            }
        }
        0
    }

    #[cfg(feature = "audio-latency")]
    pub fn push_capture_witnessed(&self, samples: &[i16], route: u64, before_ns: u64) -> usize {
        self.push_capture_marked::<CHANNELS>(samples, self.capture_witness(route, before_ns))
    }

    #[cfg(feature = "audio-latency")]
    pub fn push_capture_witnessed_with_provenance(&self, samples: &[i16], route: u64, before_ns: u64, provenance: &CaptureProvenance) -> usize {
        self.push_capture_marked_with_provenance::<CHANNELS>(
            samples, self.capture_witness(route, before_ns), None, Some(provenance), |_, _| {},
        )
    }

    /// Admit one native mono callback and return the number of frames queued.
    /// Both output lanes are written together so the rejected tail is counted once.
    #[cfg(feature = "audio-latency")]
    pub fn push_mono_capture_witnessed(
        &self,
        samples: &[i16],
        route: u64,
        before_ns: u64,
    ) -> usize {
        self.push_capture_marked::<1>(samples, self.capture_witness(route, before_ns)) / CHANNELS
    }

    #[cfg(feature = "audio-latency")]
    pub fn push_mono_capture_witnessed_with_provenance(&self, samples: &[i16], route: u64, before_ns: u64, provenance: &CaptureProvenance) -> usize {
        self.push_capture_marked_with_provenance::<1>(
            samples, self.capture_witness(route, before_ns), None, Some(provenance), |_, _| {},
        ) / CHANNELS
    }

    #[cfg(feature = "audio-latency")]
    fn capture_witness(&self, route: u64, before_ns: u64) -> Option<latency::CaptureOrigin> {
        let active_route = self
            .inner
            .latency
            .native_capture_route
            .load(Ordering::Acquire);
        std::num::NonZeroU64::new(route)
            .filter(|route| route.get() == active_route && before_ns != 0)
            .map(|route| latency::CaptureOrigin::Since { before_ns, route })
    }

    #[cfg(feature = "audio-latency")]
    fn push_capture_marked<const INPUT_CHANNELS: usize>(
        &self,
        samples: &[i16],
        origin: Option<latency::CaptureOrigin>,
    ) -> usize {
        self.push_capture_marked_with::<INPUT_CHANNELS>(samples, origin, None, |_, _| {})
    }

    #[cfg(feature = "audio-latency")]
    fn push_capture_marked_with<const INPUT_CHANNELS: usize>(
        &self,
        samples: &[i16],
        origin: Option<latency::CaptureOrigin>,
        position: Option<CaptureMixFrame>,
        publish: impl FnOnce(usize, usize),
    ) -> usize {
        self.push_capture_marked_with_provenance::<INPUT_CHANNELS>(samples, origin, position, None, publish)
    }

    #[cfg(feature = "audio-latency")]
    fn push_capture_marked_with_provenance<const INPUT_CHANNELS: usize>(
        &self,
        samples: &[i16],
        origin: Option<latency::CaptureOrigin>,
        position: Option<CaptureMixFrame>,
        provenance: Option<&CaptureProvenance>,
        publish: impl FnOnce(usize, usize),
    ) -> usize {
        let Some(origin) = origin else {
            return self.push_capture_with_start_and_provenance::<INPUT_CHANNELS>(samples, None, position, provenance, Instant::now, publish);
        };
        let s = &self.inner;
        let epoch = s.latency.epoch.load(Ordering::Acquire);
        let earliest_ns = match origin {
            latency::CaptureOrigin::Timed(stamp) => Some((s.timing_origin + stamp.time_ns).saturating_sub(stamp.uncertainty_ns)),
            _ => None,
        };
        self.push_capture_with_start_and_provenance::<INPUT_CHANNELS>(samples, earliest_ns, position, provenance, Instant::now, |cursor, written| {
            publish(cursor, written);
            let cutoff = s.latency.capture_after.load(Ordering::Acquire);
            let mark = latency::CaptureMark {
                cursor,
                origin,
                epoch,
            };
            if written != 0
                && origin.fits_capture_slot(cutoff)
                && s.latency.peer_support.load(Ordering::Acquire)
                && s.latency
                    .capture
                    .load()
                    .is_none_or(|previous| mark.can_replace(previous, cutoff))
            {
                #[cfg(all(feature = "sender-stage-diagnostics", not(target_os = "android")))]
                {
                    let scope=sender_stage::Scope::current(s);
                    let stage=(scope.epoch==epoch).then(||sender_stage::CaptureStage {scope,staged:s.timing_now()});
                    s.latency.capture.store_staged(mark,stage);
                }
                #[cfg(not(all(feature = "sender-stage-diagnostics", not(target_os = "android"))))]
                s.latency.capture.store(mark);
            }
        })
    }

    fn push_capture_with<const INPUT_CHANNELS: usize>(
        &self,
        samples: &[i16],
        now: impl FnOnce() -> Instant,
        publish: impl FnOnce(usize, usize),
    ) -> usize {
        self.push_capture_with_start::<INPUT_CHANNELS>(samples, None, None, now, publish)
    }

    fn push_capture_with_start<const INPUT_CHANNELS: usize>(
        &self,
        samples: &[i16],
        earliest_start_ns: Option<u64>,
        position: Option<CaptureMixFrame>,
        now: impl FnOnce() -> Instant,
        publish: impl FnOnce(usize, usize),
    ) -> usize {
        self.push_capture_with_start_and_provenance::<INPUT_CHANNELS>(
            samples, earliest_start_ns, position, None, now, publish,
        )
    }

    fn push_capture_with_start_and_provenance<const INPUT_CHANNELS: usize>(
        &self,
        samples: &[i16],
        earliest_start_ns: Option<u64>,
        position: Option<CaptureMixFrame>,
        provenance: Option<&CaptureProvenance>,
        now: impl FnOnce() -> Instant,
        publish: impl FnOnce(usize, usize),
    ) -> usize {
        let s = &self.inner;
        let source = s.capture_source.load(Ordering::Acquire);
        let current = || {
            !s.stopped.load(Ordering::Acquire) && s.connected.load(Ordering::Acquire)
                && s.return_path.permits_capture(
                    s.return_scope(s.audio_evidence.link_generation.load(Ordering::Acquire), source),
                    return_probe::now,
                )
        };
        if !current() {
            return 0;
        }
        let sample_count = samples.len() * (CHANNELS / INPUT_CHANNELS);
        let Ok(mut writer) = s.capture_writing.try_lock() else {
            s.audio_evidence
                .capture_callback_conflict_frames
                .fetch_add((sample_count / CHANNELS) as u64, Ordering::Relaxed);
            return 0;
        };
        if source != s.capture_source.load(Ordering::Acquire) || !current() {
            s.dropped_capture.fetch_add((sample_count / CHANNELS) as u64, Ordering::Relaxed);
            return 0;
        }
        // Until the sender clears an expired queue, all of its published data
        // is stale. Do not mix fresh input into that queue during the discard.
        let mut resumed = false;
        let accepted = if s.capture_expired.load(Ordering::Acquire) {
            0
        } else {
            let accepted = s
                .capture
                .push_interleaved_with_provenance::<INPUT_CHANNELS>(samples, provenance, |cursor, written| {
                    if written != 0 {
                        if let Some(end) = writer.end.take() {
                            end.resume(earliest_start_ns, position);
                            resumed = true;
                        }
                    }
                    publish(cursor, written);
                });
            let rejected = (sample_count - accepted) & !1;
            if accepted != 0 {
                writer.overrun = None;
            }
            if rejected != 0 {
                // Inspect a bounded prefix of rejected whole frames. Only witnessed
                // competing signal can invalidate already admitted program.
                let start = accepted / CHANNELS * INPUT_CHANNELS;
                let inspected = rejected.min(CAPTURE_STALE_SAMPLES);
                let end = start + inspected / CHANNELS * INPUT_CHANNELS;
                if samples[start..end].iter().any(|&v| v != 0) {
                    if CaptureOverrun::observe(&mut writer.overrun, now(), rejected) {
                        writer.overrun = None;
                        s.capture_expired.store(true, Ordering::Release);
                    }
                } else {
                    writer.overrun = None;
                }
            }
            accepted
        };
        s.dropped_capture.fetch_add(
            ((sample_count - accepted) / CHANNELS) as u64,
            Ordering::Relaxed,
        );
        if resumed || s.capture.len() >= PACKET_SAMPLES || s.capture_expired.load(Ordering::Relaxed) {
            s.wake_sender();
        }
        accepted
    }

    /// Set local output gain for this audio session, clamped to 100–200 percent.
    /// A session rebound to a different authenticated peer epoch must be replaced
    /// before it can use a per-peer setting again.
    pub fn set_playback_gain_percent(&self, percent: u32) {
        self.inner.playback_gain.set_percent(percent);
    }

    /// Size the next adjustable speaker write so a pending short sound starts
    /// as soon as its priming interval ends, even partway through a device window.
    pub fn playback_write_frames(&self, limit: usize) -> usize {
        self.inner.playout.write_frames(
            &self.inner.playback,
            limit,
            self.inner.playout_target_frames(),
        )
    }

    /// Fill the device buffer and return the number of source samples rendered.
    /// On exhaustion the output can include a brief release into silence.
    pub fn pull_playback(&self, samples: &mut [i16]) -> usize {
        self.consume_playback(samples, true).samples
    }

    #[cfg(feature = "audio-latency")]
    pub fn pull_playback_timed(&self, samples: &mut [i16]) -> PlaybackTiming {
        let entry = self.inner.playback.demand_callback_entry(samples.len() / CHANNELS);
        let route_epoch = self.inner.playout.recovery_epoch();
        self.consume_timed_playback(samples, route_epoch, entry).1
    }

    #[cfg(feature = "audio-latency")]
    fn consume_timed_playback(
        &self,
        samples: &mut [i16],
        route_epoch: u64,
        entry: Option<ring::DemandCallbackEntry>,
    ) -> (playout::Rendered, PlaybackTiming, bool) {
        self.consume_timed_supported::<false>(samples, route_epoch, entry, |_, _, _, _| {})
    }

    #[cfg(feature = "audio-latency")]
    fn consume_timed_supported<const TRACE: bool>(
        &self,
        samples: &mut [i16],
        route_epoch: u64,
        entry: Option<ring::DemandCallbackEntry>,
        support: impl FnMut(usize, usize, usize, bool),
    ) -> (playout::Rendered, PlaybackTiming, bool) {
        self.consume_playback_supported::<TRACE, _>(samples, true, entry, support, |rendered, observed| {
            let mut timing = self.playback_timing(&rendered, route_epoch);
            timing.startup_eligible = observed && rendered.initial_prime && rendered.samples == 0;
            (rendered, timing, observed)
        })
        .unwrap_or_else(|| {
            (
                playout::Rendered::default(),
                PlaybackTiming {
                    route_epoch,
                    session: self.inner.timing_session,
                    ..PlaybackTiming::default()
                },
                false,
            )
        })
    }

    #[cfg(feature = "audio-latency")]
    fn playback_timing(&self, rendered: &playout::Rendered, route_epoch: u64) -> PlaybackTiming {
        let s = &self.inner;
        let epoch = s.latency.epoch.load(Ordering::Acquire);
        let marker = s
            .latency
            .playback
            .latest_match(s.playback.read_cursor(), |mut tag| {
                if tag.route_epoch != route_epoch || tag.epoch != epoch
                    || !s.latency.presentation_current(tag.commitment)
                {
                    return None;
                }
                let (frame, interpolation) = rendered.source?.output_for(tag.cursor)?;
                tag.timing.uncertainty_ns = tag.timing.uncertainty_ns.checked_add(interpolation)?;
                Some((frame, tag))
            })
            .into_iter()
            .chain(s.standby_marker(rendered, route_epoch, epoch))
            .max_by_key(|(output_frame, _)| *output_frame)
            .filter(|(_, tag)| {
                if route_epoch != s.playout.recovery_epoch()
                    || epoch != s.latency.epoch.load(Ordering::Acquire)
                    || !s.latency.presentation_current(tag.commitment)
                {
                    return false;
                }
                let key = tag.timing.time_ns.wrapping_add(1);
                s.latency.last_rendered.swap(key, Ordering::Relaxed) != key
            });
        PlaybackTiming {
            samples: rendered.samples,
            marker,
            route_epoch,
            session: s.timing_session,
            startup_eligible: false,
        }
    }

    /// The ordinary playback operation with an optional private receive-burst observation.
    #[cfg(all(feature = "audio-latency", feature = "receive-burst-diagnostics"))]
    pub fn pull_playback_timed_for_output(
        &self,
        samples: &mut [i16],
        route: u64,
    ) -> (PlaybackTiming, Option<OutputShortfall>) {
        let shared = &self.inner;
        let requested_frames = samples.len() / CHANNELS;
        let entry = shared.playback.demand_callback_entry(requested_frames);
        let control = &shared.receive_burst;
        let mut open = control
            .render
            .begin(control.generation(), route, requested_frames as u64);
        // Ring cursors are interleaved sample ordinals, always whole stereo frames.
        let scalars = open.as_ref().map(|_| RenderScalars {
            read_before: shared.playback.read_cursor() as u64,
            write_before: shared.playback.write_cursor() as u64,
            floor: shared.playback_floor.load(Ordering::Acquire) as u64,
            recovery_frames: shared.playout.recovery_frames() as u64,
            ..RenderScalars::default()
        });
        let revision = shared.output_shortfall_fence.current();
        let epoch = shared.playout.recovery_epoch();
        let (rendered, timing, observed) = if let Some((open, mut watch, device)) = open.as_mut()
            .and_then(|open| { let device = shared.playout.device_generation(); open.watched(route, device, epoch).map(|watch| (open, watch, device)) }) {
            let result = self.consume_timed_supported::<true>(samples, epoch, entry,
                |cursor, count, frame, right| watch.support(cursor, count, frame, right));
            if result.2 && result.0.dropped_frames == 0 && shared.playout.device_generation() == device {
                open.hit = watch.finish(|start, frame| result.0.source
                    .is_some_and(|map| map.validates_first_support(start, frame)));
            }
            result
        } else {
            self.consume_timed_playback(samples, epoch, entry)
        };
        let furnished_frames = timing.samples / CHANNELS;
        let shortfall =
            if observed && !rendered.initial_prime && furnished_frames < requested_frames {
                self.output_shortfall_scope()
                    .filter(|scope| Some(scope.1) == revision)
                    .zip(u32::try_from(requested_frames).ok())
                    .map(|(scope, requested_frames)| OutputShortfall {
                        scope,
                        requested_frames,
                        furnished_frames: furnished_frames as u32,
                    })
            } else {
                None
            };
        if let (Some(open), Some(mut scalars)) = (open, scalars) {
            scalars.read_after = shared.playback.read_cursor() as u64;
            scalars.write_after = shared.playback.write_cursor() as u64;
            scalars.delivered_frames = furnished_frames as u64;
            scalars.trimmed_frames = rendered.dropped_frames as u64;
            scalars.initial_prime = rendered.initial_prime;
            if shared.playout.recovery_epoch() == epoch {
                open.finish(control.generation(), route, scalars, shortfall.is_some() && rendered.underrun);
            }
        }
        (timing, shortfall)
    }

    #[cfg(all(feature = "audio-latency", feature = "receive-burst-diagnostics"))]
    pub fn output_shortfall_scope(&self) -> Option<(u64, u64)> {
        let inner = &self.inner;
        let revision = inner.output_shortfall_fence.current()?;
        let link = inner.audio_evidence.link_generation.load(Ordering::Acquire);
        (link != 0
            && !inner.stopped.load(Ordering::Acquire)
            && inner.connected.load(Ordering::Acquire)
            && inner.output_shortfall_fence.current() == Some(revision))
        .then_some((link, revision))
    }

    #[cfg(feature = "audio-latency")]
    pub fn presentation_latency(
        &self,
        timing: PlaybackTiming,
        device: DeviceFrameTime,
    ) -> Option<LatencyBounds> {
        self.presentation_latency_before_return(timing, device, || {})
    }

    #[cfg(feature = "audio-latency")]
    fn presentation_latency_before_return(
        &self,
        timing: PlaybackTiming,
        mut device: DeviceFrameTime,
        before_return: impl FnOnce(),
    ) -> Option<LatencyBounds> {
        let s = &self.inner;
        let (offset, tag) = timing.marker?;
        if offset != device.frame_offset
            || timing.session != s.timing_session
            || timing.route_epoch != s.playout.recovery_epoch()
        {
            return None;
        }
        device.time_ns = device.time_ns.checked_sub(s.timing_origin)?;
        #[cfg(feature = "receive-burst-diagnostics")]
        let generation = s.receive_burst.tag_window_generation();
        #[cfg(feature = "receive-burst-diagnostics")]
        let result = match generation {
            Some(generation) => {
                s.latency
                    .present_for_diagnostic(tag, device, s.timing_now(), Some(generation))
            }
            None => s.latency.present(tag, device, s.timing_now()),
        };
        #[cfg(not(feature = "receive-burst-diagnostics"))]
        let result = s.latency.present(tag, device, s.timing_now());
        before_return();
        if timing.route_epoch != s.playout.recovery_epoch() || s.return_path.unconfirmed()
            || !s.latency.presentation_current(tag.commitment)
        {
            return None;
        }
        #[cfg(feature = "receive-burst-diagnostics")]
        if let Some(generation) = generation {
            self.record_qualified_stage(generation);
        }
        result
    }

    #[cfg(all(feature = "audio-latency", feature = "receive-burst-diagnostics"))]
    fn record_qualified_stage(&self, generation: u64) {
        let s = &self.inner;
        let route = s.playout.recovery_epoch();
        let Some(stage) = s.latency.qualified_stage(generation, route, s.timing_now()) else {
            return;
        };
        let Some(presentation_ns) = s.timing_origin.checked_add(stage.device.time_ns) else {
            return;
        };
        if s.playout.recovery_epoch() == route
            && s.latency.presentation_current(stage.tag.commitment)
        {
            s.receive_burst.record_qualified_stage(
                generation,
                stage.tag,
                presentation_ns,
                stage.device.uncertainty_ns,
                stage.bounds,
                (stage.evidence_epoch, stage.handoff_generation),
            );
        }
    }

    #[cfg(feature = "audio-latency")]
    pub fn latest_presentation_latency(&self) -> Option<LatencyBounds> {
        self.latest_presentation_snapshot()
            .observation
            .map(|observation| observation.reading.bounds)
    }

    #[cfg(feature = "audio-latency")]
    pub fn latest_presentation_snapshot(&self) -> LatencySnapshot {
        let s = &self.inner;
        let mut snapshot = s.latency.presentation_snapshot(
            || s.playout.recovery_epoch(),
            || s.timing_now(),
            s.timing_session,
            s.timing_origin,
        );
        #[cfg(feature = "receive-burst-diagnostics")]
        if let Some(generation) = s.receive_burst.tag_window_generation() {
            self.record_qualified_stage(generation);
        }
        if s.return_path.unconfirmed() {
            snapshot.observation = None;
        }
        snapshot
    }

    #[cfg(feature = "audio-latency")]
    pub fn latest_peer_presentation_latency(&self) -> Option<LatencyBounds> {
        self.latest_peer_presentation_snapshot()
            .observation
            .map(|observation| observation.reading.bounds)
    }

    #[cfg(feature = "audio-latency")]
    pub fn latest_peer_presentation_snapshot(&self) -> LatencySnapshot {
        let s = &self.inner;
        let mut snapshot = s.latency.peer_presentation_snapshot(
            || s.audio_evidence.link_generation.load(Ordering::Acquire),
            || s.timing_now(),
            s.timing_session,
            s.timing_origin,
        );
        if s.return_path.unconfirmed() {
            snapshot.observation = None;
        }
        snapshot
    }

    /// PC-only opt-in witness of the first accepted tagged-primary handoff.
    /// This observer neither extends nor changes the qualified peer receipt.
    #[cfg(all(feature = "sender-stage-diagnostics", not(target_os = "android")))]
    pub fn sender_stage_snapshot(&self) -> Option<SenderStageObservation> {
        self.sender_stage_snapshot_before_publish(|| {})
    }

    #[cfg(all(feature = "sender-stage-diagnostics", not(target_os = "android")))]
    fn sender_stage_snapshot_before_publish(&self, before_publish: impl FnOnce()) -> Option<SenderStageObservation> {
        let s=&self.inner;
        if s.stopped.load(Ordering::Acquire) || !s.connected.load(Ordering::Acquire) {return None;}
        let scope=sender_stage::Scope::current(s);
        let peer=self.latest_peer_presentation_snapshot();
        let result=s.sender_stages.join(peer,scope,s.timing_now(),s.timing_origin)?;
        if self.latest_peer_presentation_snapshot()!=peer {return None;}
        before_publish();
        let now=s.timing_origin.checked_add(s.timing_now())?;
        (now<result.expires_at_ns && !s.stopped.load(Ordering::Acquire)
            && s.connected.load(Ordering::Acquire)
            && sender_stage::Scope::current(s)==scope
            && !s.return_path.unconfirmed()).then_some(result)
    }

    #[cfg(feature = "audio-latency")]
    pub fn invalidate_presentation_latency(&self) {
        self.inner.latency.invalidate_at(|| self.inner.timing_now());
    }

    /// The active output stream moved to another device without reopening.
    #[cfg(feature = "audio-latency")]
    pub fn output_presentation_moved(&self) {
        self.inner
            .latency
            .output_moved_at(|| self.inner.timing_now());
    }

    #[cfg(feature = "audio-latency")]
    pub fn reset_capture_timing(&self) {
        let s = &self.inner;
        s.latency
            .capture_after
            .fetch_max(s.timing_now(), Ordering::Release);
        s.capture.revoke_idle();
        s.latency.clear_peer_receipt();
    }

    pub fn queued_playback_frames(&self) -> usize {
        self.inner.playback.len().min(playout::BUFFER_SAMPLES) / CHANNELS
    }

    /// Maintain the queue while playback is closed without counting it as rendering.
    pub fn discard_inactive_playback(&self) {
        self.consume_playback(&mut [0; PACKET_SAMPLES], false);
    }

    fn consume_playback(&self, samples: &mut [i16], rendering: bool) -> playout::Rendered {
        self.consume_playback_with(samples, rendering, |rendered, _| {
            #[cfg(feature = "audio-latency")]
            self.inner
                .latency
                .playback
                .discard_before(self.inner.playback.read_cursor());
            rendered
        })
        .unwrap_or_default()
    }

    fn consume_playback_with<T>(
        &self,
        samples: &mut [i16],
        rendering: bool,
        finish: impl FnOnce(playout::Rendered, bool) -> T,
    ) -> Option<T> {
        let entry = if rendering {
            self.inner.playback.demand_callback_entry(samples.len() / CHANNELS)
        } else {
            None
        };
        self.consume_playback_entered_with(samples, rendering, entry, finish)
    }

    fn consume_playback_entered_with<T>(
        &self,
        samples: &mut [i16],
        rendering: bool,
        entry: Option<ring::DemandCallbackEntry>,
        finish: impl FnOnce(playout::Rendered, bool) -> T,
    ) -> Option<T> {
        self.consume_playback_supported::<false, _>(samples, rendering, entry, |_, _, _, _| {}, finish)
    }

    fn consume_playback_supported<const TRACE: bool, T>(
        &self,
        samples: &mut [i16],
        rendering: bool,
        entry: Option<ring::DemandCallbackEntry>,
        support: impl FnMut(usize, usize, usize, bool),
        finish: impl FnOnce(playout::Rendered, bool) -> T,
    ) -> Option<T> {
        // The entry ticket precedes diagnostics and DSP. A cue cannot backdate
        // itself after the callback spends time rendering its ordinary prefix.
        let s = &self.inner;
        let device_generation = s.playout.device_generation();
        let binding = s.audio_evidence.link_generation.load(Ordering::Acquire);
        let route = s.playout.recovery_epoch();
        let owned = s.playback_owner.has_owner_history();
        let retained = s.playback_owner.retained_id();
        let same_route = || binding == s.audio_evidence.link_generation.load(Ordering::Acquire)
            && route == s.playout.recovery_epoch();
        let _guard = match CallbackGuard::try_acquire_playback(s) {
            Ok(guard) => guard,
            Err(blocked) => {
                samples.fill(0);
                #[cfg(test)]
                tests::primary_return_blackout::playback_conflict(
                    tests::primary_return_blackout::ConflictStage::Busy, s,
                );
                // A rejected callback never takes a blocking lock. Only a
                // conflicting callback and an output reset share this fence.
                let _conflict = if owned {
                    Some(s.playback_owner.try_conflict()?)
                } else {
                    None
                };
                if blocked == playback_owner::ReadBlocked::Transition
                    || !same_route()
                    || !s.playback_owner.publication_ready()
                    || (retained != 0 && !s.retained_playback_live())
                {
                    return None;
                }
                #[cfg(test)]
                tests::primary_return_blackout::playback_conflict(
                    tests::primary_return_blackout::ConflictStage::Scoped, s,
                );
                let live = s.playback_live();
                if samples.len() >= CHANNELS {
                    s.invalidate_standby();
                    if rendering && !s.stopped.load(Ordering::Acquire) && live {
                        s.playback.interrupt_demand_callback();
                    } else {
                        s.playback.break_demand_continuity();
                    }
                    s.playout.interrupt_device_buffer();
                }
                if rendering && live {
                    s.audio_evidence.render_callback_conflict_frames
                        .fetch_add((samples.len() / CHANNELS) as u64, Ordering::Relaxed);
                }
                return None;
            }
        };
        if owned && !same_route() {
            samples.fill(0);
            return Some(finish(playout::Rendered::default(), false));
        }
        if !s.playback_live() {
            if owned || retained != 0 || !s.playback_owner.publication_ready() {
                samples.fill(0);
                return Some(finish(playout::Rendered::default(), false));
            }
            s.invalidate_standby();
            s.playout.stop_device_buffer();
            s.playback.break_demand_continuity();
            s.playback.discard(usize::MAX);
            samples.fill(0);
            let result = finish(playout::Rendered::default(), false);
            s.finish_standby_read();
            return Some(result);
        }

        #[cfg(test)]
        tests::primary_return_blackout::before_playback_read(s);
        s.playout.apply_reset();
        s.playback
            .discard_before(s.playback_floor.load(Ordering::Acquire));
        s.playback.skip_cancelled_prefix();
        let eligible = entry.as_ref()
            .filter(|_| !s.stopped.load(Ordering::Acquire))
            .and_then(|entry| s.playout.demand_route(entry.condition, device_generation));
        s.playback.begin_demand_callback(eligible, device_generation, entry);
        if eligible.is_some() && s.playout.device_generation() != device_generation {
            // The interrupt or reset already advanced the appropriate epoch.
            s.playback.end_demand_callback();
        }
        // Read the committed per-peer preference on this callback. The speaker
        // can follow a live change without resetting the audio route.
        let delivered = s
            .playout
            .render_with_support::<TRACE>(&s.playback, samples, s.playout_target_frames(), support);
        // An owner may be revoked while the callback is rendering.
        let current = s.playback_owner.retained_id();
        if (owned && (!same_route() || !s.playback_owner.publication_ready()))
            || (retained != 0 && (s.playback_owner.active() != Some(retained) || !s.playback_live()))
            || (current != 0 && !s.retained_playback_live())
        {
            s.playback.end_demand_callback();
            samples.fill(0);
            let result = finish(playout::Rendered::default(), false);
            s.finish_standby_read();
            return Some(result);
        }
        // Claim under CallbackGuard before native submission. Silent/partial
        // source counts, even if the eventual device write fails.
        if rendering && delivered.samples != 0 {
            s.playback_source_claimed.store(true, Ordering::Release);
        }
        if rendering {
            s.playback_gain.apply(&mut samples[..delivered.samples]);
            s.audio_evidence.record_render(samples.len(), &delivered);
        }
        let rendered_short = rendering && delivered.samples / CHANNELS < samples.len() / CHANNELS;
        if rendering && !s.stopped.load(Ordering::Acquire) {
            s.playout
                .finish_device_buffer(samples, &delivered, device_generation);
        } else {
            s.invalidate_standby();
            s.playout.stop_device_buffer();
        }
        if delivered.dropped_frames != 0 {
            s.dropped_playback
                .fetch_add(delivered.dropped_frames as u64, Ordering::Relaxed);
        }
        if delivered.underrun {
            s.underruns.fetch_add(1, Ordering::Relaxed);
        }
        let result = finish(delivered, true);
        if rendered_short {
            s.invalidate_standby();
        }
        // An ordinary shortage ends this read. A delayed original can still
        // be published at its deadline on the same physical output.
        if !rendering || s.stopped.load(Ordering::Acquire) {
            s.playback.break_demand_continuity();
        } else {
            s.playback.end_demand_callback();
        }
        s.finish_standby_read();
        Some(result)
    }

    /// Numeric-only codec, receive scheduling and playout counters for this session.
    #[cfg(feature = "receive-burst-diagnostics")]
    pub fn set_burst_output_route(&self, route: u64, retire: bool) {
        self.inner.receive_burst.route(route, retire);
    }

    #[cfg(feature = "receive-burst-diagnostics")]
    pub fn receive_burst_scope(&self) -> Option<ReceiveBurstScope> {
        let inner = &self.inner;
        let peer = inner.peer.try_lock().ok()?;
        if peer.current.is_none()
            || inner.stopped.load(Ordering::Acquire)
            || !inner.connected.load(Ordering::Acquire)
        {
            return None;
        }
        inner
            .receive_burst
            .scope(inner.audio_evidence.link_generation.load(Ordering::Acquire))
    }

    #[cfg(feature = "receive-burst-diagnostics")]
    pub fn invalidate_receive_burst_scope(&self) {
        self.inner.receive_burst.invalidate_scope();
    }

    #[cfg(feature = "receive-burst-diagnostics")]
    pub fn take_receive_burst(
        &self,
        authorization: ReceiveBurstAuthorization,
        until: Option<Instant>,
    ) -> Option<ReceiveBurst> {
        self.take_receive_burst_with_owner_timing(authorization, until, false)
    }

    #[cfg(feature = "receive-burst-diagnostics")]
    pub fn take_receive_burst_with_owner_timing(
        &self,
        authorization: ReceiveBurstAuthorization,
        until: Option<Instant>,
        owner_timing: bool,
    ) -> Option<ReceiveBurst> {
        let control = &self.inner.receive_burst;
        if until.is_none() {
            control.arm(authorization, None);
            return None;
        }
        if self.receive_burst_scope() != Some(authorization.scope)
            || !control.arm_with_timing(authorization, until, owner_timing)
        {
            return None;
        }
        control
            .take()
            .filter(|burst| burst.authorization == authorization)
    }

    /// Inspect the existing user-owned grant. A busy clock, stale route, or
    /// superseded authorization supplies no snapshot and never changes recording.
    #[cfg(all(feature = "audio-latency", feature = "receive-burst-diagnostics"))]
    pub fn receive_timing_window(
        &self,
        authorization: ReceiveBurstAuthorization,
        finish: bool,
    ) -> Option<ReceiveTimingWindow> {
        let inner = &self.inner;
        let scope = || {
            Some((
                inner.latency.epoch.load(Ordering::Acquire),
                inner.playout.recovery_epoch(),
                inner.latency.stage_scope_if_available()?,
            ))
        };
        if self.receive_burst_scope()? != authorization.scope {
            return None;
        }
        let timing_scope = scope()?;
        let result = inner
            .receive_burst
            .timing_window(authorization, timing_scope, finish)?;
        (scope()? == timing_scope
            && self.receive_burst_scope()? == authorization.scope
            && self.is_receive_burst_current(result.generation))
        .then_some(result)
    }

    /// Stop precisely the completed report's arm and attest its retirement to the UI.
    #[cfg(feature = "receive-burst-diagnostics")]
    pub fn retire_receive_diagnostic(
        &self,
        authorization: ReceiveBurstAuthorization,
        receiver_generation: u64,
    ) -> Option<u64> {
        let inner = &self.inner;
        let connected = || {
            inner.connected.load(Ordering::Acquire)
                && !inner.stopped.load(Ordering::Acquire)
                && inner.audio_evidence.link_generation.load(Ordering::Acquire)
                    == authorization.scope.link_generation
        };
        if !connected() {
            return None;
        }
        let next = inner
            .receive_burst
            .retire(authorization, receiver_generation)?;
        connected().then_some(next)
    }

    #[cfg(feature = "receive-burst-diagnostics")]
    pub fn is_receive_burst_current(&self, generation: u64) -> bool {
        self.inner.connected.load(Ordering::Acquire)
            && !self.inner.stopped.load(Ordering::Acquire)
            && self.inner.receive_burst.current(generation)
    }

    pub fn audio_evidence(&self) -> AudioEvidence {
        self.inner.audio_evidence.snapshot(&self.inner)
    }

    pub fn stats(&self) -> Stats {
        let s = &self.inner;
        let sent_packets = s.sent.load(Ordering::Relaxed);
        let received_packets = s.received.load(Ordering::Relaxed);
        let now_ms = s.elapsed_micros() / 1000;
        let report =
            |value: &AtomicU64| quality::read_report(now_ms, value.load(Ordering::Relaxed));
        let peer_report = s.peer_quality_report.load(Ordering::Relaxed);
        let peer_error_permille = evidence_time::peer_report(evidence_time::age_now(), peer_report);
        let (peer, remote_disconnected, transition_ages, tx_audio_encoding, rx_audio_encoding, return_unconfirmed, receive_only, rtt) = {
            let address = s.peer.lock().unwrap();
            let (mut peer, remote_disconnected, transition_ages) =
                address.status(s.remote_disconnected.load(Ordering::Acquire));
            let receive_only = s.retained_playback_live();
            if s.playback_owner.retained() && !receive_only {
                peer = None;
            }
            let tx_audio_encoding = s
                .sent_encoding
                .lock()
                .unwrap()
                .filter(|encoding| {
                    peer.is_some() && !s.playback_owner.retained()
                        && !s.stopped.load(Ordering::Acquire)
                        && encoding.generation
                            == s.audio_evidence.link_generation.load(Ordering::Acquire)
                        && encoding.source == s.capture_source.load(Ordering::Acquire)
                })
                .map(|encoding| (encoding.codec, encoding.bitrate));
            let rx_audio_encoding = s
                .received_encoding
                .lock()
                .unwrap()
                .filter(|(_, received)| {
                    peer.is_some()
                        && !s.stopped.load(Ordering::Acquire)
                        && received.elapsed() < RX_ENCODING_MAX_AGE
                })
                .map(|(encoding, _)| encoding);
            (peer, remote_disconnected, transition_ages, tx_audio_encoding, rx_audio_encoding, s.return_path.unconfirmed(), receive_only, s.rtt_micros.load(Ordering::Relaxed))
        };
        let peer_error_permille = peer_error_permille.filter(|_| !return_unconfirmed);
        Stats {
            peer,
            remote_disconnected,
            return_unconfirmed,
            receive_only,
            transition_ages,
            sent_packets,
            received_packets,
            sent_signal_packets: s.sent_signal.load(Ordering::Relaxed).min(sent_packets),
            received_signal_packets: s
                .received_signal
                .load(Ordering::Relaxed)
                .min(received_packets),
            lost_packets: s.lost.load(Ordering::Relaxed),
            late_packets: s.late.load(Ordering::Relaxed),
            peer_error_permille,
            audio_error_permille: report(&s.local_quality_report).max(peer_error_permille),
            playback_underruns: s.underruns.load(Ordering::Relaxed),
            queued_frames: self.queued_playback_frames(),
            rtt_ms: (rtt != 0 && !return_unconfirmed).then(|| rtt.saturating_sub(1) as f32 / 1000.0),
            dropped_capture_frames: s.dropped_capture.load(Ordering::Relaxed),
            dropped_playback_frames: s.dropped_playback.load(Ordering::Relaxed),
            playback_recovery_pending_frames: s.playout.recovery_frames(),
            playback_recovery_spliced_frames: s.playout.recovery_spliced_frames(),
            lc3_target_bps: tx_audio_encoding
                .filter(|(codec, _)| *codec == SendCodec::Lc3)
                .map(|(_, bitrate)| bitrate),
            tx_audio_encoding,
            rx_audio_encoding,
        }
    }
    /// Close an explicitly unwanted link and notify the authenticated peer.
    pub fn disconnect(&self) {
        self.stop(true);
    }

    /// Stop transport and join its workers, preserving the peer's reconnect intent.
    pub fn shutdown(&self) {
        self.stop(false);
    }

    fn stop(&self, explicit: bool) {
        let mut workers = self.workers.lock().unwrap();
        let Some([tx, rx]) = workers.take() else {
            return;
        };
        self.inner.retire_capture_provenance();
        self.inner.stopped.store(true, Ordering::Release);
        self.close_media_event_observers();
        self.inner.wake_sender();
        let _ = tx.join();
        if explicit && !self.inner.remote_disconnected.load(Ordering::Acquire) {
            if let Some(peer) = self.inner.last_confirmed_peer() {
                for _ in 0..3 {
                    self.inner.send(peer.addr, Kind::Goodbye, &[]);
                }
            }
        }
        let _ = rx.join();
        self.inner.set_peer(None);
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct CallbackGuard<'a>(&'a AtomicBool, Option<&'a playback_owner::State>);

impl<'a> CallbackGuard<'a> {
    fn acquire(flag: &'a AtomicBool) -> Option<Self> {
        flag.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .ok()?;
        Some(Self(flag, None))
    }

    fn acquire_playback(s: &'a Shared) -> Option<Self> {
        Self::try_acquire_playback(s).ok()
    }

    fn try_acquire_playback(s: &'a Shared) -> Result<Self, playback_owner::ReadBlocked> {
        let mut guard = Self::acquire(&s.playback_reading)
            .ok_or_else(|| s.playback_owner.read_blocked())?;
        s.playback_owner.try_enter_reader()?;
        guard.1 = Some(&s.playback_owner);
        Ok(guard)
    }
}

impl Drop for CallbackGuard<'_> {
    fn drop(&mut self) {
        if let Some(owner) = self.1 {
            owner.leave_reader();
        }
        self.0.store(false, Ordering::Release);
    }
}

#[derive(Debug, Eq, PartialEq)]
enum CapturePacket {
    Ready,
    // A splice maps genuine FIFO offsets past any inserted zero scalars.
    Padded(PaddedCapture),
    Waiting(Instant),
    Pending,
    Expired,
}

impl Shared {
    /// Terminal ownership retirement is independent of worker join latency.
    fn retire_capture_provenance(&self) {
        self.capture_authority.terminate();
        self.capture_binding.store(CAPTURE_BINDING_TERMINATED, Ordering::Release);
    }

    // Only the sender advances the read cursor. A capture callback publishes
    // the expiry after its final write, then leaves the ring untouched until
    // this acknowledgement. `already_read` includes any PCM in sender scratch.
    fn discard_stale_capture(&self, already_read: usize) -> bool {
        if !self.capture_expired.load(Ordering::Acquire) {
            return false;
        }
        let mut reader = self.capture_reader.lock().unwrap();
        self.discard_stale_capture_locked(already_read, &mut reader)
    }

    fn discard_stale_capture_locked(&self, already_read: usize, reader: &mut CaptureReader) -> bool {
        if !self.capture_expired.load(Ordering::Acquire) {
            return false;
        }
        let discarded = self.capture.len() + already_read;
        reader.clear(&self.capture);
        self.capture.discard(usize::MAX);
        self.capture_expired.store(false, Ordering::Release);
        self.dropped_capture
            .fetch_add((discarded / CHANNELS) as u64, Ordering::Relaxed);
        true
    }

    // Consume only whole, physically observed zero frames. Leave any tagged
    // packet (and a boundary packet mixing silence with a new onset) to LC3.
    fn take_quiet_slots(
        &self,
        idle_generation: u64,
        #[cfg(feature = "audio-latency")] clock_epoch: u64,
        #[cfg(feature = "audio-latency")] cutoff: u64,
    ) -> usize {
        let reader = self.capture_reader.lock().unwrap();
        if self.capture_expired.load(Ordering::Acquire)
            || self.capture.idle_generation() != idle_generation
        {
            return 0;
        }
        let prefix = self.capture.silent_prefix().min(reader.available(&self.capture));
        #[cfg(feature = "audio-latency")]
        let prefix = {
            if self.latency.capture_after.load(Ordering::Acquire) != cutoff
                || self.latency.epoch.load(Ordering::Acquire) != clock_epoch
            {
                return 0;
            }
            self.latency.capture.load().and_then(|mark| {
                mark.packet_offset(self.capture.read_cursor(), prefix, clock_epoch, cutoff)
            }).unwrap_or(prefix)
        };
        let slots = prefix / codec::FRAME_SAMPLES;
        self.capture.discard(slots * codec::FRAME_SAMPLES);
        slots
    }

    #[cfg(test)]
    fn read_capture_packet(&self, packet: &mut [i16]) -> CapturePacket {
        self.read_capture_source(
            packet,
            self.capture_source.load(Ordering::Acquire),
            self.audio_evidence.link_generation.load(Ordering::Acquire),
        )
    }

    #[cfg(test)]
    fn read_capture_source(&self, packet: &mut [i16], source: u64, generation: u64) -> CapturePacket {
        self.next_capture_unit(packet, source, generation, false)
    }

    #[cfg(test)]
    fn next_capture_unit(
        &self,
        packet: &mut [i16],
        source: u64,
        generation: u64,
        needs_overlap: bool,
    ) -> CapturePacket {
        self.next_capture_unit_after(packet, source, generation, needs_overlap, None, Instant::now)
    }

    fn next_capture_unit_after(
        &self,
        packet: &mut [i16],
        source: u64,
        generation: u64,
        needs_overlap: bool,
        last_primary: Option<Instant>,
        now: impl FnOnce() -> Instant,
    ) -> CapturePacket {
        let mut reader = self.capture_reader.lock().unwrap();
        reader.clear_provenance();
        if source != self.capture_source.load(Ordering::Relaxed)
            || generation != self.audio_evidence.link_generation.load(Ordering::Relaxed)
            || self.discard_stale_capture_locked(0, &mut reader)
        {
            return CapturePacket::Expired;
        }
        let unit = reader.read(&self.capture, packet, needs_overlap, last_primary, now);
        let copied = match &unit {
            CapturePacket::Ready => packet.len(),
            CapturePacket::Padded(layout) => layout.captured,
            _ => 0,
        };
        if self.discard_stale_capture_locked(copied, &mut reader) {
            reader.clear_provenance();
            CapturePacket::Expired
        } else {
            unit
        }
    }

    #[cfg(test)]
    fn enqueue_playback(&self, pcm: &[i16]) -> usize {
        self.enqueue_playback_with(self.playout.recovery_epoch(), pcm, 0, |_, _| {})
    }

    fn retained_playback_live(&self) -> bool {
        self.playback_owner.retained() && self.retained_playback_live_at(return_probe::deadline_now())
    }

    fn retained_playback_live_at(&self, now: EvidenceTime) -> bool {
        !self.stopped.load(Ordering::Acquire)
            && self.playback_owner.retained_live(self.playout.recovery_epoch(), self.start, now)
    }

    fn playback_live(&self) -> bool {
        self.connected.load(Ordering::Acquire) || self.retained_playback_live()
    }

    fn playout_target_frames(&self) -> usize {
        playout::priority_target_frames(self.preferences.policy().protection.strength())
    }

    // The producer owns writes; the consumer can only make this snapshot more
    // permissive. Route reset shares this lock and invalidates the returned token.
    fn playback_capacity(&self) -> (u64, codec::OutputCapacity) {
        let _publication = self.playback_publication.lock().unwrap();
        let epoch = self.playout.recovery_epoch();
        let floor = self.playback_floor.load(Ordering::Acquire);
        let read = self.playback.read_cursor();
        let mut capacity = output_capacity(&self.playback, floor);
        capacity.staging_advance = self.playout.buffered_staging_advance(epoch);
        let playing = self.playout.playing_route();
        let stable_callback = self.playout.stable_callback();
        // A read frees write capacity, but spends PCM that could pay for a repair wait.
        if !self.playback_reading.load(Ordering::Acquire) && self.playback.read_cursor() == read {
            capacity.playing_route = playing;
            capacity.callback_frames = self.playout.device_callback_frames();
            if playing == Some(epoch) {
                capacity.stable_callback = stable_callback;
            }
        }
        (epoch, capacity)
    }

    fn reuse_playback_reserve(&self, epoch: u64, frames: usize, step: usize) -> usize {
        let _publication = self.playback_publication.lock().unwrap();
        if epoch != self.playout.recovery_epoch() {
            return 0;
        }
        let floor = self.playback_floor.load(Ordering::Acquire);
        let capacity = output_capacity(&self.playback, floor);
        self.playout.reuse_recovery_for_hold(
            capacity.route_frames,
            epoch,
            frames,
            step,
            PLAYOUT_TARGET_FRAMES,
        )
    }

    fn enqueue_decoded_playback(
        &self,
        epoch: u64,
        pcm: &[i16],
        recovery: usize,
        state: codec::OutputState,
        publish: impl FnOnce(usize, usize),
    ) -> usize {
        let recovery = state.recovery_for_route(epoch, recovery);
        self.enqueue_playback_accounted(epoch, pcm, recovery, |cursor, written| {
            // The route publication lock covers this complete block and its mode.
            if written == pcm.len() {
                self.playout.set_buffered_source(epoch, state.buffered);
                if state.interrupts_clean_playback {
                    self.playout.interrupt_buffered_qualification();
                }
            }
            publish(cursor, written);
        })
    }

    #[cfg(test)]
    fn enqueue_playback_with(
        &self,
        route_epoch: u64,
        pcm: &[i16],
        recovery: usize,
        publish: impl FnOnce(usize, usize),
    ) -> usize {
        self.enqueue_playback_accounted(route_epoch, pcm, (recovery, 0), publish)
    }

    fn enqueue_playback_accounted(
        &self,
        route_epoch: u64,
        pcm: &[i16],
        (recovery, measured): (usize, usize),
        publish: impl FnOnce(usize, usize),
    ) -> usize {
        // Only the receiver and route control take this lock. A reset either includes
        // this write in its discard floor or makes the producer's epoch stale.
        let _publication = self.playback_publication.lock().unwrap();
        if route_epoch != self.playout.recovery_epoch() || !self.playback_owner.publication_ready()
            || (self.playback_owner.retained() && !self.playback_live())
        {
            return 0;
        }
        let inserted = self.playback.push_with(pcm, publish);
        self.dropped_playback.fetch_add(
            ((pcm.len() - inserted) / CHANNELS) as u64,
            Ordering::Relaxed,
        );
        if inserted == pcm.len() && recovery != 0 {
            self.playout.add_split_recovery_frames_for(route_epoch, recovery, measured);
        }
        inserted
    }

    fn wake_sender(&self) {
        #[cfg(test)]
        tests::primary_return_blackout::sender_wake(self);
        if let Some(thread) = self.tx_thread.get() {
            thread.unpark();
        }
    }

    #[cfg(test)]
    fn current_peer(&self) -> Option<Peer> {
        self.peer.lock().unwrap().current
    }

    fn try_peer_address(&self) -> Option<std::sync::MutexGuard<'_, PeerAddress>> {
        match self.peer.try_lock() {
            Ok(peer) => Some(peer),
            Err(std::sync::TryLockError::Poisoned(error)) => Some(error.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => None,
        }
    }

    fn soft_timeout_state(&self, peer: &PeerAddress) -> SoftTimeoutState {
        let retry_until_us = peer
            .pending_retry_until_us
            .max(peer.same_socket_retry_until_us);
        let binding_live = peer.current.is_some()
            && (!self.playback_owner.retained() || self.retained_playback_live());
        let keep = !self.stopped.load(Ordering::Acquire)
            && (binding_live || self.elapsed_micros() < retry_until_us);
        if self.remote_disconnected.load(Ordering::Acquire) {
            SoftTimeoutState::RemoteDisconnected
        } else if keep {
            SoftTimeoutState::Keep
        } else {
            SoftTimeoutState::Expired
        }
    }

    fn last_confirmed_peer(&self) -> Option<Peer> {
        self.peer.lock().unwrap().last_confirmed
    }

    fn set_peer(&self, peer: Option<Peer>) {
        self.set_peer_with_ages(peer, TransitionAges::default());
    }

    fn transition_at(&self, activity: &ReceiveActivity, now: Instant) -> TransitionAges {
        let generation = self.audio_evidence.link_generation.load(Ordering::Acquire);
        let mut ages = activity.snapshot(now);
        ages.tx_audio_submit_age_ms = self.audio_evidence.submit_age(self.start, now, generation);
        ages
    }

    fn set_peer_with_ages(&self, peer: Option<Peer>, ages: TransitionAges) {
        self.publish_peer(peer, ages, || {});
    }

    fn discard_unconfirmed_capture(&self) {
        let mut reader = self.capture_reader.lock().unwrap();
        let mut writer = self.capture_writing.lock().unwrap();
        reader.clear(&self.capture);
        let before = self.capture.read_position();
        self.capture.discard(usize::MAX);
        let samples = self.capture.read_position().wrapping_sub(before);
        *writer = CaptureWriteState::default();
        self.capture_expired.store(false, Ordering::Release);
        self.dropped_capture.fetch_add(samples / CHANNELS as u64, Ordering::Relaxed);
    }

    fn publish_peer(&self, peer: Option<Peer>, ages: TransitionAges, announce: impl FnOnce()) {
        self.publish_peer_if(None, peer, ages, None, announce);
    }

    fn publish_peer_if(&self, expected: Option<(Peer,u64)>, peer: Option<Peer>, ages: TransitionAges, continuation: Option<return_probe::Episode>, announce: impl FnOnce()) -> bool {
        #[cfg(all(feature = "audio-latency", feature = "receive-burst-diagnostics"))]
        let _shortfall_change = self.output_shortfall_fence.change();
        let mut wake_routes = false;
        let reset_after_publication;
        {
            let mut address = self.peer.lock().unwrap();
            if (peer.is_some() && (address.retired_unbound || (self.return_path.enabled()
                && self.stopped.load(Ordering::Acquire)))) || expected.is_some_and(|(old,generation)| {
                address.current!=Some(old) || address.retired_unbound
                    || self.stopped.load(Ordering::Acquire) || self.remote_disconnected.load(Ordering::Acquire)
                    || self.audio_evidence.link_generation.load(Ordering::Acquire)!=generation
            }) {
                return false;
            }
            let recovering = self.return_path.recovering(
                self.audio_evidence.link_generation.load(Ordering::Acquire),
            );
            let mut reader = self.capture_reader.lock().unwrap();
            // Retire only the old binding's published input. The producer uses
            // try_lock and retains uninterrupted admission on a same-peer rebind.
            let different = address.current != peer;
            let mut writer = (different || recovering).then(|| self.capture_writing.lock().unwrap());
            let preserve_capture = if let Some(episode) = continuation {
                let now = return_probe::now();
                let scope = self.return_scope(
                    episode.scope.generation,
                    self.capture_source.load(Ordering::Acquire),
                );
                if episode.expired(now) || self.stopped.load(Ordering::Acquire) || scope != episode.scope {
                    return false;
                }
                !different && recovering && scope == episode.original_scope
                    && !self.capture_expired.load(Ordering::Acquire)
                    && self.return_path.permits_capture(scope, || now)
            } else {
                false
            };
            // Withhold binding provenance before any generation/publication
            // transition; this changes no ordinary capture or transport guard.
            let _ = self.capture_binding.fetch_update(Ordering::AcqRel, Ordering::Acquire,
                |binding| (binding != CAPTURE_BINDING_TERMINATED).then_some(CAPTURE_BINDING_TRANSITION));
            // Peer equality includes address and authenticated peer epoch.
            // Same-peer proof renewal does not replace capture authority.
            let capture_authority = different.then(|| self.capture_authority.retire()).flatten();
            // Only unread PCM still owned by the live incumbent can cross
            // this commit. The old sender's already dequeued unit still has
            // to pass its existing generation check.
            if !preserve_capture {
                reader.clear(&self.capture);
            }
            if let Some(state) = writer.as_mut() {
                self.connected.store(false, Ordering::Release);
                if !preserve_capture {
                    let retired = self.capture.len();
                    self.capture.discard(usize::MAX);
                    **state = CaptureWriteState::default();
                    self.capture_expired.store(false, Ordering::Release);
                    self.dropped_capture.fetch_add((retired / CHANNELS) as u64, Ordering::Relaxed);
                }
                if different {
                    self.capture_source.fetch_add(1, Ordering::Release);
                }
            }
            // Discovered connections have an offer-scoped key and their own
            // Session. Also isolate settings if a raw host key is reused.
            if matches!((address.last_confirmed, peer), (Some(previous), Some(next)) if previous.epoch != next.epoch)
            {
                self.playback_gain.retire();
            }
            reset_after_publication = !self.playback_owner.has_owner_history();
            let conflict = (!reset_after_publication).then(|| self.playback_owner.fence_conflict());
            #[cfg(feature = "receive-burst-diagnostics")]
            self.receive_burst.invalidate_scope();
            let _link_generation = self.audio_evidence
                .link_generation
                .fetch_add(1, Ordering::Release)
                .wrapping_add(1);
            self.capture.revoke_idle();
            address.same_socket_retry_until_us = 0;
            address.pending_retry_until_us = 0;
            #[cfg(feature = "audio-latency")]
            {
                let cutoff = self.timing_now();
                if different {
                    self.latency.capture_after.fetch_max(cutoff, Ordering::Release);
                }
                self.latency.bind_feedback_link(_link_generation, cutoff, different);
            }
            if different {
                self.media.bind_peer(peer.map(|peer| peer.epoch));
                wake_routes = self.routes.bind_peer(peer.map(|peer| peer.epoch));
                self.preferences.bind_peer(peer.map(|peer| peer.epoch));
                self.audio_feedback.store(0, Ordering::Relaxed);
            } else if peer.is_some() {
                // A fresh Confirm from the same joiner follows its loss of
                // the binding and of its remote snapshot and artwork cache.
                self.media.refresh_after_peer_reauthentication();
            }
            *self.received_encoding.lock().unwrap() = None;
            self.local_quality_report.store(0, Ordering::Relaxed);
            self.peer_quality_report.store(0, Ordering::Relaxed);
            address.bind(peer, ages);
            drop(writer);
            let output = (!reset_after_publication)
                .then(|| self.playback_publication.lock().unwrap());
            if output.is_some() {
                self.playback_owner.close_readers();
                self.reset_playback_locked();
            }
            if self.playback_owner.retained() {
                self.playback_owner.clear_retained();
                self.routes.set_starts_paused(false);
            }
            self.return_path.clear();
            self.connected.store(peer.is_some(), Ordering::Release);
            if output.is_some() {
                self.playback_owner.open_readers();
            }
            drop(output);
            drop(conflict);
            // New PCM can now be queued. Its generation cannot dequeue until
            // the host's Established handoff, and stale readers cannot consume it.
            announce();
            self.bound_peer_present.store(peer.is_some(), Ordering::Release);
            // Peer, source, binding and readiness are now visible. No peer leaves
            // this authority retired; stale completions cannot reopen it.
            let capture_owner_live = peer.is_some() && !self.stopped.load(Ordering::Acquire);
            if capture_owner_live {
                if let Some(authority) = capture_authority {
                    self.capture_authority.publish(authority);
                }
            }
            let binding = if _link_generation == 0 || _link_generation >= CAPTURE_BINDING_TERMINATED {
                CAPTURE_BINDING_TERMINATED
            } else if capture_owner_live { _link_generation } else { 0 };
            let _ = self.capture_binding.compare_exchange(CAPTURE_BINDING_TRANSITION,
                binding, Ordering::Release, Ordering::Relaxed);
        }
        if reset_after_publication {
            self.reset_playback();
        }
        self.rtt_observed_ms.store(0, Ordering::Release);
        self.rtt_micros.store(0, Ordering::Relaxed);
        self.wake_sender();
        if wake_routes {
            self.routes.wake_observer();
        }
        true
    }

    fn reset_playback(&self) {
        #[cfg(all(feature = "audio-latency", feature = "receive-burst-diagnostics"))]
        let _shortfall_change = self.output_shortfall_fence.change();
        let scoped = self.playback_owner.has_owner_history();
        let _conflict = scoped.then(|| self.playback_owner.fence_conflict());
        let _publication = self.playback_publication.lock().unwrap();
        if scoped {
            self.playback_owner.close_readers();
        }
        self.reset_playback_locked();
        if scoped {
            self.playback_owner.open_readers();
        }
    }

    fn reset_playback_locked(&self) {
        self.invalidate_standby();
        self.playback_floor
            .store(self.playback.write_cursor(), Ordering::Release);
        self.playback.reset_demand();
        self.playout.request_reset();
        #[cfg(feature = "audio-latency")]
        self.latency
            .reset_playback_route(self.playout.recovery_epoch());
    }

    fn send(&self, to: SocketAddr, kind: Kind, payload: &[u8]) -> bool {
        self.send_with_retry(to, kind, payload, None, |packet| {
            #[cfg(test)]
            if let Some(sent) = tests::primary_return_blackout::reverse_handoff(self, kind, packet) { return sent; }
            self.socket.send_to(packet, to)
        })
    }

    fn send_link_control(&self, to: SocketAddr, kind: Kind, payload: &[u8]) -> bool {
        let generation = self.audio_evidence.link_generation.load(Ordering::Acquire);
        if self.return_path.recovering(generation) {
            let allowed = || {
                !self.stopped.load(Ordering::Acquire)
                    && generation == self.audio_evidence.link_generation.load(Ordering::Acquire)
                    && (self.retained_playback_live()
                        || self.return_path.recovery_live(generation, return_probe::now()))
            };
            self.seal_repeat_if_current(kind, payload, Some(&allowed), |packet| {
                #[cfg(test)]
                if let Some(sent) = tests::primary_return_blackout::reverse_handoff(self, kind, packet) {
                    return sent.is_ok_and(|length| length == packet.len());
                }
                self.try_send_packet(to, packet)
            })
        } else {
            self.send(to, kind, payload)
        }
    }

    fn send_with_retry(
        &self,
        to: SocketAddr,
        kind: Kind,
        payload: &[u8],
        scope: Option<&dyn Fn(AudioAttempt) -> bool>,
        first: impl FnOnce(&[u8]) -> io::Result<usize>,
    ) -> bool {
        let mut packet = [0; wire::MAX_WIRE_FRAME];
        let Some(data) = self.wire.seal(kind, payload, &mut packet) else {
            return false;
        };
        // Number the primary before its final binding check. An admitted old
        // packet then necessarily precedes the next binding's announcement.
        if scope.is_some_and(|live| !live(AudioAttempt::First)) {
            return false;
        }
        complete_datagram(first(data), data.len(), || {
            scope.is_some_and(|live| live(AudioAttempt::Retry)) && self.try_send_packet(to, data)
        })
    }

    fn elapsed_micros(&self) -> u64 {
        self.start.elapsed().as_micros() as u64
    }

    #[cfg(feature = "audio-latency")]
    fn timing_now(&self) -> u64 {
        #[cfg(all(test, feature = "sender-stage-diagnostics", not(target_os = "android")))]
        if let Some(now)=sender_stage::test_now() {return now;}
        monotonic_ns().saturating_sub(self.timing_origin)
    }

    fn return_scope(&self, generation: u64, source: u64) -> return_probe::Scope {
        #[cfg(feature = "audio-latency")]
        let (route, cutoff) = (
            self.latency.native_capture_route.load(Ordering::Acquire),
            self.latency.capture_after.load(Ordering::Acquire),
        );
        #[cfg(not(feature = "audio-latency"))]
        let (route, cutoff) = (0, 0);
        return_probe::Scope {
            generation,
            source,
            route,
            cutoff,
        }
    }

    fn peer_accepts_opus(&self, generation: u64) -> bool {
        generation != 0
            && self.peer_opus_generation.load(Ordering::Acquire) == generation
            && self.audio_evidence.link_generation.load(Ordering::Acquire) == generation
    }

    fn peer_accepts_opus_repeat(&self, generation: u64) -> bool {
        self.peer_accepts_opus(generation)
            && self.peer_opus_repeat_generation.load(Ordering::Acquire) == generation
    }

    fn send_heartbeat(
        &self,
        peer: SocketAddr,
        checkpoint: Option<silence_run::SilenceSpan>,
        plain_only: bool,
        #[cfg(test)] virtual_sent_at: Option<Instant>,
        same_source: impl Fn() -> bool,
        mut send: impl FnMut(SocketAddr, Kind, &[u8]) -> bool,
        generation: u64,
    ) {
        let mut ping = [0; silence_run::TIMED_PING_SPAN_BYTES];
        let probe_time = EvidenceTime::capture();
        #[cfg(test)]
        let probe_time = virtual_sent_at.map_or(probe_time, EvidenceTime::model);
        let sent_us = probe_time.active.saturating_duration_since(self.start).as_micros() as u64;
        #[cfg(test)]
        let sent_us = virtual_sent_at.map_or(sent_us, |at| {
            at.saturating_duration_since(self.start).as_micros() as u64
        });
        let mut send = |to, kind, payload: &[u8]| {
            let token = (kind == Kind::Ping && generation == self.audio_evidence.link_generation.load(Ordering::Acquire)).then(|| self.rtt_evidence.begin_wire(generation, sent_us, probe_time, rtt_evidence::Echo::expected(payload))).flatten();
            let accepted = send(to, kind, payload);
            if kind == Kind::Ping { self.rtt_evidence.complete(token, accepted); }
            accepted
        };
        ping[..8].copy_from_slice(&(sent_us | PING_CAPABILITIES).to_le_bytes());
        if plain_only {
            if same_source() {
                send(peer, Kind::Ping, &ping[..8]);
            }
            return;
        }
        #[cfg(feature = "audio-latency")]
        let epoch = self.latency.epoch.load(Ordering::Acquire);
        if let Some(span) = checkpoint {
            ping[8..silence_run::PING_SPAN_BYTES].copy_from_slice(&span.bytes());
            #[cfg(feature = "audio-latency")]
            {
                let at = self.timing_now();
                if self.latency.begin_quiet_exchange(epoch, at) && same_source() {
                    ping[silence_run::PING_SPAN_BYTES..].copy_from_slice(&at.to_le_bytes());
                    let sent = send(peer, Kind::Ping, &ping);
                    self.record_silence_handoff(sent, peer, ping.len());
                    if sent {
                        return;
                    }
                }
            }
        }
        // A failed socket write or a clock update can outlive this capture
        // route. Keep the heartbeat but omit a certificate from the old route.
        if checkpoint.is_some() && same_source() {
            let packet = &ping[..silence_run::PING_SPAN_BYTES];
            let sent = send(peer, Kind::Ping, packet);
            self.record_silence_handoff(sent, peer, packet.len());
        } else {
            send(peer, Kind::Ping, &ping[..8]);
        }
        #[cfg(feature = "audio-latency")]
        {
            let at = self.timing_now();
            if self.latency.begin_exchange(epoch, at) {
                send(peer, Kind::ClockPing, &at.to_le_bytes());
            }
        }
    }

    #[cfg(feature = "audio-latency")]
    fn clock_reply(&self, stamp: &[u8]) -> [u8; 24] {
        let received = self.timing_now();
        let mut reply = [0; 24];
        reply[..8].copy_from_slice(stamp);
        reply[8..16].copy_from_slice(&received.to_le_bytes());
        reply[16..].copy_from_slice(&self.timing_now().to_le_bytes());
        reply
    }

    #[cfg(feature = "audio-latency")]
    fn record_clock_reply(&self, bytes: &[u8]) {
        let received = self.timing_now();
        let [sent, remote_in, remote_out] = bytes.as_chunks::<8>().0 else {
            unreachable!()
        };
        self.latency.record_exchange([
            u64::from_le_bytes(*sent),
            u64::from_le_bytes(*remote_in),
            u64::from_le_bytes(*remote_out),
            received,
        ]);
    }

    fn record_silence_handoff(&self, sent: bool, peer: SocketAddr, payload_bytes: usize) {
        let ip_udp = if peer.is_ipv4() { 28 } else { 48 };
        let wire_bytes = ip_udp + wire::OVERHEAD + payload_bytes;
        if self.audio_evidence.record_audio_handoff(sent, wire_bytes, Some(0)) {
            self.audio_evidence.record_submit(self.start, Instant::now());
            self.sent.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[cfg(feature = "audio-latency")]
    fn feedback_offer(
        &self,
        binding: u64,
        now: impl FnOnce() -> u64,
    ) -> (u64, feedback_wire::Timing, u64) {
        let _publication = self.playback_publication.lock().unwrap();
        let route = self.playout.recovery_epoch();
        let (timing, token) = self.latency.feedback_timing(binding, route, now);
        (route, timing, token)
    }

    #[cfg(feature = "audio-latency")]
    fn feedback_offer_is_current(&self, binding: u64, route: u64, token: u64) -> bool {
        self.latency.feedback_token_is_current(token)
            && self.playout.recovery_epoch() == route
            && self.audio_evidence.link_generation.load(Ordering::Acquire) == binding
    }

    fn send_feedback(&self, to: SocketAddr, binding: u64, metrics: [u8; 4]) {
        if self.playback_owner.retained() {
            if self.audio_evidence.link_generation.load(Ordering::Acquire) == binding {
                self.send_link_control(to, Kind::AudioFeedback, &metrics);
            }
            return;
        }
        let current_binding = || self.audio_evidence.link_generation.load(Ordering::Acquire) == binding;
        let binding_scope = |attempt| matches!(attempt, AudioAttempt::First) && current_binding();
        let submit = |timing: feedback_wire::Timing, scope: &dyn Fn(AudioAttempt) -> bool| {
            let mut buffer = [0; feedback_wire::SAMPLE_BYTES];
            let body = timing.encode(metrics, &mut buffer);
            self.send_with_retry(to, Kind::AudioFeedback, body, Some(scope), |packet| {
                #[cfg(test)]
                if let Some(sent) = tests::primary_return_blackout::reverse_handoff(self, Kind::AudioFeedback, packet) { return sent; }
                self.socket.send_to(packet, to)
            });
        };
        #[cfg(feature = "audio-latency")]
        {
            let (route, timing, token) = self.feedback_offer(binding, || self.timing_now());
            if timing != feedback_wire::Timing::Unavailable {
                let stale = std::cell::Cell::new(false);
                submit(timing, &|attempt| {
                    if !binding_scope(attempt) {
                        return false;
                    }
                    let live = self.feedback_offer_is_current(binding, route, token);
                    stale.set(!live);
                    live
                });
                if !stale.get() {
                    return;
                }
                // The sealed packet never reached local send. Keep this turn's
                // metrics without calling a superseded timing scope a withdrawal.
            }
        }
        submit(feedback_wire::Timing::Unavailable, &binding_scope);
    }
}

// A transient local refusal did not submit the datagram. Retry only that case,
// once, without waiting in the socket or replacing its original timing tag.
fn complete_datagram(first: io::Result<usize>, len: usize, retry: impl FnOnce() -> bool) -> bool {
    match first {
        Ok(size) => size == len,
        Err(error) => matches!(
            error.kind(),
            io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
        ) && retry(),
    }
}

#[derive(Clone, Copy)]
enum AudioAttempt {
    First,
    Retry,
}

fn transmit_guarded(
    s: &Shared, encoder: codec::PrimaryEncoder,
    send_datagram: impl FnMut(SocketAddr, Kind, &[u8], Option<&dyn Fn(AudioAttempt) -> bool>) -> bool,
    try_repeat: impl FnMut(SocketAddr, Kind, &[u8], Option<&dyn Fn() -> bool>) -> bool,
) {
    transmit_with_clock_guarded(s, encoder, send_datagram, try_repeat, Instant::now, thread::park_timeout,
        #[cfg(test)] false);
}

#[cfg(test)]
fn transmit(
    s: &Shared,
    encoder: codec::PrimaryEncoder,
    send_datagram: impl FnMut(SocketAddr, Kind, &[u8], Option<&dyn Fn(AudioAttempt) -> bool>) -> bool,
    try_repeat: impl FnMut(SocketAddr, Kind, &[u8]) -> bool,
) {
    transmit_with_clock(
        s, encoder, send_datagram, try_repeat, Instant::now, thread::park_timeout,
        #[cfg(test)]
        false,
    );
}

#[cfg(test)]
fn transmit_with_clock(
    s: &Shared, encoder: codec::PrimaryEncoder,
    send_datagram: impl FnMut(SocketAddr, Kind, &[u8], Option<&dyn Fn(AudioAttempt) -> bool>) -> bool,
    mut try_repeat: impl FnMut(SocketAddr, Kind, &[u8]) -> bool,
    clock: impl Fn() -> Instant, wait: impl FnMut(Duration),
    #[cfg(test)] virtual_wire_clock: bool,
) {
    transmit_with_clock_guarded(s, encoder, send_datagram,
        |addr, kind, body, allowed| allowed.is_none_or(|check| check()) && try_repeat(addr, kind, body),
        clock, wait, #[cfg(test)] virtual_wire_clock);
}

fn transmit_with_clock_guarded(
    s: &Shared,
    mut encoder: codec::PrimaryEncoder,
    mut send_datagram: impl FnMut(SocketAddr, Kind, &[u8], Option<&dyn Fn(AudioAttempt) -> bool>) -> bool,
    mut try_repeat: impl FnMut(SocketAddr, Kind, &[u8], Option<&dyn Fn() -> bool>) -> bool,
    clock: impl Fn() -> Instant,
    mut wait: impl FnMut(Duration),
    #[cfg(test)] virtual_wire_clock: bool,
) {
    // Shutdown can begin during encoding. Only an already admitted handoff may finish.
    let mut send = |addr, kind, payload: &[u8], retry: Option<&dyn Fn(AudioAttempt) -> bool>| {
        !s.stopped.load(Ordering::Acquire) && send_datagram(addr, kind, payload, retry)
    };
    let evidence_time = |active| {
        #[cfg(test)]
        if virtual_wire_clock { return EvidenceTime::model(active); }
        EvidenceTime::live(active)
    };
    let mut heartbeat = clock();
    let mut recovery_hello = None;
    let mut previous = None;
    let mut measured_generation = 0;
    let mut previous_source = s.capture_source.load(Ordering::Acquire);
    // LC3 analysis carries the last signal into the next encoded unit, then
    // synthesis can carry that unit into one further decoded output block.
    let mut overlap_units = 0usize;
    let mut last_primary = None;
    let mut sequence = 0u64;
    let mut pcm = [0; codec::FRAME_SAMPLES];
    let mut control = codec::RateControl::default();
    let mut active_codec = SendCodec::Lc3;
    let mut last_encoding = None;
    let mut repair = codec::repair::AudioRepair::default();
    let mut last_feedback = 0;
    let mut silence = silence_run::Sender::default();
    #[cfg(feature = "audio-latency")]
    let mut pending_tag: Option<latency::PendingTag> = None;
    'session: while !s.stopped.load(Ordering::Acquire) {
        // Sample the peer and diagnostic only generation under the same
        // existing lock. Late work from an old link cannot become evidence
        // for a later authentication on the same socket.
        let idle_generation = s.capture.idle_generation();
        #[cfg(feature = "audio-latency")]
        let capture_epoch;
        let (peer, generation) = {
            let address = s.peer.lock().unwrap();
            #[cfg(feature = "audio-latency")]
            {
                capture_epoch = s.latency.epoch.load(Ordering::Acquire);
            }
            (
                address.current,
                s.audio_evidence.link_generation.load(Ordering::Relaxed),
            )
        };
        if previous != peer || measured_generation != generation {
            repair.reset();
            last_primary = None;
            overlap_units = 0;
            silence = silence_run::Sender::default();
        }
        if measured_generation != generation {
            s.audio_evidence.reset_transmit_stages(generation);
            measured_generation = generation;
        }
        if previous != peer {
            sequence = 0;
            previous = peer;
            heartbeat = clock();
            control = codec::RateControl::default();
            last_feedback = 0;
            encoder.reset();
            encoder.release_opus();
            #[cfg(feature = "audio-latency")]
            {
                pending_tag = None;
            }
        }

        let mut capture_deadline = None;
        if let Some(peer) = peer {
            if s.playback_owner.retained() {
                let current = || {
                    !s.stopped.load(Ordering::Acquire)
                        && generation == s.audio_evidence.link_generation.load(Ordering::Acquire)
                        && s.retained_playback_live()
                };
                let now = clock();
                if now >= heartbeat {
                    s.send_heartbeat(
                        peer.addr, None, true,
                        #[cfg(test)]
                        virtual_wire_clock.then_some(now),
                        current,
                        |addr, kind, body| try_repeat(addr, kind, body, Some(&current)),
                        generation,
                    );
                    heartbeat = now + HEARTBEAT;
                }
                s.routes.transmit(peer.epoch, now, |kind, body| {
                    try_repeat(peer.addr, kind, body, Some(&current))
                });
                s.media.transmit(peer.epoch, now, |kind, body| {
                    try_repeat(peer.addr, kind, body, Some(&current))
                });
                let now = clock();
                wait(heartbeat.saturating_duration_since(now)
                    .min(s.routes.wait_time(now))
                    .min(s.media.wait_time(now)));
                continue;
            }
            let mut now = clock();
            let recovering = s.return_path.recovering(generation);
            #[cfg(feature = "audio-latency")]
            if s.latency.native_capture_route.load(Ordering::Acquire) != 0
                && s.latency.peer_support.load(Ordering::Acquire)
            {
                // This sender is already awake. No audio callback or idle timer
                // needs a clock query to supply lower bounds for future PCM.
                s.latency
                    .native_sender_tick
                    .store(s.timing_now(), Ordering::Release);
            }
            if let Some(receipt) = s.feedback_receipt.snapshot(generation)
                .filter(|receipt| receipt.report != last_feedback)
            {
                // Read time after the snapshot: a concurrently arriving report
                // must not look future-dated against an earlier sender tick.
                now = clock();
                let feedback = receipt.report;
                last_feedback = feedback;
                let sampled_now = evidence_time(now);
                let rtt_sample = s.rtt_evidence.fresh(generation, sampled_now);
                let sampled = rtt_sample.map(|sample| sample.received_at.ns() / 1_000_000);
                let fresh_rtt = rtt_sample.map(|sample| sample.rtt_us);
                let fresh_feedback = if let Some(received_at) = AgeStamp::from_ns(receipt.received_ns) {
                    repair.feedback_received(sampled_now, received_at, feedback as u16, fresh_rtt.map(Duration::from_micros))
                } else {
                    repair.feedback(sampled_now, u16::MAX, None);
                    false
                };
                if fresh_feedback && !recovering {
                    control.observe(feedback as u16, sampled.zip(fresh_rtt));
                }
            }
            let input_source = s.capture_source.load(Ordering::Acquire);
            if input_source != previous_source {
                last_primary = None;
                overlap_units = 0;
                encoder.reset();
                silence.break_source();
                repair.discard_source(evidence_time(clock()));
                #[cfg(feature = "audio-latency")]
                {
                    pending_tag = None;
                }
                previous_source = input_source;
            }
            // The ring bounds the backlog. Drain every accepted frame in order,
            // then service control traffic before taking another capture batch.
            let mut full_batch = true;
            for _ in 0..8 {
                if s.stopped.load(Ordering::Acquire) {
                    return;
                }
                // A reauthenticated link can keep queued capture. Resample its
                // generation before taking another frame from the ring.
                if generation != s.audio_evidence.link_generation.load(Ordering::Acquire) {
                    continue 'session;
                }
                if recovering != s.return_path.recovering(generation) {
                    continue 'session;
                }
                let capture_scope = s.return_scope(generation, input_source);
                if !s.return_path.permits_capture(capture_scope, || evidence_time(clock())) {
                    full_batch = false;
                    break;
                }
                let samples = &mut pcm[..];
                #[cfg(feature = "audio-latency")]
                let source = s.latency.capture_after.load(Ordering::Acquire);
                #[cfg(not(feature = "audio-latency"))]
                let source = 0;
                let start = s.capture.read_cursor();
                #[cfg(feature = "audio-latency")]
                let needs_overlap = overlap_units != 0 || pending_tag.is_some();
                #[cfg(not(feature = "audio-latency"))]
                let needs_overlap = overlap_units != 0;
                let preferences = s.send_codec_preference();
                let repeat_settings = (preferences.codec == SendCodec::Opus && s.peer_accepts_opus_repeat(generation))
                    .then(|| s.repeat_settings()).flatten();
                let requested_codec = if preferences.codec == SendCodec::Opus && s.peer_accepts_opus(generation) {
                    SendCodec::Opus
                } else {
                    SendCodec::Lc3
                };
                // Finish the incumbent codec's delayed PCM before consuming a frame
                // from the FIFO for the new codec. A flush carries no new capture mark.
                let flushing = requested_codec != active_codec && needs_overlap
                    && (active_codec != SendCodec::Opus || s.peer_accepts_opus(generation));
                let codec = if flushing { active_codec } else { requested_codec };
                let capture = if flushing {
                    samples.fill(0);
                    CapturePacket::Ready
                } else {
                    s.next_capture_unit_after(samples, input_source, generation, needs_overlap, last_primary, &clock)
                };
                let layout = match capture {
                    CapturePacket::Ready => None,
                    CapturePacket::Padded(layout) => Some(layout),
                    CapturePacket::Waiting(deadline) => {
                        capture_deadline = Some(deadline);
                        full_batch = false;
                        break;
                    }
                    CapturePacket::Pending => {
                        full_batch = false;
                        break;
                    }
                    CapturePacket::Expired => {
                        overlap_units = 0;
                        encoder.reset();
                        silence.break_source();
                        repair.discard_source(evidence_time(clock()));
                        #[cfg(feature = "audio-latency")]
                        {
                            pending_tag = None;
                        }
                        continue;
                    }
                };
                let captured = if flushing { 0 } else { layout.as_ref().map_or(samples.len(), |layout| layout.captured) };
                let policy = s.preferences.policy();
                if codec != active_codec {
                    encoder.reset();
                    silence.break_source();
                    repair.discard_source(evidence_time(clock()));
                    #[cfg(feature = "audio-latency")]
                    { pending_tag = None; }
                    active_codec = codec;
                }
                let (kbps, channels) = match codec {
                    SendCodec::Lc3 => (preferences.lc3_bitrate_kbps, preferences.lc3_channels),
                    SendCodec::Opus => (preferences.opus_bitrate_kbps, preferences.opus_channels),
                };
                control.select_bitrate(kbps);
                let rate = if recovering { control.unconfirmed_rate() } else { control.rate };
                let encoding = codec::PrimaryEncoding::selected(rate, policy.protection.strength(), codec, kbps, channels, preferences.opus_signal);
                let opus_permit = repeat_settings.filter(|settings| {
                    codec == SendCodec::Opus && settings.preference == preferences
                        && settings.protection == policy.protection.strength()
                        && s.peer_accepts_opus_repeat(generation)
                }).map(|settings| codec::repair_repeat::OpusPermit {
                    scope: codec::repair_repeat::Scope { peer, generation, source },
                    input_source, settings,
                    encoding: SentEncoding { generation, source: input_source, codec, bitrate: encoding.bitrate() as u32 },
                    #[cfg(feature = "audio-latency")]
                    native_route: s.latency.native_capture_route.load(Ordering::Acquire),
                    #[cfg(feature = "audio-latency")]
                    capture_epoch,
                });
                let ready = encoder.prepare(encoding);
                #[cfg(feature = "audio-latency")]
                let tag = ready.as_ref().ok().and_then(|()| {
                    let epoch = capture_epoch;
                    let first = sequence * (codec::FRAME_SAMPLES / CHANNELS) as u64;
                    let frames = samples.len() / CHANNELS;
                    // A mark carried by the codec overlap can be due now while
                    // the next capture mark belongs to the following packet.
                    let carried =
                        latency::PendingTag::for_packet(&mut pending_tag, first, frames, epoch);
                    // Diagnostic contention may omit a local stage receipt,
                    // never the incumbent capture mark or wire timing tag.
                    if let Some(mark) = s.latency.capture.load() {
                        let cutoff = s.latency.capture_after.load(Ordering::Acquire);
                        if let Some(offset) =
                            mark.packet_offset(start, captured, epoch, cutoff)
                        {
                            #[cfg(all(feature = "sender-stage-diagnostics", not(target_os = "android")))]
                            let captured_stage=s.latency.capture.load_staged()
                                .filter(|(saved,_)| *saved==mark).and_then(|(_,stage)|stage);
                            let offset = layout.as_ref().map_or(offset, |layout| layout.codec_offset(offset));
                            let upper = s.timing_now();
                            if let Some(timing) = mark.origin.resolve(
                                s.latency.native_capture_route.load(Ordering::Acquire),
                                upper,
                            ) {
                                if let Some(elapsed_ns) = upper.checked_sub(timing.time_ns) {
                                    s.audio_evidence.tx_capture_to_encode.record(
                                        timing.time_ns / 1_000_000,
                                        elapsed_ns,
                                        timing.uncertainty_ns,
                                    );
                                }
                                pending_tag = Some(latency::PendingTag {
                                    #[cfg(all(feature = "sender-stage-diagnostics", not(target_os = "android")))]
                                    stage: captured_stage.and_then(|stage|sender_stage::EncodeStage::at(stage,sender_stage::Scope::current(s),upper)),
                                    decoded_frame: first
                                        + (offset / CHANNELS + encoder.delay_frames(encoding)) as u64,
                                    timing,
                                    epoch,
                                    native_route: mark.origin.native_route(),
                                });
                            }
                        }
                    }
                    latency::PendingTag::for_packet(&mut pending_tag, first, frames, epoch)
                        .or(carried)
                });
                let mut encoded = [0; codec::MAX_PACKET];
                let observed = codec::sample_stage(sequence).then(Instant::now);
                let encoded_len = ready.and_then(|()| encoder.encode(samples, encoding, &mut encoded));
                // The sender may have been descheduled after reading PCM.
                // Check the overflow again before publishing that packet.
                let source_replaced = input_source != s.capture_source.load(Ordering::Acquire);
                if source_replaced {
                    s.dropped_capture.fetch_add((captured / CHANNELS) as u64, Ordering::Relaxed);
                }
                if source_replaced || s.discard_stale_capture(captured) {
                    overlap_units = 0;
                    encoder.reset();
                    silence.break_source();
                    repair.discard_source(evidence_time(clock()));
                    #[cfg(feature = "audio-latency")]
                    {
                        pending_tag = None;
                    }
                    continue;
                }
                let id = codec::repair::FrameIdentity {
                    sequence,
                    slots: 1,
                    format: encoding.format,
                    source,
                };
                sequence += 1;
                if let Some(observed) = observed.filter(|_| encoded_len.is_ok()) {
                    s.audio_evidence
                        .record_encode(s.start, observed, samples.len());
                }
                let Ok(len) = encoded_len else {
                    overlap_units = 0;
                    silence.break_source();
                    repair.discard_source(evidence_time(clock()));
                    #[cfg(feature = "audio-latency")]
                    {
                        pending_tag = None;
                    }
                    continue;
                };
                let signal = samples.iter().any(|&sample| sample != 0);
                overlap_units = if signal { encoder.drain_units(encoding) } else { overlap_units.saturating_sub(1) };
                #[cfg(feature = "audio-latency")]
                let stamp = tag
                    .filter(|_| {
                        capture_epoch == s.latency.epoch.load(Ordering::Acquire)
                            && s.latency.peer_support.load(Ordering::Acquire)
                    })
                    .and_then(|tag| {
                        tag.encode_current(
                            s.latency.native_capture_route.load(Ordering::Acquire),
                            s.latency.capture_after.load(Ordering::Acquire),
                        )
                    });
                #[cfg(not(feature = "audio-latency"))]
                let stamp: Option<[u8; 0]> = None;
                let header = stamp.as_ref().map_or(0, |stamp| stamp.len());
                let ip_udp = if peer.addr.is_ipv4() { 28 } else { 48 };
                #[cfg(feature = "audio-latency")]
                let continuous = source == s.latency.capture_after.load(Ordering::Acquire);
                #[cfg(not(feature = "audio-latency"))]
                let continuous = true;
                // Classify after encoding: a zero capture can still carry the
                // previous note in LC3's overlap. Never threshold either channel.
                let encoded_quiet = if !signal && continuous {
                    codec::canonical_unit(id.format, &encoded[..len])
                        .map(|unit| (id.format, unit))
                } else {
                    None
                };
                // A fully encoded, subsequently measured gap can use the same
                // canonical LC3 run on the wire. Only genuine capture can
                // certify the FIFO's sparse input optimization.
                let quiet_profile = encoded_quiet.filter(|_| !flushing && layout.as_ref()
                    .is_none_or(|layout| layout.measured_silence));
                let preceding = match silence.plan(
                    id.sequence,
                    id.source,
                    quiet_profile,
                    stamp.is_some(),
                ) {
                    silence_run::Transmission::Primary(span) => span,
                    silence_run::Transmission::Silent(notice) => {
                        if captured == samples.len()
                            && input_source == s.capture_source.load(Ordering::Acquire)
                            && generation == s.audio_evidence.link_generation.load(Ordering::Acquire)
                        {
                            s.capture.certify_idle(start.wrapping_add(samples.len()), idle_generation);
                        }
                        if let Some(entry) = notice {
                            let mut body = [0; silence_run::DOUBLE_SPAN_BYTES];
                            let body = entry.write(&mut body);
                            let sent = !recovering && !s.return_path.recovering(generation)
                                && !s.return_path.source_revoked(input_source)
                                && input_source == s.capture_source.load(Ordering::Acquire)
                                && generation == s.audio_evidence.link_generation.load(Ordering::Acquire)
                                && send(peer.addr, Kind::SilenceSpan, body, None);
                            s.record_silence_handoff(sent, peer.addr, body.len());
                        }
                        // A resumed source may be waiting behind these exact zeroes. Prove
                        // the next identical step leaves all native state unchanged before
                        // certifying any slots without invoking LC3.
                        #[cfg(feature = "audio-latency")]
                        let marker_pending = pending_tag.is_some();
                        #[cfg(not(feature = "audio-latency"))]
                        let marker_pending = false;
                        if captured == samples.len() && !marker_pending && s.capture.silent_prefix() >= codec::FRAME_SAMPLES * 8
                            && encoder.fixed_zero_unit(encoding).is_some_and(|unit| {
                                Some((encoding.format, unit)) == quiet_profile
                            })
                        {
                            let slots = s.take_quiet_slots(
                                idle_generation,
                                #[cfg(feature = "audio-latency")]
                                capture_epoch,
                                #[cfg(feature = "audio-latency")]
                                source,
                            );
                            if slots != 0 {
                                overlap_units = overlap_units.saturating_sub(slots);
                                sequence += slots as u64;
                                silence.extend_fixed(sequence);
                            }
                        }
                        continue;
                    }
                };
                let prefix = preceding.map_or(0, |_| silence_run::WRAP_BYTES);
                let carrier = codec::repair::Carrier {
                    id,
                    now: evidence_time(clock()),
                    signal,
                    current_source: continuous && !recovering,
                    overhead: ip_udp + wire::OVERHEAD + codec::HEADER + header + prefix,
                    nominal_codec_bytes: rate.bitrate as usize * usize::from(id.slots) / 800,
                };
                // Age permission starts before the original handoff; a pause
                // during that handoff must not mint a new repeat lifetime.
                let opus_handoff_started = carrier.now;
                let wire_overhead = carrier.overhead;
                let plain_wire = wire_overhead + len;
                #[cfg(feature = "audio-latency")]
                const PREFIX: usize = latency::TAG_BYTES;
                #[cfg(not(feature = "audio-latency"))]
                const PREFIX: usize = 0;
                let mut body =
                    [0; silence_run::WRAP_BYTES + PREFIX + codec::HEADER + codec::MAX_PACKET];
                #[cfg(feature = "audio-latency")]
                let kind = if let Some(stamp) = stamp {
                    body[prefix..prefix + header].copy_from_slice(&stamp);
                    Kind::TaggedLc3
                } else {
                    Kind::Lc3Audio
                };
                #[cfg(not(feature = "audio-latency"))]
                let kind = Kind::Lc3Audio;
                let kind = if let Some(span) = preceding {
                    body[..silence_run::SPAN_BYTES].copy_from_slice(&span.bytes());
                    body[silence_run::SPAN_BYTES] = kind as u8;
                    Kind::AfterSilence
                } else {
                    kind
                };
                let header = prefix + header;
                let offset = header + codec::HEADER;
                let write_header = |body: &mut [u8], protected| {
                    body[header..offset].copy_from_slice(&codec::typed_header(
                        id.sequence,
                        signal,
                        id.slots,
                        id.format,
                        protected,
                    ));
                };
                // A blocked terminal write cannot refresh an old capture receipt.
                let primary_scope=s.return_scope(generation, input_source);
                let primary_started = (signal && captured != 0 && continuous && !flushing && primary_scope.cutoff==source)
                    .then(|| evidence_time(clock()));
                #[cfg(all(feature = "sender-stage-diagnostics", not(target_os = "android")))]
                // Conservative bracket of the guarded call, including sealing
                // and any allowed retry; not an exact UDP syscall timestamp.
                let handoff_lower = std::cell::Cell::new(None);
                #[cfg(all(feature = "sender-stage-diagnostics", not(target_os = "android")))]
                let handoff_upper = std::cell::Cell::new(None);
                let mut carries_repair = false;
                let sent = repair.send(carrier, &encoded[..len], |protected, payload| {
                    carries_repair = protected;
                    write_header(&mut body, protected);
                    body[offset..offset + payload.len()].copy_from_slice(payload);
                    let same_route = || {
                        input_source == s.capture_source.load(Ordering::Acquire)
                            && generation == s.audio_evidence.link_generation.load(Ordering::Acquire)
                    };
                    let allowed = |attempt| {
                        if !same_route() || s.stopped.load(Ordering::Acquire)
                            || recovering != s.return_path.recovering(generation)
                            || s.playback_owner.retained()
                            || !s.return_path.permits_capture(
                                s.return_scope(generation, input_source),
                                || evidence_time(clock()),
                            )
                        {
                            return false;
                        }
                        if matches!(attempt, AudioAttempt::First) {
                            return true;
                        }
                        #[cfg(feature = "audio-latency")]
                        if source != s.latency.capture_after.load(Ordering::Acquire) {
                            return false;
                        }
                        !s.stopped.load(Ordering::Acquire)
                            && !s.capture_expired.load(Ordering::Acquire)
                            && s.connected.load(Ordering::Acquire)
                    };
                    #[cfg(all(feature = "sender-stage-diagnostics", not(target_os = "android")))]
                    if stamp.is_some() {handoff_lower.set(Some(s.timing_now()));}
                    let sent = same_route()
                        && send(
                            peer.addr,
                            kind,
                            &body[..offset + payload.len()],
                            Some(&allowed),
                        );
                    #[cfg(all(feature = "sender-stage-diagnostics", not(target_os = "android")))]
                    if sent && stamp.is_some() {handoff_upper.set(Some(s.timing_now()));}
                    if !sent && !same_route() {
                        s.dropped_capture.fetch_add((captured / CHANNELS) as u64, Ordering::Relaxed);
                    }
                    s.audio_evidence.record_audio_handoff(
                        sent,
                        wire_overhead + payload.len(),
                        Some(if protected { payload.len() - len } else { 0 }),
                    )
                });
                if sent {
                    #[cfg(test)]
                    tests::primary_return_blackout::custody_primary_handoff(
                        id.sequence, start, captured, codec, flushing, layout.is_some(),
                    );
                    let sent_at = clock();
                    last_primary = Some(sent_at);
                    let sent_encoding = Some(SentEncoding {
                        generation,
                        source: input_source,
                        codec,
                        bitrate: encoding.bitrate() as u32,
                    });
                    if last_encoding != sent_encoding {
                        *s.sent_encoding.lock().unwrap() = sent_encoding;
                        last_encoding = sent_encoding;
                    }
                    silence.submitted(id.sequence, encoded_quiet, carries_repair);
                    if let Some((end, through)) = layout.as_ref().and_then(|layout| layout.terminal_padding) {
                        s.capture_reader.lock().unwrap().submitted(end, through);
                    }
                    s.audio_evidence.record_submit(s.start, sent_at);
                    if let Some(at) = primary_started {
                        s.return_path.primary(primary_scope, at);
                    }
                    if !recovering && signal && continuous && (id.format.is_lc3() || opus_permit.is_some())
                        && repair.wants_repeat(evidence_time(sent_at), plain_wire) {
                        write_header(&mut body, false);
                        body[offset..offset + len].copy_from_slice(&encoded[..len]);
                        if id.format.is_lc3() {
                            repair.arm_repeat(codec::repair_repeat::Scope { peer, generation, source },
                                evidence_time(sent_at), kind, &body[..offset + len], plain_wire);
                        } else if let Some(permit) = opus_permit.filter(|p| s.opus_repeat_current(*p, kind)) {
                            repair.arm_opus_repeat(permit, opus_handoff_started, evidence_time(sent_at), kind, &body[..offset + len], plain_wire);
                        }
                    }
                    if signal {
                        s.sent_signal.fetch_add(1, Ordering::Relaxed);
                    }
                    s.sent.fetch_add(1, Ordering::Relaxed);
                    #[cfg(all(feature = "sender-stage-diagnostics", not(target_os = "android")))]
                    if stamp.is_some() && matches!(kind, Kind::TaggedLc3 | Kind::AfterSilence) {
                        if let Some((tag,stage,lower,upper))=tag.and_then(|tag|Some((tag,tag.stage?,handoff_lower.get()?,handoff_upper.get()?))) {
                            let scope=sender_stage::Scope::current(s);
                            if !s.stopped.load(Ordering::Acquire) && s.connected.load(Ordering::Acquire) {
                                s.sender_stages.record(stage,tag.timing(),lower,upper,scope);
                            }
                        }
                    }
                }
            }
            // Each probe can spend a write timeout on a busy socket. Attempt
            // ready audio first, then service probes even if more PCM is queued.
            let recovering = s.return_path.recovering(generation);
            let recovery_control = || {
                !s.stopped.load(Ordering::Acquire)
                    && generation == s.audio_evidence.link_generation.load(Ordering::Acquire)
                    && s.return_path.recovery_live(generation, evidence_time(clock()))
            };
            if recovering && matches!(s.mode, Mode::Join(expected) if expected == peer.addr) {
                let at = clock();
                if recovery_hello.is_none_or(|deadline| at >= deadline) {
                    try_repeat(peer.addr, Kind::Hello, &[], Some(&recovery_control));
                    recovery_hello = Some(at + HELLO_RETRY);
                }
            } else {
                recovery_hello = None;
            }
            let heartbeat_scope=s.return_scope(generation, input_source);
            let nudge = s.return_path.take_nudge(heartbeat_scope,|| evidence_time(clock()));
            if heartbeat <= now || nudge {
                let same_source = || {
                    input_source == s.capture_source.load(Ordering::Acquire)
                        && generation == s.audio_evidence.link_generation.load(Ordering::Acquire)
                        && (!nudge || s.return_scope(generation,input_source)==heartbeat_scope)
                };
                s.send_heartbeat(
                    peer.addr,
                    if nudge || recovering {None} else {silence.take_checkpoint()},
                    nudge || recovering,
                    #[cfg(test)]
                    virtual_wire_clock.then(&clock),
                    same_source,
                    |addr, kind, payload| {
                        if recovering {
                            try_repeat(addr, kind, payload, Some(&recovery_control))
                        } else {
                            send(addr, kind, payload, None)
                        }
                    },
                    generation,
                );
                heartbeat = now + HEARTBEAT;
            }
            let now = clock();
            let mut send_control = |kind, payload: &[u8]| {
                if s.playback_owner.retained() {
                    return false;
                }
                if recovering {
                    try_repeat(peer.addr, kind, payload, Some(&recovery_control))
                } else {
                    send(peer.addr, kind, payload, None)
                }
            };
            s.routes.transmit(peer.epoch, now, &mut send_control);
            s.media.transmit(peer.epoch, now, &mut send_control);
            s.preferences.transmit(peer.epoch, now, send_control);
            if recovering {
                repair.discard_source(evidence_time(now));
                if full_batch || (s.capture.len() >= codec::FRAME_SAMPLES
                    && s.return_path.permits_capture(heartbeat_scope, || evidence_time(clock()))) {
                    continue;
                }
                let wake = heartbeat.min(recovery_hello.unwrap_or(heartbeat));
                wait(wake.min(capture_deadline.unwrap_or(wake)).saturating_duration_since(clock()));
                continue;
            }
            // Yield to fresh audio before any optional repair. A late turn or
            // a different link or capture route retires pending repairs.
            let fresh = full_batch || s.capture.len() >= codec::FRAME_SAMPLES;
            #[cfg(feature = "audio-latency")]
            let source = s.latency.capture_after.load(Ordering::Acquire);
            #[cfg(not(feature = "audio-latency"))]
            let source = 0;
            let live = codec::repair_repeat::Scope {
                peer,
                generation: s.audio_evidence.link_generation.load(Ordering::Acquire),
                source,
            };
            repair.repeat_due_with_permit(evidence_time(clock()), live, fresh, &clock, |kind, body, proof| {
                let allowed = || {
                    let current = !s.stopped.load(Ordering::Acquire)
                        && s.connected.load(Ordering::Acquire)
                        && !s.return_path.recovering(generation)
                        && !s.return_path.source_revoked(input_source)
                        && !s.capture_expired.load(Ordering::Acquire)
                        && input_source == s.capture_source.load(Ordering::Acquire)
                        && generation == s.audio_evidence.link_generation.load(Ordering::Acquire);
                    current && proof.is_none_or(|proof| {
                        let at = clock();
                        proof.timely(evidence_time(at)) && at < heartbeat
                            && !s.return_path.nudge_pending(s.return_scope(generation, input_source), || evidence_time(at))
                            && s.routes.try_wait_time(at).is_some_and(|wait| !wait.is_zero())
                            && s.media.try_wait_time(at).is_some_and(|wait| !wait.is_zero())
                            && s.preferences.try_wait_time(at).is_some_and(|wait| !wait.is_zero())
                            && s.opus_repeat_current(proof.permit, kind)
                            && s.capture.len() < codec::FRAME_SAMPLES
                            && !capture_deadline.is_some_and(|deadline| at >= deadline)
                            && s.feedback_receipt.snapshot(generation).map_or(0, |r| r.report) == last_feedback
                            && proof.timely(evidence_time(clock()))
                    })
                };
                let guard = (proof.is_some() || s.return_path.enabled()).then_some(&allowed as &dyn Fn() -> bool);
                let sent = allowed() && try_repeat(peer.addr, kind, body, guard);
                if sent {
                    s.audio_evidence.record_submit(s.start, clock());
                }
                let ip_udp = if peer.addr.is_ipv4() { 28 } else { 48 };
                s.audio_evidence.record_audio_handoff(
                    sent,
                    ip_udp + wire::OVERHEAD + body.len(),
                    None,
                )
            });
            let expired = repair.take_repeat_deadline_expired();
            if expired != 0 {
                s.audio_evidence
                    .repeat_deadline_expired
                    .fetch_add(expired, Ordering::Relaxed);
            }
            if fresh {
                continue;
            }
            // Artwork uses the nonblocking socket path after fresh and repair audio.
            s.media.transmit_artwork(peer.epoch, clock(), |kind, body| {
                let allowed = || {
                    !s.return_path.recovering(generation) && s.capture.len() < codec::FRAME_SAMPLES
                };
                let guard = s.return_path.enabled().then_some(&allowed as &dyn Fn() -> bool);
                allowed() && try_repeat(peer.addr, kind, body, guard)
            });
        } else {
            if heartbeat <= clock() {
                let interval = if let Mode::Join(destination) = s.mode {
                    send(destination, Kind::Hello, &[], None);
                    HELLO_RETRY
                } else {
                    HEARTBEAT
                };
                heartbeat = clock() + interval;
            }
        }
        let now = clock();
        let delay = heartbeat.min(capture_deadline.unwrap_or(heartbeat)).saturating_duration_since(now);
        wait(if peer.is_some() {
            delay
                .min(repair.repeat_wait(evidence_time(now)))
                .min(s.media.wait_time(now))
                .min(s.media.artwork_wait_time(now))
                .min(s.routes.wait_time(now))
                .min(s.preferences.wait_time(now))
        } else {
            delay
        });
    }
}

struct Pending {
    peer: Peer,
    challenge: [u8; 16],
    issued: Instant,
}

// Only the just-committed proof may retry a lost final reply. This is not
// authority to reconnect: the original deadline and binding remain fixed.
struct EstablishedRetry {
    proof: Pending,
    generation: u64,
    challenge_at: Option<Instant>,
    established_at: Option<Instant>,
    challenges: u8,
    replies: u8,
}

impl EstablishedRetry {
    fn timely(&self, now: Instant) -> bool {
        now.checked_duration_since(self.proof.issued)
            .is_some_and(|age| age < CHALLENGE_TIMEOUT)
    }

    fn current(&self, s: &Shared) -> bool {
        let Ok(peer) = s.peer.try_lock() else {
            return false;
        };
        self.timely(return_probe::control_now())
            && peer.current == Some(self.proof.peer)
            && !peer.retired_unbound
            && !s.stopped.load(Ordering::Acquire)
            && !s.remote_disconnected.load(Ordering::Acquire)
            && s.connected.load(Ordering::Acquire)
            && self.generation == s.audio_evidence.link_generation.load(Ordering::Acquire)
            && !s.return_path.recovering(self.generation)
    }

    fn send(&mut self, s: &Shared, kind: Kind) {
        let now = return_probe::control_now();
        if !self.current(s) {
            return;
        }
        let (last, attempts) = if kind == Kind::Challenge {
            (self.challenge_at, self.challenges)
        } else {
            (self.established_at, self.replies)
        };
        if attempts >= 4
            || last.is_some_and(|at| {
                now.checked_duration_since(at)
                    .is_none_or(|age| age < HELLO_RETRY / 2)
            })
        {
            return;
        }
        let mut body = [0; 32];
        body[..16].copy_from_slice(&self.proof.peer.epoch);
        body[16..].copy_from_slice(&self.proof.challenge);
        let attempted = std::cell::Cell::new(None);
        let allowed = || self.current(s);
        s.seal_repeat_if_current(kind, &body, Some(&allowed), |packet| {
            attempted.set(Some(return_probe::control_now()));
            #[cfg(test)]
            if let Some(sent) = tests::primary_return_blackout::reverse_handoff(s, kind, packet) {
                return sent.is_ok_and(|len| len == packet.len());
            }
            s.try_send_packet(self.proof.peer.addr, packet)
        });
        // A transient guard/lock conflict did not attempt a socket handoff.
        if let Some(at) = attempted.get() {
            if kind == Kind::Challenge {
                self.challenges += 1;
                self.challenge_at = Some(at);
            } else {
                self.replies += 1;
                self.established_at = Some(at);
            }
        }
    }
}

struct ExpiredPeer {
    peer: Peer,
    deadline_us: u64,
    latest_counter: u64,
    latest_pending_counter: u64,
    first_ping_us: Option<u64>,
}

impl ExpiredPeer {
    fn retry_deadline(&mut self, peer: Peer, counter: u64, now_us: u64) -> Option<u64> {
        if self.peer != peer || now_us >= self.deadline_us || counter <= self.latest_counter {
            return None;
        }
        self.latest_counter = counter;
        let first_ping_us = *self.first_ping_us.get_or_insert(now_us);
        // Separate fresh probes keep a burst of delayed packets from prolonging teardown.
        (now_us - first_ping_us >= (HEARTBEAT / 2).as_micros() as u64).then_some(self.deadline_us)
    }
}

struct Receiver {
    returns: return_probe::State,
    activity: ReceiveActivity,
    peer: Option<Peer>,
    pending: Option<Pending>,
    established_retry: Option<EstablishedRetry>,
    last_seen: Instant,
    replay: ReplayWindow,
    first_counter: u64,
    latest_bound_counter: u64,
    expired_peer: Option<ExpiredPeer>,
    feedback_counter: u64,
    opus: codec::Playback,
    quality: quality::QualitySample,
}

impl Receiver {
    fn connect(&mut self, s: &Shared, peer: Peer, first_counter: u64, announce: impl FnOnce()) {
        self.established_retry = None;
        let continuation = self.returns.episode.filter(|episode| episode.continuing);
        let expected = continuation.map(|episode| (peer, episode.scope.generation))
            .or_else(|| self.peer.filter(|_| self.returns.receive_only)
                .map(|old| (old, self.returns.generation)));
        let previous_peer = s.last_confirmed_peer();
        let same_epoch = previous_peer.is_some_and(|previous| previous.epoch == peer.epoch);
        let mut generation = 0;
        let published = s.publish_peer_if(expected, Some(peer), TransitionAges::default(), continuation, || {
            generation = s.audio_evidence.link_generation.load(Ordering::Acquire);
            announce();
        });
        if published {
            self.activity.reset();
            self.peer = Some(peer);
            self.expired_peer = None;
            let now = return_probe::now();
            self.returns = Default::default();
            self.returns.last = Some(now);
            self.returns.generation = generation;
            self.last_seen = now.active;
            if previous_peer != Some(peer) {
                self.replay = ReplayWindow::default();
            }
            self.replay.accept(first_counter);
            self.first_counter = first_counter;
            self.latest_bound_counter = first_counter;
            self.feedback_counter = if same_epoch {
                self.feedback_counter.max(first_counter)
            } else {
                first_counter
            };
            self.opus.reset(now.active);
            s.audio_evidence.reset_receive_stages();
            self.quality.reset();
        } else if continuation.is_none() {
            self.peer = None;
            self.pending = None;
            self.returns = Default::default();
        }
    }

    fn expiry_due(&self, now: Instant) -> bool {
        if self.returns.receive_only {
            return self.returns.last
                .is_none_or(|last| now.saturating_duration_since(last.active) >= LINK_TIMEOUT);
        }
        self.peer.is_some()
            && self
                .returns
                .due(now)
                .unwrap_or_else(|| now.saturating_duration_since(self.last_seen) >= LINK_TIMEOUT)
    }

    fn expire(&mut self, s: &Shared) {
        self.return_tick(s, return_probe::now());
    }

    fn return_tick(&mut self, s: &Shared, now: EvidenceTime) {
        self.return_tick_with(s, now, return_probe::now);
    }

    fn return_tick_with(
        &mut self,
        s: &Shared,
        now: EvidenceTime,
        commit: impl Fn() -> EvidenceTime,
    ) {
        let Some(peer) = self.peer else {
            return;
        };
        if self.returns.generation != s.audio_evidence.link_generation.load(Ordering::Acquire) {
            // Only the owner of the current binding can publish or retire it.
            self.returns = Default::default();
            self.peer = None;
            self.pending = None;
            return;
        }
        let generation = self.returns.generation;
        let current_scope = || s.return_scope(generation, s.capture_source.load(Ordering::Acquire));
        let scope = current_scope();
        let live_binding = |address: &PeerAddress| {
            address.current == Some(peer)
                && !address.retired_unbound
                && s.audio_evidence.link_generation.load(Ordering::Acquire) == scope.generation
                && !s.stopped.load(Ordering::Acquire)
                && !s.remote_disconnected.load(Ordering::Acquire)
        };
        let live = |address: &PeerAddress| live_binding(address) && current_scope() == scope;
        if self.returns.receive_only {
            if s.retained_playback_live_at(now) {
                let evidence = self.returns.receive_only_confirmation
                    .or_else(|| s.rtt_evidence.fence().zip(now.deadline_age));
                self.returns.receive_only_confirmation = evidence;
                if let Some((echo, rtt)) = evidence.and_then(|(fence, entered)| {
                    s.rtt_evidence.confirmed_after(generation, fence, entered, now)
                }) {
                    let Some(address) = s.try_peer_address() else { return; };
                    if s.routes.resume_starts_if(|stop_deadline| {
                        let committed = commit();
                        live(&address) && s.retained_playback_live_at(committed)
                            && stop_deadline.is_none_or(|end| committed.active >= end)
                            && committed.active >= echo.active
                            && echo.age.is_some_and(|age| {
                                committed.deadline_since(age).is_some_and(|age| age <= Duration::from_millis(750))
                            })
                    }) {
                        self.returns.receive_only = false;
                        self.returns.receive_only_confirmation = None;
                        let confirmed = self.returns.last.filter(|last| last.active > echo.active)
                            .unwrap_or(echo);
                        self.returns.last = Some(confirmed);
                        self.last_seen = confirmed.active;
                        s.rtt_micros.store(rtt + 1, Ordering::Relaxed);
                        let observed = echo.active.saturating_duration_since(s.start).as_millis() as u64;
                        s.rtt_observed_ms.store(1 + observed, Ordering::Release);
                        // Only transport recovered. Source revocation and
                        // platform consent remain independently authoritative.
                        s.connected.store(true, Ordering::Release);
                        s.playback_owner.clear_retained();
                        s.return_path.clear();
                        drop(address);
                        s.wake_sender();
                    }
                }
                return;
            }
        } else if let Some(mut episode) = self.returns.episode {
            if episode.scope != scope && !episode.expired(now) {
                // Replacing a capture route fences outgoing evidence. It changes
                // neither the original grace cutoff nor an earned receive deadline.
                let Some(fence) = s.rtt_evidence.fence() else { return; };
                let Some(address) = s.try_peer_address() else { return; };
                let committed = commit();
                if let Some(age) = committed.deadline_age.filter(|_|live(&address) && !episode.expired(committed)) {
                    episode.scope = scope;
                    episode.fence = fence;
                    episode.entered = age;
                    self.returns.episode = Some(episode);
                    s.return_path.cancel_nudge();
                }
                return;
            }
            if episode.scope == scope && !episode.expired(now) {
                if let Some((echo, rtt)) = s.rtt_evidence.confirmed_after(
                    scope.generation,
                    episode.fence,
                    episode.entered,
                    now,
                ) {
                    let Some(address) = s.try_peer_address() else {
                        return;
                    };
                    let eligible = |committed: EvidenceTime| {
                        live(&address) && !episode.expired(committed)
                            && committed.active >= echo.active
                            && echo.age.and_then(|stamp| committed.age_since(stamp))
                                .is_some_and(|age| age <= Duration::from_millis(750))
                            && (episode.has_recovered() || !episode.expired(echo))
                    };
                    let committed = commit();
                    if eligible(committed) {
                        if episode.continuing && !s.return_path.permits_capture(scope, || committed) {
                            s.discard_unconfirmed_capture();
                            if !eligible(commit()) {
                                return;
                            }
                        }
                        self.returns.episode = None;
                        // A newer accepted original can already have restored inbound media.
                        let last = self
                            .returns
                            .last
                            .filter(|t| t.active > echo.active)
                            .unwrap_or(echo);
                        self.returns.last = Some(last);
                        self.last_seen = last.active;
                        s.rtt_micros.store(rtt + 1, Ordering::Relaxed);
                        let observed =
                            echo.active.saturating_duration_since(s.start).as_millis() as u64;
                        s.rtt_observed_ms.store(1 + observed, Ordering::Release);
                        s.return_path.clear();
                    }
                }
                return;
            }
            if s.return_path.enabled() {
                if let Some(continuation) = episode.continuation(now) {
                    let Some(address) = s.try_peer_address() else { return; };
                    let committed = commit();
                    if live(&address) && !continuation.expired(committed) {
                        let grant = (continuation.original_scope == scope
                            && s.return_path.qualifies(scope, committed)
                            && !s.return_path.source_revoked(scope.source))
                            .then_some(scope);
                        self.returns.episode = Some(continuation);
                        s.return_path.continue_on_socket(continuation, grant);
                        if grant.is_none() {
                            s.discard_unconfirmed_capture();
                        }
                        drop(address);
                        s.wake_sender();
                        return;
                    }
                }
            }
        } else {
            if now.active.saturating_duration_since(self.last_seen) < LINK_TIMEOUT {
                return;
            }
            if let Some(mut episode) = self
                .returns
                .last
                .filter(|at| at.active == self.last_seen)
                .and_then(|last| {
                    return_probe::Episode::new(scope, s.rtt_evidence.fence()?, last, now)
                })
                .filter(|_| s.return_path.qualifies(scope, now))
            {
                let Some(address) = s.try_peer_address() else {
                    return;
                };
                let committed = commit();
                if live(&address)
                    && !episode.expired(committed)
                    && s.return_path.qualifies(scope, committed)
                {
                    episode.entered = committed.deadline_age.unwrap();
                    episode.original_entry = committed;
                    self.returns.episode = Some(episode);
                    s.return_path.enter(episode);
                    drop(address);
                    s.wake_sender();
                    return;
                }
            }
        }
        if self.returns.episode.is_some_and(|episode| episode.continuing) {
            let Some(address) = s.try_peer_address() else { return; };
            let committed = commit();
            if live_binding(&address) {
                if let Some(native) = self.current_native_output(s, committed).filter(|native| {
                    self.returns.episode.is_some_and(|episode| {
                        episode.expired(committed) && native.received.active > episode.original_entry.active
                            && native.received.age.zip(episode.original_entry.deadline_age)
                                .is_some_and(|(received, entered)| received > entered)
                    })
                }) {
                    // The outgoing transport probe reached its original cutoff.
                    // Preserve RX before closing the ordinary transport path.
                    s.playback_owner.retain(native, s.start);
                    s.connected.store(false, Ordering::Release);
                    s.routes.set_starts_paused(true);
                    s.discard_unconfirmed_capture();
                    self.returns.episode = None;
                    self.returns.receive_only = true;
                    self.returns.last = Some(native.received);
                    self.returns.receive_only_confirmation = s.rtt_evidence.fence().zip(committed.deadline_age);
                    drop(address);
                    s.wake_sender();
                    return;
                }
            }
        }
        let ages = s.transition_at(&self.activity, now.active);
        if !s.publish_peer_if(Some((peer, scope.generation)), None, ages, None, || {}) {
            // A different binding already won the peer lock.
            self.peer = None;
            self.pending = None;
            self.returns = Default::default();
            return;
        }
        self.returns = Default::default();
        self.peer = None;
        self.pending = None;
        self.expired_peer = Some(ExpiredPeer {
            peer,
            // The other endpoint may retain the same socket for one liveness interval.
            deadline_us: s
                .elapsed_micros()
                .saturating_add(return_probe::SAME_SOCKET_RETRY.as_micros() as u64),
            latest_counter: self.latest_bound_counter,
            latest_pending_counter: self.latest_bound_counter,
            first_ping_us: None,
        });
        self.opus.reset(now.active);
        s.audio_evidence.reset_receive_stages();
    }

    fn current_native_output(
        &self, s: &Shared, now: EvidenceTime,
    ) -> Option<playback_owner::NativeOriginal> {
        self.returns.native_original.filter(|native| {
            s.playback_owner.active() == Some(native.owner)
                && s.playout.recovery_epoch() == native.route
                && native.fresh(now)
        })
    }

    // True permits another bounded read past an ordinary duplicate on this
    // exact link. Only normal handling can refresh last_seen.
    #[cfg(test)]
    fn handle_liveness_read(&mut self, s: &Shared, message: Option<(SocketAddr, Frame<'_>)>) -> bool {
        self.handle_liveness_received(s, message, EvidenceTime::capture())
    }

    fn handle_liveness_received(
        &mut self,
        s: &Shared,
        message: Option<(SocketAddr, Frame<'_>)>,
        feedback_ingress: impl Into<EvidenceTime>,
    ) -> bool {
        let feedback_ingress = feedback_ingress.into();
        if s.stopped.load(Ordering::Acquire) {
            return false;
        }
        let from_current_link = message.as_ref().is_some_and(|(addr, frame)| {
            self.peer
                .is_some_and(|peer| peer.addr == *addr && peer.epoch == frame.epoch)
                && !matches!(
                    frame.kind,
                    Kind::Hello | Kind::Challenge | Kind::Confirm | Kind::Established
                )
        });
        if !from_current_link {
            self.expire(s);
        }
        if let Some((addr, frame)) = message {
            self.handle_with_ingress(s, addr, frame, feedback_ingress);
        }
        // Preserve immediate expiry before handshake/other-link handling above.
        // An accepted explicit close ends the worker without a recovery window.
        from_current_link && !s.stopped.load(Ordering::Acquire) && self.expiry_due(Instant::now())
    }

    fn check_liveness(
        &mut self,
        s: &Shared,
        started: Instant,
        mut read: impl FnMut(&mut Self) -> bool,
        now: impl FnMut() -> Instant,
    ) {
        liveness_queue::drain(started, || read(self), now);
        // A rejected queue must not earn a fresh budget in the outer loop.
        // Goodbye already closed the link and must not create an expired peer.
        if !s.stopped.load(Ordering::Acquire) {
            self.expire(s);
        }
    }

    fn open_datagram<'a>(
        &self,
        s: &Shared,
        addr: SocketAddr,
        packet: &'a mut [u8],
        check_liveness: bool,
    ) -> Option<(SocketAddr, Frame<'a>)> {
        if matches!(s.mode, Mode::Join(expected) if addr != expected)
            || (!check_liveness && self.peer.is_some_and(|peer| peer.addr != addr))
        {
            return None;
        }
        s.wire.open(packet).map(|frame| (addr, frame))
    }

    #[cfg(unix)]
    fn take_ready_datagram(&mut self, s: &Shared, packet: &mut [u8]) -> bool {
        use rustix::net::{recvfrom, RecvFlags, SocketAddrAny};
        if s.stopped.load(Ordering::Acquire) || self.expiry_due(Instant::now()) {
            return false;
        }
        // Per-read flags leave the sender's socket and its blocking policy alone.
        let Ok((len, source)) = recvfrom(&s.socket, packet, RecvFlags::DONTWAIT) else {
            return false;
        };
        let feedback_ingress = EvidenceTime::capture();
        if s.stopped.load(Ordering::Acquire) {
            return false;
        }
        let addr = match source {
            Some(SocketAddrAny::V4(addr)) => SocketAddr::V4(addr),
            Some(SocketAddrAny::V6(addr)) => SocketAddr::V6(addr),
            _ => return true,
        };
        if let Some((addr, frame)) = self.open_datagram(s, addr, &mut packet[..len], false) {
            self.handle_with_ingress(s, addr, frame, feedback_ingress);
        }
        true
    }

    fn read_datagram(&mut self, s: &Shared, packet: &mut [u8], check_liveness: bool) -> bool {
        if s.stopped.load(Ordering::Acquire) {
            return false;
        }
        let received = s.socket.recv_from(packet);
        let feedback_ingress = EvidenceTime::capture();
        if s.stopped.load(Ordering::Acquire) {
            return false;
        }
        let (message, retry_delay) = match received {
            Ok((len, addr)) => (
                self.open_datagram(s, addr, &mut packet[..len], check_liveness),
                false,
            ),
            Err(error) => (
                None,
                !matches!(
                    error.kind(),
                    io::ErrorKind::TimedOut
                        | io::ErrorKind::WouldBlock
                        | io::ErrorKind::Interrupted
                ),
            ),
        };
        let retry_liveness = if check_liveness {
            self.handle_liveness_received(s, message, feedback_ingress)
        } else {
            if let Some((addr, frame)) = message {
                self.handle_with_ingress(s, addr, frame, feedback_ingress);
            }
            false
        };
        if retry_delay {
            thread::sleep(Duration::from_millis(5));
        }
        retry_liveness
    }

    fn observe_returning_pings(&mut self, s: &Shared, peer: Peer, counter: u64) {
        if let Some(deadline) = self
            .expired_peer
            .as_mut()
            .and_then(|expired| expired.retry_deadline(peer, counter, s.elapsed_micros()))
        {
            let mut address = s.peer.lock().unwrap();
            if !address.retired_unbound {
                address.same_socket_retry_until_us = deadline;
            }
        }
    }

    fn observe_pending_recovery(&mut self, s: &Shared, peer: Peer, counter: u64) {
        let Some(expired) = &mut self.expired_peer else {
            return;
        };
        let deadline =
            if let Some(pending) = self.pending.as_ref().filter(|p| p.peer == expired.peer) {
                // Native recovery may reuse or replace Pending on delayed traffic. Its
                // local issuance time alone does not justify retaining the old socket.
                if peer != pending.peer || counter <= expired.latest_pending_counter {
                    return;
                }
                expired.latest_pending_counter = counter;
                let pending_until_us = (pending.issued + CHALLENGE_TIMEOUT)
                    .saturating_duration_since(s.start)
                    .as_micros() as u64;
                expired.deadline_us.min(pending_until_us)
            } else {
                0
            };
        let mut address = s.peer.lock().unwrap();
        if !address.retired_unbound {
            address.pending_retry_until_us = deadline;
        }
    }

    fn sync_playback_policy(&mut self, s: &Shared) {
        self.opus.set_protection_preference(s.preferences.policy().protection.strength());
        self.opus.set_measured_hold_route(s.playout.recovery_epoch());
    }

    fn receive_silence(&mut self, s: &Shared, span: silence_run::SilenceSpan, now: Instant) {
        self.sync_playback_policy(s);
        self.opus.note_silence(span, now);
    }

    fn receive_lc3(
        &mut self,
        s: &Shared,
        payload: &[u8],
        #[cfg(feature = "audio-latency")] tag: Option<latency::AudioTag>,
        #[cfg(not(feature = "audio-latency"))] tag: Option<codec::AudioTag>,
        repeat: bool,
        ingress: EvidenceTime,
        #[cfg(test)] received_at: Option<Instant>,
    ) {
        if repeat && codec::is_opus_record(payload)
            && !s.peer_accepts_opus_repeat(s.audio_evidence.link_generation.load(Ordering::Acquire))
        { return; }
        self.sync_playback_policy(s);
        #[cfg(feature = "receive-burst-diagnostics")]
        self.opus.before_burst_intake(&s.receive_burst);
        #[cfg(test)]
        let now = received_at.unwrap_or_else(return_probe::control_now);
        #[cfg(not(test))]
        let now = return_probe::control_now();
        // Preserve the original receive scope even if this unit has no tag.
        // A tagged upgrade cannot acquire a successor presentation scope.
        #[cfg(feature = "audio-latency")]
        let presentation = s.latency.presentation_admission(self.returns.generation);
        #[cfg(feature = "audio-latency")]
        let tag = tag.map(|tag| latency::ReceivedAudioTag::new(tag, presentation));
        let mut arrival =
            self.opus
                .ingest_record_at(payload, now, tag, repeat, Some(s.playback_capacity().1), Some(ingress),
                    #[cfg(feature = "audio-latency")] presentation);
        if arrival == codec::Arrival::SettleBeforeRestart {
            // Retire the old, already-published interval before an intake can
            // reset predictive state. Re-evaluate the same authenticated packet
            // against the resulting source cursor.
            self.schedule_opus_with_budget(s, now, 1);
            arrival = self.opus.ingest_record_at(payload, now, tag, repeat, Some(s.playback_capacity().1), Some(ingress),
                #[cfg(feature = "audio-latency")] presentation);
            debug_assert_ne!(arrival, codec::Arrival::SettleBeforeRestart);
        }
        match arrival {
            codec::Arrival::Accepted { signal } => {
                s.received.fetch_add(1, Ordering::Relaxed);
                if signal {
                    s.received_signal.fetch_add(1, Ordering::Relaxed);
                }
            }
            codec::Arrival::Standby => {
                // Settle only this source. A following datagram in the same
                // ready intake batch still gets its own ordinary deadline.
                self.schedule_opus_with_budget(s, now, 1);
            }
            codec::Arrival::Late => {
                s.late.fetch_add(1, Ordering::Relaxed);
            }
            codec::Arrival::Ignored | codec::Arrival::Repeat | codec::Arrival::SettleBeforeRestart => {}
        }
    }

    #[cfg(test)]
    fn record_feedback(s: &Shared, bytes: &[u8]) {
        Self::record_feedback_received(s, bytes, EvidenceTime::capture());
    }

    fn record_feedback_received(
        s: &Shared, bytes: &[u8], feedback_ingress: impl Into<EvidenceTime>,
    ) {
        let feedback_ingress = feedback_ingress.into();
        let [loss, error] = bytes.as_chunks::<2>().0 else {
            unreachable!()
        };
        let loss = u16::from_le_bytes(*loss);
        let error = u16::from_le_bytes(*error);
        if error != quality::UNCHANGED {
            let report = feedback_ingress.age
                .map_or(0, |at| quality::apply_report(at.ns() / 1_000_000, 0, error));
            s.peer_quality_report.store(report, Ordering::Relaxed);
        }
        if loss <= 1000 {
            let previous = s.audio_feedback.load(Ordering::Relaxed);
            let next = (previous.wrapping_add(1 << 16) & !0xffff) | u64::from(loss);
            // One receive worker publishes age and revision/loss together. The
            // mailbox is scoped independently of the local revision/loss word
            // retained for publication sequencing and test inspection.
            let generation = s.audio_evidence.link_generation.load(Ordering::Acquire);
            let received_ns = feedback_ingress.age.map_or(u64::MAX, AgeStamp::ns);
            s.feedback_receipt.publish(generation, next, received_ns);
            s.audio_feedback.store(next, Ordering::Relaxed);
            s.wake_sender();
        }
    }

    fn schedule_opus(&mut self, s: &Shared, now: Instant) -> bool {
        self.schedule_opus_with_budget(s, now, 4)
    }

    fn schedule_opus_with_budget(&mut self, s: &Shared, now: Instant, budget: usize) -> bool {
        let Some(peer) = self.peer else {
            return false;
        };
        if !s.playback_owner.publication_ready() {
            return self.opus.active();
        }
        let binding = s.audio_evidence.link_generation.load(Ordering::Acquire);
        let owner = s.playback_owner.active();
        self.sync_playback_policy(s);
        let opus = &mut self.opus;
        #[cfg(feature = "receive-burst-diagnostics")]
        let gap_before = opus.begin_burst_poll(&s.receive_burst, s.start, now, || {
            let busy =
                s.receive_burst.render.writing() || s.playback_reading.load(Ordering::Acquire);
            let read_before = s.playback.read_cursor() as u64;
            let write = s.playback.write_cursor() as u64;
            let floor = s.playback_floor.load(Ordering::Acquire) as u64;
            let recovery_frames = s.playout.recovery_frames() as u64;
            let read_after = s.playback.read_cursor() as u64;
            let consuming = busy
                || read_before != read_after
                || s.receive_burst.render.writing()
                || s.playback_reading.load(Ordering::Acquire);
            PollScalars {
                observed_us: s.start.elapsed().as_micros() as u64,
                read_before,
                write,
                read_after,
                floor,
                consuming,
                recovery_frames,
            }
        });
        #[cfg(feature = "receive-burst-diagnostics")]
        let publication = opus.burst_publication_scope(&s.receive_burst, now).map(|scope| {
            (scope, s.playout.device_generation(), s.playout.recovery_epoch())
        });
        #[cfg(feature = "receive-burst-diagnostics")]
        let observe_source = publication.is_some();
        #[cfg(not(feature = "receive-burst-diagnostics"))]
        let observe_source = false;
        #[cfg(feature = "receive-burst-diagnostics")]
        let publish_source = |route_epoch, start, written, length, source: Option<codec::DecodedSource>| {
            let Some((scope, device, epoch)) = publication else { return };
            let Some(source) = source else { return };
            // Under the producer lock, after the complete PCM copy and before
            // releasing the write cursor. Ring positions are interleaved samples.
            if written != codec::FRAME_SAMPLES || written != length || epoch != route_epoch
                || s.playout.device_generation() != device || !scope.live(&s.receive_burst, Instant::now())
            {
                return;
            }
            let (generation, route) = scope.identity();
            s.receive_burst.render.publish_source(
                generation, route, source.sequence, start, written, s.playback.read_cursor(),
                source.arrival, source.decision, device, epoch,
            );
        };
        #[cfg(not(feature = "audio-latency"))]
        opus.drain_to_route_budget_observed(
            now,
            Some(s),
            budget,
            || s.playback_capacity(),
            |&epoch, frames, step| s.reuse_playback_reserve(epoch, frames, step),
            observe_source,
            |route_epoch, pcm, _, recovery, _, state, _source| {
                let written = s.enqueue_decoded_playback(
                    route_epoch, pcm, recovery, state, |_start, _written| {
                        #[cfg(feature = "receive-burst-diagnostics")]
                        publish_source(route_epoch, _start, _written, pcm.len(), _source);
                        #[cfg(all(test, feature = "receive-burst-diagnostics"))]
                        tests::primary_return_blackout::custody_publish(s, _start, _written, _source);
                    },
                );
                (written == pcm.len()).then_some(route_epoch)
            },
        );
        #[cfg(feature = "audio-latency")]
        opus.drain_to_route_budget_observed(
            now,
            Some(s),
            budget,
            || {
                let (route_epoch, capacity) = s.playback_capacity();
                (
                    (route_epoch, s.latency.epoch.load(Ordering::Acquire)),
                    capacity,
                )
            },
            |&(epoch, _), frames, step| s.reuse_playback_reserve(epoch, frames, step),
            observe_source,
            |(route_epoch, epoch), pcm, _, recovery, tag, state, _source| {
                #[cfg(feature = "receive-burst-diagnostics")]
                let mut enqueue_start = None;
                let written = s.enqueue_decoded_playback(
                    route_epoch,
                    pcm,
                    recovery,
                    state,
                    |cursor, written| {
                        #[cfg(feature = "receive-burst-diagnostics")]
                        publish_source(route_epoch, cursor, written, pcm.len(), _source);
                        #[cfg(all(test, feature = "receive-burst-diagnostics"))]
                        tests::primary_return_blackout::custody_publish(s, cursor, written, _source);
                        let _accepted = s.latency.playback.store_decoded(
                            cursor,
                            written,
                            pcm.len(),
                            tag.filter(|tag| s.latency.presentation_current(tag.commitment)),
                            epoch,
                            route_epoch,
                        );
                        #[cfg(feature = "receive-burst-diagnostics")]
                        if let Some(tag) = _accepted {
                            if let Some(generation) = s.receive_burst.tag_window_generation() {
                                let output = s.latency.output_timing_generation();
                                enqueue_start = Some((generation, tag, output, monotonic_ns()));
                            }
                        }
                    },
                );
                #[cfg(feature = "receive-burst-diagnostics")]
                if let Some((generation, tag, output, before_ns)) = enqueue_start {
                    // The FIFO release-store lies between these two worker clock
                    // reads, even when the worker was preempted on either side.
                    let after_ns = monotonic_ns();
                    if s.latency.output_timing_generation() == output {
                        s.receive_burst
                            .tag_enqueued(generation, tag, before_ns, after_ns, output);
                    }
                }
                (written == pcm.len()).then_some(route_epoch)
            },
        );
        #[cfg(feature = "receive-burst-diagnostics")]
        opus.finish_burst_poll(&s.receive_burst, now, gap_before);
        let evidence = opus.take_decode_evidence();
        if let (Some(owner), Some((route, received))) = (owner, evidence.playback_original) {
            if s.playback_owner.active() == Some(owner)
                && self.returns.generation == binding
                && route == s.playout.recovery_epoch()
                && binding == s.audio_evidence.link_generation.load(Ordering::Acquire)
                && self.returns.native_original.is_none_or(|prior| prior.owner != owner
                    || prior.route != route || (received.active > prior.received.active
                        && received.age >= prior.received.age))
            {
                let native = playback_owner::NativeOriginal { owner, route, received };
                if native.fresh(return_probe::now()) {
                    self.returns.native_original = Some(native);
                }
            }
        }
        match evidence.received_encoding {
            codec::ReceivedEncodingUpdate::Unchanged => {}
            codec::ReceivedEncodingUpdate::Reset => *s.received_encoding.lock().unwrap() = None,
            codec::ReceivedEncodingUpdate::Decoded(encoding, received) => {
                *s.received_encoding.lock().unwrap() = Some((encoding, received));
            }
        }
        let received = evidence.upgraded_signal_packets + evidence.standby_received_packets;
        if received != 0 {
            s.received.fetch_add(received, Ordering::Relaxed);
            s.received_signal
                .fetch_add(evidence.upgraded_signal_packets + evidence.standby_received_signal_packets, Ordering::Relaxed);
        }
        if evidence.standby_late_packets != 0 {
            s.late.fetch_add(evidence.standby_late_packets, Ordering::Relaxed);
        }
        s.audio_evidence.record_decode(s.start, evidence);
        let lost = opus.take_lost_packets();
        if lost != 0 {
            s.lost.fetch_add(lost, Ordering::Relaxed);
        }
        if opus.feedback_due(now) {
            let loss = {
                // A route reset cannot invalidate the published repair between
                // checking its epoch and granting the decoder margin.
                let _publication = s.playback_publication.lock().unwrap();
                opus.feedback_for_route(now, s.playout.recovery_epoch())
            };
            let sample = opus.quality_sample(now);
            let report_quality = self.quality.sample(sample, opus.quality_pending());
            if report_quality {
                if let Some((rate, observed)) = self.quality.value.zip(opus.quality_observed_at()) {
                    s.audio_evidence.rx_quality.record(
                        observed.saturating_duration_since(s.start).as_millis() as u64,
                        u32::from(rate),
                    );
                } else {
                    s.audio_evidence.rx_quality.clear();
                }
                let report = quality::pack_report(s.elapsed_micros() / 1000, self.quality.value);
                s.local_quality_report.store(report, Ordering::Relaxed);
            }
            if loss.is_some() || report_quality {
                let loss = loss.unwrap_or(quality::UNAVAILABLE).to_le_bytes();
                let error = self.quality.encoded(report_quality).to_le_bytes();
                let payload = [loss[0], loss[1], error[0], error[1]];
                s.send_feedback(peer.addr, binding, payload);
            }
        }
        opus.active()
    }

    fn challenge_joiner(&mut self, s: &Shared, peer: Peer) {
        if self.established_retry.as_ref().is_some_and(|retry| {
            retry.proof.peer == peer
                && self.peer == Some(peer)
                && retry.generation == self.returns.generation
                && retry.timely(return_probe::control_now())
                && retry.challenges < 4
                && retry.replies < 4
        }) {
            self.established_retry
                .as_mut()
                .unwrap()
                .send(s, Kind::Challenge);
            return;
        }
        self.established_retry = None;
        let pending_matches = self.pending.as_ref().is_some_and(|p| {
            p.peer == peer
                && return_probe::control_now()
                    .checked_duration_since(p.issued)
                    .is_some_and(|age| age < CHALLENGE_TIMEOUT)
        });
        if !pending_matches {
            let Ok(challenge) = random_bytes() else {
                return;
            };
            self.pending = Some(Pending {
                peer,
                challenge,
                issued: return_probe::control_now(),
            });
        }
        let pending = self.pending.as_ref().unwrap();
        let mut body = [0; 32];
        body[..16].copy_from_slice(&peer.epoch);
        body[16..].copy_from_slice(&pending.challenge);
        s.send_link_control(peer.addr, Kind::Challenge, &body);
    }

    fn confirm_joiner(&mut self, s: &Shared, peer: Peer, frame: Frame<'_>) {
        if self.established_retry.as_ref().is_some_and(|retry| {
            retry.proof.peer == peer
                && self.peer == Some(peer)
                && retry.proof.challenge == frame.payload
                && retry.generation == self.returns.generation
                && retry.timely(return_probe::control_now())
        }) {
            self.established_retry
                .as_mut()
                .unwrap()
                .send(s, Kind::Established);
            return;
        }
        if self.pending.as_ref().is_some_and(|p| {
            p.peer == peer
                && return_probe::control_now()
                    .checked_duration_since(p.issued)
                    .is_some_and(|age| age < CHALLENGE_TIMEOUT)
                && p.challenge == frame.payload
        }) {
            let proof = self.pending.take().unwrap();
            let challenge = proof.challenge;
            let recovering = self.returns.receive_only
                || self
                    .returns
                    .episode
                    .is_some_and(|episode| episode.continuing);
            self.connect(s, peer, frame.nonce_sequence, || {
                send_established(s, peer, challenge, recovering)
            });
            #[cfg(any(target_os = "linux", target_os = "android"))]
            if self.peer == Some(peer) && self.first_counter == frame.nonce_sequence {
                self.established_retry = Some(EstablishedRetry {
                    proof,
                    generation: self.returns.generation,
                    challenge_at: None,
                    established_at: None,
                    challenges: 0,
                    replies: 0,
                });
            }
        }
    }

    fn handle(&mut self, s: &Shared, addr: SocketAddr, frame: Frame<'_>) {
        self.handle_with_ingress(s, addr, frame, EvidenceTime::capture());
    }

    fn handle_with_ingress(&mut self, s: &Shared, addr: SocketAddr, frame: Frame<'_>, feedback_ingress: impl Into<EvidenceTime>) {
        let feedback_ingress = feedback_ingress.into();
        self.handle_received(s, addr, frame, feedback_ingress, #[cfg(test)] None);
    }

    // Model feedback age, timing-receipt time and Pong RTT in the in-process
    // relay. Authenticated ingress and production timing validation stay in place.
    #[cfg(test)]
    fn handle_at(&mut self, s: &Shared, addr: SocketAddr, frame: Frame<'_>, at: Instant) {
        let supported = matches!(frame.kind, Kind::AudioFeedback | Kind::Pong | Kind::Ping
            | Kind::Lc3Audio | Kind::Lc3Repeat | Kind::AfterSilence | Kind::AfterSilenceRepeat);
        #[cfg(feature = "audio-latency")]
        let supported = supported || matches!(frame.kind, Kind::TaggedLc3 | Kind::TaggedLc3Repeat);
        assert!(supported);
        self.handle_received(s, addr, frame, EvidenceTime::model(at), Some(at));
    }

    fn handle_received(
        &mut self, s: &Shared, addr: SocketAddr, frame: Frame<'_>, feedback_ingress: EvidenceTime,
        #[cfg(test)] received_at: Option<Instant>,
    ) {
        let peer = Peer {
            addr,
            epoch: frame.epoch,
        };

        if frame.kind == Kind::Goodbye {
            // An explicit close still counts after our liveness timer expires.
            if s.last_confirmed_peer() == Some(peer)
                && frame.nonce_sequence > self.first_counter
                && self.replay.accept(frame.nonce_sequence)
            {
                let ages = s.transition_at(&self.activity, Instant::now());
                s.remote_disconnected.store(true, Ordering::Release);
                s.retire_capture_provenance();
                s.stopped.store(true, Ordering::Release);
                s.set_peer_with_ages(None, ages);
            }
            return;
        }

        #[cfg(test)]
        let handled_at = received_at.map(EvidenceTime::model).unwrap_or_else(return_probe::now);
        #[cfg(not(test))]
        let handled_at = if self.returns.receive_only || self.returns.episode.is_some() {
            return_probe::now()
        } else {
            EvidenceTime { active: Instant::now(), ..feedback_ingress }
        };
        if self.returns.receive_only || self.returns.poll_before_drain(handled_at) {
            self.return_tick(s, handled_at);
        }
        if let Some(bound) = self.peer {
            if bound != peer {
                return;
            }
            if frame.nonce_sequence <= self.first_counter
                || !self.replay.accept(frame.nonce_sequence)
            {
                return;
            }
            self.latest_bound_counter = self.latest_bound_counter.max(frame.nonce_sequence);
            // Renewed Hello and unverified Confirm traffic cannot extend an old link.
            if !matches!(
                frame.kind,
                Kind::Hello | Kind::Challenge | Kind::Confirm | Kind::Established
            ) {
                let accepted_at = if self.returns.receive_only {
                    #[cfg(test)]
                    let accepted = received_at.map(EvidenceTime::model).unwrap_or_else(return_probe::now);
                    #[cfg(not(test))]
                    let accepted = return_probe::now();
                    if !s.retained_playback_live_at(accepted) {
                        self.return_tick(s, accepted);
                        return;
                    }
                    accepted
                } else if let Some(episode) = self.returns.episode {
                    #[cfg(test)]
                    let accepted=received_at.map(EvidenceTime::model).unwrap_or_else(return_probe::now);
                    #[cfg(not(test))]
                    let accepted=return_probe::now();
                    if !episode.has_recovered() && episode.expired(accepted) {
                        self.return_tick(s,accepted);
                        return;
                    }
                    accepted
                } else { handled_at };
                if self.returns.receive_only {
                    if s.retained_playback_live_at(accepted_at)
                        && self.returns.last.is_some_and(|last| {
                            feedback_ingress.active > last.active && feedback_ingress.age > last.age
                        })
                        && feedback_ingress.age.and_then(|at| accepted_at.deadline_since(at))
                            .is_some_and(|age| age < LINK_TIMEOUT)
                        && accepted_at.active.checked_duration_since(feedback_ingress.active)
                            .is_some_and(|age| age < LINK_TIMEOUT)
                    {
                        self.returns.last = Some(feedback_ingress);
                        s.playback_owner.refresh(feedback_ingress, s.start);
                    }
                } else if self.returns.ordinary(feedback_ingress, accepted_at) {
                    self.last_seen = self.returns.last.unwrap().active;
                }
                self.activity.handled(frame.kind, handled_at.active);
            }
            match frame.kind {
                Kind::SilenceSpan => {
                    for bytes in frame.payload.chunks_exact(silence_run::SPAN_BYTES) {
                        if let Some(span) = silence_run::SilenceSpan::read(bytes) {
                            self.receive_silence(s, span, handled_at.active);
                        }
                    }
                }
                Kind::AfterSilence | Kind::AfterSilenceRepeat => {
                    if let Some(next) = silence_run::FollowingAudio::read(frame.payload) {
                        if frame.kind == Kind::AfterSilenceRepeat && codec::is_opus_record(next.audio) {
                            return;
                        }
                        if let Some(span) = next.span {
                            self.receive_silence(s, span, handled_at.active);
                        }
                        self.receive_lc3(
                            s,
                            next.audio,
                            next.tag,
                            frame.kind == Kind::AfterSilenceRepeat,
                            feedback_ingress,
                            #[cfg(test)] received_at,
                        );
                    }
                }
                Kind::Lc3Audio | Kind::Lc3Repeat => {
                    self.receive_lc3(s, frame.payload, None, frame.kind == Kind::Lc3Repeat, feedback_ingress, #[cfg(test)] received_at);
                }
                #[cfg(feature = "audio-latency")]
                Kind::TaggedLc3 | Kind::TaggedLc3Repeat => {
                    let (mark, audio) = frame.payload.split_at(latency::TAG_BYTES);
                    self.receive_lc3(
                        s,
                        audio,
                        latency::AudioTag::decode(mark),
                        frame.kind == Kind::TaggedLc3Repeat,
                        feedback_ingress,
                        #[cfg(test)] received_at,
                    );
                }
                #[cfg(feature = "audio-latency")]
                Kind::ClockPing => {
                    s.send(addr, Kind::ClockPong, &s.clock_reply(frame.payload));
                }
                #[cfg(feature = "audio-latency")]
                Kind::ClockPong => s.record_clock_reply(frame.payload),
                // Audio datagrams can arrive out of order. Feedback describes the
                // current link, so an older report must not outlive a newer one.
                Kind::AudioFeedback if frame.nonce_sequence > self.feedback_counter => {
                    self.feedback_counter = frame.nonce_sequence;
                    let metrics: [u8; feedback_wire::METRIC_BYTES] =
                        frame.payload[..feedback_wire::METRIC_BYTES].try_into().unwrap();
                    Self::record_feedback_received(s, &metrics, feedback_ingress);
                    #[cfg(feature = "audio-latency")]
                    if feedback_wire::valid_metrics(metrics) {
                        let binding = s.audio_evidence.link_generation.load(Ordering::Acquire);
                        let now = s.timing_now();
                        #[cfg(test)]
                        let now = received_at.map_or(now, |at| {
                            at.saturating_duration_since(s.start)
                                .as_nanos()
                                .min(u128::from(u64::MAX)) as u64
                        });
                        let timing = feedback_wire::Timing::decode(frame.payload);
                        s.latency.record_feedback_timing(binding, timing, now);
                    }
                }
                Kind::Ping => {
                    let (stamp, suffix) = frame.payload.split_at(8);
                    let capabilities = u64::from_le_bytes(stamp.try_into().unwrap());
                    if capabilities & PING_CODEC_PROFILES != 0 && s.preferences.advertise_profiles(frame.epoch, handled_at.active) {
                        s.wake_sender();
                    }
                    if capabilities & PING_OPUS_DECODER != 0 {
                        let generation = s.audio_evidence.link_generation.load(Ordering::Acquire);
                        s.peer_opus_generation.store(generation, Ordering::Release);
                    }
                    let generation = s.audio_evidence.link_generation.load(Ordering::Acquire);
                    let repeat_capable = capabilities & (PING_OPUS_DECODER | PING_OPUS_REPEAT)
                        == (PING_OPUS_DECODER | PING_OPUS_REPEAT);
                    s.peer_opus_repeat_generation.store(if repeat_capable { generation } else { 0 }, Ordering::Release);
                    #[cfg(feature = "audio-latency")]
                    let mut timed_reply = [0; 32];
                    #[cfg(feature = "audio-latency")]
                    let stamp = if frame.payload.len() == silence_run::TIMED_PING_SPAN_BYTES {
                        let clock = &suffix[silence_run::SPAN_BYTES..];
                        timed_reply[..8].copy_from_slice(stamp);
                        timed_reply[8..].copy_from_slice(&s.clock_reply(clock));
                        &timed_reply
                    } else {
                        stamp
                    };
                    s.send_link_control(addr, Kind::Pong, stamp);
                    if let Some(span) = suffix
                        .get(..silence_run::SPAN_BYTES)
                        .and_then(silence_run::SilenceSpan::read)
                    {
                        let now = handled_at.active;
                        self.activity.handled(Kind::SilenceSpan, now);
                        self.receive_silence(s, span, now);
                    }
                }
                Kind::Pong => {
                    let received_us = s.elapsed_micros();
                    #[cfg(test)]
                    let received_us = received_at.map_or(received_us, |at| at.saturating_duration_since(s.start).as_micros() as u64);
                    #[cfg(feature = "audio-latency")]
                    if frame.payload.len() == 32 {
                        s.record_clock_reply(&frame.payload[8..]);
                    }
                    let sent_at = u64::from_le_bytes(frame.payload[..8].try_into().unwrap())
                        & !PING_CAPABILITIES;
                    if let Some(rtt) = received_us
                        .checked_sub(sent_at)
                        .filter(|t| *t < 3_000_000)
                    {
                        let generation = s.audio_evidence.link_generation.load(Ordering::Acquire);
                        s.rtt_evidence.pong_with_echo(generation,sent_at,feedback_ingress,rtt,rtt_evidence::Echo::observed(frame.payload,sent_at));
                        if self.returns.episode.is_none() && !self.returns.receive_only {
                            s.rtt_micros.store(rtt + 1, Ordering::Relaxed);
                            s.rtt_observed_ms
                                .store(1 + received_us / 1000, Ordering::Release);
                            let sent = s.start + Duration::from_micros(sent_at);
                            let observed = sent + Duration::from_micros(rtt);
                            let peer_error = evidence_time::peer_report(feedback_ingress.age, s.peer_quality_report.load(Ordering::Relaxed));
                            if s.media.observe_link(sent, observed, peer_error) {
                                s.wake_sender();
                            }
                        }
                    }
                }
                Kind::Hello if matches!(s.mode, Mode::Host) => {
                    // A one-way outage can leave us bound while the joiner has expired its
                    // binding. Its fresh Hello needs a new challenge, not an old confirmation.
                    self.challenge_joiner(s, peer);
                }
                Kind::Confirm if matches!(s.mode, Mode::Host) => {
                    self.confirm_joiner(s, peer, frame);
                }
                Kind::Challenge | Kind::Established
                    if self.returns.receive_only || self.returns.episode.is_some_and(|episode| episode.continuing) =>
                {
                    self.join_handshake(s, peer, frame);
                }
                Kind::MediaSnapshot
                | Kind::Artwork
                | Kind::ArtworkReceipt
                | Kind::ArtworkCapability
                | Kind::MediaItemState
                | Kind::MediaItemSnapshot
                | Kind::MediaItemCapability
                | Kind::MediaStateCapability
                | Kind::MediaSnapshotState
                | Kind::MediaSnapshotArtist
                | Kind::MediaSnapshotReceipt
                | Kind::MediaCommand
                | Kind::MediaAck
                    if s.media.receive(frame.kind,frame.payload) =>
                {
                    s.wake_sender()
                }
                Kind::AudioPreferences | Kind::AudioPreferencesAck
                    if s.preferences.receive(
                        frame.epoch,
                        frame.kind,
                        frame.payload,
                        handled_at.active,
                    ) =>
                {
                    s.wake_sender()
                }
                Kind::AudioRouteRequest | Kind::AudioRouteAck
                    if s.routes.receive(frame.epoch, frame.kind, frame.payload, handled_at.active) =>
                {
                    s.wake_sender()
                }
                _ => {}
            }
            if self.returns.receive_only || self.returns.poll_before_drain(handled_at) {
                self.return_tick(s, handled_at);
            }
            return;
        }

        match (s.mode, frame.kind) {
            (Mode::Host, Kind::Hello) => {
                self.challenge_joiner(s, peer);
                self.observe_pending_recovery(s, peer, frame.nonce_sequence);
            }
            (Mode::Host, Kind::Confirm) => self.confirm_joiner(s, peer, frame),
            (Mode::Host, Kind::Ping) => self.observe_returning_pings(s, peer, frame.nonce_sequence),
            (Mode::Join(_), Kind::Challenge | Kind::Established) => self.join_handshake(s, peer, frame),
            _ => {}
        }
    }

    fn join_handshake(&mut self, s: &Shared, peer: Peer, frame: Frame<'_>) {
        if !matches!(s.mode, Mode::Join(expected) if expected == peer.addr)
            || frame.payload[..16] != s.wire.epoch
            || s.stopped.load(Ordering::Acquire)
        {
            return;
        }
        match frame.kind {
            Kind::Challenge => {
                let challenge = frame.payload[16..].try_into().unwrap();
                if !self
                    .pending
                    .as_ref()
                    .is_some_and(|pending| pending.peer == peer && pending.challenge == challenge)
                {
                    self.pending = Some(Pending {
                        peer,
                        challenge,
                        issued: return_probe::control_now(),
                    });
                }
                s.send_link_control(peer.addr, Kind::Confirm, &challenge);
                self.observe_pending_recovery(s, peer, frame.nonce_sequence);
            }
            Kind::Established
                if self.pending.as_ref().is_some_and(|pending| {
                    pending.peer == peer
                        && return_probe::control_now()
                            .checked_duration_since(pending.issued)
                            .is_some_and(|age| age < CHALLENGE_TIMEOUT)
                        && pending.challenge == frame.payload[16..]
                }) =>
            {
                self.pending = None;
                self.connect(s, peer, frame.nonce_sequence, || {});
            }
            _ => {}
        }
    }
}

fn send_established(s: &Shared, peer: Peer, challenge: [u8; 16], recovering: bool) {
    let mut body = [0; 32];
    body[..16].copy_from_slice(&peer.epoch);
    body[16..].copy_from_slice(&challenge);
    if recovering {
        s.try_send_audio_repeat_guarded(peer.addr, Kind::Established, &body, Some(&|| {
            !s.stopped.load(Ordering::Acquire)
        }));
    } else {
        s.send(peer.addr, Kind::Established, &body);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReceiveWait {
    Repoll,
    Read(Duration),
    Until(Instant),
}

fn decode_read_wait(wake: Option<Instant>, scheduled: Instant, now: Instant) -> ReceiveWait {
    let Some(cutoff) = wake else {
        return ReceiveWait::Read(IDLE_RECEIVE_WAIT);
    };
    // An already-due action had its turn. Read once before another bounded
    // decode pass; a stale wake must not cause an immediate polling loop.
    if cutoff <= scheduled {
        return ReceiveWait::Read(ACTIVE_RECEIVE_WAIT);
    }
    if cutoff <= now {
        return ReceiveWait::Repoll;
    }
    ReceiveWait::Until(cutoff.min(now + ACTIVE_RECEIVE_WAIT))
}

#[test]
fn protection_read_wait_ends_at_the_original_cutoff() {
    let start = Instant::now();
    let cutoff = start + ACTIVE_RECEIVE_WAIT;
    let last_tick = Duration::from_micros(250);
    assert_eq!(
        decode_read_wait(Some(cutoff), start, start),
        ReceiveWait::Until(cutoff)
    );
    assert_eq!(
        decode_read_wait(Some(cutoff), start, cutoff - last_tick),
        ReceiveWait::Until(cutoff)
    );
    assert_eq!(
        decode_read_wait(Some(cutoff), start, cutoff),
        ReceiveWait::Repoll
    );
    assert_eq!(
        decode_read_wait(Some(cutoff), start, cutoff + last_tick),
        ReceiveWait::Repoll
    );
}

fn receive(s: &Shared, decoder: codec::PrimaryDecoder) {
    let mut receiver = Receiver {
        activity: ReceiveActivity::default(),
        peer: None,
        pending: None,
        established_retry: None,
        last_seen: Instant::now(),
        replay: ReplayWindow::default(),
        first_counter: 0,
        latest_bound_counter: 0,
        returns: Default::default(),
        expired_peer: None,
        feedback_counter: 0,
        opus: codec::Playback::new(decoder, Instant::now())
            .with_protection_floor(s.preferences.policy().protection.strength()),
        quality: quality::QualitySample::default(),
    };
    // Leave headroom so a truncated oversized datagram is never accepted as a valid frame.
    let mut packet = [0; wire::MAX_WIRE_FRAME + 1];
    let mut read_timeout = IDLE_RECEIVE_WAIT;
    let mut previous_active = None;
    while !s.stopped.load(Ordering::Acquire) {
        let started = Instant::now();
        if receiver.returns.receive_only || receiver.returns.episode.is_some() {
            let now = return_probe::now();
            if receiver.returns.receive_only || receiver.returns.poll_before_drain(now) {
                receiver.return_tick(s, now);
            }
        }
        receiver.activity.step(started);
        s.audio_evidence
            .record_receive_interval(previous_active.take(), started);
        if receiver.expiry_due(started) {
            // A delayed local worker can resume with valid traffic already queued.
            // Look past a bounded prefix of ordinary duplicates before resetting it.
            receiver.check_liveness(
                s,
                started,
                |receiver| receiver.read_datagram(s, &mut packet, true),
                Instant::now,
            );
            continue;
        }
        #[cfg(unix)]
        let (active, scheduled_at) = {
            let wake = receiver.opus.ready_intake_at();
            let scheduled = ready_audio::schedule(
                &mut receiver,
                wake,
                started,
                |receiver| receiver.take_ready_datagram(s, &mut packet),
                Instant::now,
                |receiver, at| {
                    if s.stopped.load(Ordering::Acquire) || receiver.expiry_due(at) {
                        return None;
                    }
                    Some((receiver.schedule_opus(s, at), at))
                },
            );
            let Some(scheduled) = scheduled else { continue };
            scheduled
        };
        #[cfg(not(unix))]
        let (active, scheduled_at) = (receiver.schedule_opus(s, started), started);
        let wake = receiver.opus.next_wake().filter(|_| active);
        previous_active = active.then_some(started);
        let timeout = match decode_read_wait(wake, scheduled_at, Instant::now()) {
            ReceiveWait::Repoll => continue,
            ReceiveWait::Read(timeout) => timeout,
            #[cfg(any(target_os = "linux", target_os = "android"))]
            ReceiveWait::Until(cutoff) => {
                // SO_RCVTIMEO can round up to a kernel clock tick. Wait for the
                // absolute audio cutoff or a packet, then read without waiting.
                match decode_wake::wait_readable(&s.socket, cutoff) {
                    Ok(true) => {
                        receiver.take_ready_datagram(s, &mut packet);
                    }
                    Ok(false) => {}
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    Err(_) => {
                        // Clear a pending error and back off up to this cutoff.
                        let _ = s.socket.take_error();
                        thread::sleep(cutoff.saturating_duration_since(Instant::now()));
                    }
                }
                continue;
            }
            #[cfg(not(any(target_os = "linux", target_os = "android")))]
            ReceiveWait::Until(cutoff) => {
                let remaining = cutoff.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    continue;
                }
                remaining
            }
        };
        if read_timeout != timeout && s.socket.set_read_timeout(Some(timeout)).is_ok() {
            read_timeout = timeout;
        }
        if read_timeout > ACTIVE_RECEIVE_WAIT {
            previous_active = None;
        }
        receiver.read_datagram(s, &mut packet, false);
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod capture_grant_admission_tests {
    use super::*;

    fn unbound_session() -> Session {
        let mut session = Session::start(Config {
            bind: "127.0.0.1:0".parse().unwrap(),
            mode: Mode::Host,
            key: PairingKey::generate().unwrap(),
        }).unwrap();
        session.shutdown();
        assert!(session.workers.lock().unwrap().is_none());
        // Construct workerless private test state only after workers are joined
        // and exclusive custody is proven. No grant escaped this fixture setup;
        // public shutdown and its terminal metadata fence remain irreversible.
        let inner = Arc::get_mut(&mut session.inner).expect("joined workers retain no Shared owner");
        inner.capture_authority = capture_grant::Authority::new(inner.wire.epoch);
        inner.capture_binding.store(0, Ordering::Release);
        inner.stopped.store(false, Ordering::Release);
        session
    }

    fn owned_session() -> (Session, Peer) {
        let session = unbound_session();
        let peer = Peer { addr: "127.0.0.1:1".parse().unwrap(), epoch: [7; 16] };
        session.inner.set_peer(Some(peer));
        (session, peer)
    }

    #[test]
    fn activation_grant_requires_first_committed_destination() {
        let session = unbound_session();
        let premature = session.capture_grant();
        assert!(session.capture_activation_grant().is_none());
        let peer = Peer { addr: "127.0.0.1:1".parse().unwrap(), epoch: [7; 16] };
        session.inner.publish_peer(Some(peer), TransitionAges::default(), || {
            assert!(session.capture_activation_grant().is_none());
        });
        let committed = session.capture_activation_grant().unwrap();
        assert_ne!(premature, committed);
        assert_eq!(session.inner.capture_authority.status(premature), capture_grant::GrantStatus::Retired);
        assert_eq!(session.inner.capture_authority.status(committed), capture_grant::GrantStatus::Current);
    }

    #[test]
    fn activation_ended_distinguishes_wait_renewal_and_terminal_fence() {
        let session = unbound_session();
        assert!(!session.capture_activation_ended());
        assert!(session.capture_activation_grant().is_none());
        let peer = Peer { addr: "127.0.0.1:1".parse().unwrap(), epoch: [7; 16] };
        session.inner.publish_peer(Some(peer), TransitionAges::default(), || {
            assert!(!session.capture_activation_ended());
            assert!(session.capture_activation_grant().is_none());
        });
        session.revoke_capture_handoff();
        assert!(!session.capture_activation_ended());
        session.retire_capture_source();
        assert!(!session.capture_activation_ended());
        session.inner.publish_peer(Some(peer), TransitionAges::default(), || {
            assert!(!session.capture_activation_ended());
            assert!(session.capture_activation_grant().is_none());
        });
        assert!(session.capture_activation_grant().is_some());
        session.inner.retire_capture_provenance();
        assert!(!session.inner.stopped.load(Ordering::Acquire));
        assert!(session.capture_activation_ended());
        session.retire_capture_source();
        assert!(session.capture_activation_ended());
        assert!(session.capture_activation_grant().is_none());
    }

    #[test]
    fn stable_source_grant_does_not_override_paused_transport_admission() {
        let (session, _) = owned_session();
        let original = session.capture_activation_grant().unwrap();
        session.inner.connected.store(false, Ordering::Release);
        assert_eq!(session.capture_grant(), original);
        assert_eq!(session.capture_activation_grant(), Some(original));
        let proof = session.begin_capture_with_grant(&CaptureProducer::new(), original).finish(120);
        assert_eq!(session.push_capture_with_provenance(&[123; 120 * CHANNELS], &proof), 0);
        assert_eq!(session.inner.capture.len(), 0);
    }

    #[test]
    fn different_selected_peer_cannot_adopt_an_inflight_acquisition() {
        for replace_epoch in [false, true] {
            let (session, peer) = owned_session();
            let original = session.capture_activation_grant().unwrap();
            let binding = session.inner.capture_binding.load(Ordering::Acquire);
            let acquired = session.begin_capture_with_grant(&CaptureProducer::new(), original);
            let replacement = if replace_epoch {
                Peer { epoch: [8; 16], ..peer }
            } else {
                Peer { addr: "127.0.0.1:2".parse().unwrap(), ..peer }
            };
            session.inner.set_peer(Some(replacement));
            let current = session.capture_activation_grant().unwrap();
            assert_ne!(current, original);
            let completed = acquired.finish(120);
            assert!(completed.contains_grant(original));
            assert!(!completed.contains_grant(current));
            assert!(completed.from_binding(binding));
            assert!(!completed.grants_current(&session.inner.capture_authority));
            assert_eq!(session.inner.capture_authority.status(current), capture_grant::GrantStatus::Current);
        }
    }

    #[test]
    fn real_unknown_timing_backlog_and_grant_survive_same_peer_renewal() {
        let (session, peer) = owned_session();
        let producer = CaptureProducer::new();
        let grant = session.capture_grant();
        assert_eq!(session.capture_activation_grant(), Some(grant));
        assert_eq!(session.inner.capture_authority.status(grant), capture_grant::GrantStatus::Current);
        let provenance = session.begin_capture_with_grant(&producer, grant).finish(480);
        let source = std::array::from_fn::<_, { 480 * CHANNELS }, _>(|n| (n % 97) as i16 - 48);
        assert_eq!(session.push_capture_with_provenance(&source, &provenance), source.len());
        let binding = session.inner.audio_evidence.link_generation.load(Ordering::Acquire);
        session.inner.set_peer(Some(peer));
        let renewed = session.inner.audio_evidence.link_generation.load(Ordering::Acquire);
        assert_ne!(renewed, binding);
        assert_eq!(session.capture_grant(), grant);
        assert_eq!(session.capture_activation_grant(), Some(grant));
        assert_eq!(session.inner.capture.len(), source.len());
        let mut output = [0; 480 * CHANNELS];
        let mut ranges = Vec::new();
        let read = session.inner.capture.pop_with_provenance(&mut output, &mut ranges, 0);
        assert_eq!(read, source.len());
        assert_eq!(output, source);
        let mut captured = 0;
        for range in ranges {
            match range {
                capture_queue::CaptureRange::Captured { scalars, provenance: Some(proof) } => {
                    assert_eq!(proof.frames(), scalars.len() / CHANNELS);
                    assert!(proof.contains_grant(grant));
                    assert!(proof.from_binding(binding));
                    assert!(!proof.from_binding(renewed));
                    captured += scalars.len();
                }
                _ => panic!("ordinary captured input lost its acquisition coverage"),
            }
        }
        assert_eq!(captured, source.len());
    }

    #[test]
    fn acquisition_before_source_revoke_never_adopts_the_reenabled_grant() {
        let (session, _) = owned_session();
        let producer = CaptureProducer::new();
        let original = session.capture_grant();
        let in_flight = session.begin_capture_with_grant(&producer, original);
        session.revoke_capture_handoff();
        assert!(session.capture_activation_grant().is_none());
        let revoked = session.capture_grant();
        assert_eq!(session.inner.capture_authority.status(original), capture_grant::GrantStatus::Retired);
        assert_eq!(session.inner.capture_authority.status(revoked), capture_grant::GrantStatus::Retired);
        // Models the original blocked read completing during platform quiescence.
        let source = [321; 120 * CHANNELS];
        let late = in_flight.finish(120);
        assert_eq!(session.push_capture_with_provenance(&source, &late), 0);
        session.retire_capture_source();
        let replacement = session.capture_grant();
        assert_ne!(replacement, original);
        assert_eq!(session.inner.capture_authority.status(original), capture_grant::GrantStatus::Retired);
        assert_eq!(session.inner.capture_authority.status(revoked), capture_grant::GrantStatus::Retired);
        assert_eq!(session.inner.capture_authority.status(replacement), capture_grant::GrantStatus::Current);
        assert_eq!(session.capture_activation_grant(), Some(replacement));
        let new_producer = CaptureProducer::new();
        let current = session.begin_capture_with_grant(&new_producer, replacement).finish(120);
        assert_eq!(session.push_capture_with_provenance(&source, &current), source.len());
        let mut output = [0; 120 * CHANNELS];
        let mut ranges = Vec::new();
        let read = session.inner.capture.pop_with_provenance(&mut output, &mut ranges, 0);
        assert_eq!(read, source.len());
        assert_eq!(output, source);
    }

    #[test]
    fn acquisition_during_peer_announcement_has_no_committed_binding() {
        let (session, peer) = owned_session();
        let producer = CaptureProducer::new();
        let original = session.capture_grant();
        let before = session.inner.audio_evidence.link_generation.load(Ordering::Acquire);
        let mut observed = None;
        session.inner.publish_peer(Some(peer), TransitionAges::default(), || {
            let generation = session.inner.audio_evidence.link_generation.load(Ordering::Acquire);
            assert_ne!(generation, before);
            assert_eq!(session.inner.capture_binding.load(Ordering::Acquire), CAPTURE_BINDING_TRANSITION);
            assert!(session.capture_activation_grant().is_none());
            let proof = session.begin_capture_with_grant(&producer, original).finish(1);
            assert!(proof.contains_grant(original));
            assert!(!proof.from_binding(before));
            assert!(!proof.from_binding(generation));
            observed = Some(generation);
        });
        let generation = observed.unwrap();
        assert_eq!(session.capture_grant(), original);
        assert_eq!(session.capture_activation_grant(), Some(original));
        let after = session.begin_capture_with_grant(&producer, original).finish(1);
        assert!(after.from_binding(generation));
    }

    #[test]
    fn expired_capture_read_cannot_reuse_the_preceding_units_provenance() {
        let (session, _) = owned_session();
        let producer = CaptureProducer::new();
        let proof = session.begin_capture(&producer).finish(480);
        assert_eq!(session.push_capture_with_provenance(&[123; 480 * CHANNELS], &proof), 480 * CHANNELS);
        let shared = &session.inner;
        let source = shared.capture_source.load(Ordering::Acquire);
        let generation = shared.audio_evidence.link_generation.load(Ordering::Acquire);
        let mut pcm = [0; 480 * CHANNELS];
        assert!(matches!(shared.next_capture_unit_after(
            &mut pcm, source, generation, false, None, Instant::now,
        ), CapturePacket::Ready));
        assert!(!shared.capture_reader.lock().unwrap().provenance().is_empty());
        assert!(matches!(shared.next_capture_unit_after(
            &mut pcm, source.wrapping_add(1), generation, false, None, Instant::now,
        ), CapturePacket::Expired));
        assert!(shared.capture_reader.lock().unwrap().provenance().is_empty());
    }

    #[test]
    fn terminal_retirement_withholds_capture_authority_before_worker_join() {
        for expired_transport in [true, false] {
            let (session, peer) = owned_session();
            let original = session.capture_grant();
            let binding = session.inner.capture_binding.load(Ordering::Acquire);
            assert_ne!(binding, 0);
            if expired_transport {
                assert_eq!(session.try_retire_expired_transport(), Some(SoftTimeoutState::Keep));
            } else {
                assert_eq!(session.try_retire_if_unbound(), Some(UnboundRetirement::Bound(peer.addr)));
            }
            assert_eq!(session.inner.capture_authority.status(original), capture_grant::GrantStatus::Current);
            // The receiver publishes an accepted Goodbye before platform code
            // retires and joins the session. Exercise that actual admission seam.
            session.inner.remote_disconnected.store(true, Ordering::Release);
            if expired_transport {
                assert_eq!(session.try_retire_expired_transport(), Some(SoftTimeoutState::RemoteDisconnected));
            } else {
                assert_eq!(session.try_retire_if_unbound(), Some(UnboundRetirement::RemoteDisconnected));
            }
            assert!(session.inner.stopped.load(Ordering::Acquire));
            assert!(session.capture_activation_grant().is_none());
            assert_eq!(session.inner.capture_authority.status(original), capture_grant::GrantStatus::Retired);
            assert_eq!(session.inner.capture_binding.load(Ordering::Acquire), CAPTURE_BINDING_TERMINATED);
            let proof = session.begin_capture_with_grant(&CaptureProducer::new(), original).finish(1);
            assert!(proof.contains_grant(original));
            assert!(!proof.from_binding(binding));
            // A later platform teardown must not publish a new live authority.
            session.retire_capture_source();
            let after_teardown = session.inner.capture_authority.grant();
            assert_eq!(session.inner.capture_authority.status(after_teardown), capture_grant::GrantStatus::Retired);
        }
    }

    #[test]
    fn terminal_fence_cannot_be_reopened_before_stopped_is_published() {
        let (session, peer) = owned_session();
        let shared = &session.inner;
        let original = session.capture_grant();
        let stale = shared.capture_authority.retire().unwrap();
        let newer = shared.capture_authority.retire().unwrap();
        shared.retire_capture_provenance();
        assert!(!shared.stopped.load(Ordering::Acquire));
        assert!(!shared.capture_authority.publish(stale));
        assert!(!shared.capture_authority.publish(newer));
        assert!(shared.capture_authority.retire().is_none());
        // Deterministically execute the competing teardown in the interval
        // between the terminal fence and its caller publishing stopped=true.
        session.retire_capture_source();
        assert_eq!(shared.capture_authority.status(original), capture_grant::GrantStatus::Retired);
        assert_eq!(shared.capture_authority.status(shared.capture_authority.grant()), capture_grant::GrantStatus::Retired);
        shared.set_peer(Some(peer));
        assert_eq!(shared.capture_binding.load(Ordering::Acquire), CAPTURE_BINDING_TERMINATED);
        let proof = session.begin_capture_with_grant(&CaptureProducer::new(), original).finish(1);
        let generation = shared.audio_evidence.link_generation.load(Ordering::Acquire);
        assert!(!proof.from_binding(generation));
        shared.stopped.store(true, Ordering::Release);
    }

    #[test]
    fn terminal_fence_during_announcement_defeats_pending_binding_commit() {
        let (session, peer) = owned_session();
        let shared = &session.inner;
        let original = session.capture_grant();
        let replacement = Peer { epoch: [8; 16], ..peer };
        shared.publish_peer(Some(replacement), TransitionAges::default(), || {
            assert_eq!(shared.capture_binding.load(Ordering::Acquire), CAPTURE_BINDING_TRANSITION);
            shared.retire_capture_provenance();
            assert!(!shared.stopped.load(Ordering::Acquire));
        });
        assert_eq!(shared.capture_binding.load(Ordering::Acquire), CAPTURE_BINDING_TERMINATED);
        assert_eq!(shared.capture_authority.status(original), capture_grant::GrantStatus::Retired);
        assert_eq!(shared.capture_authority.status(shared.capture_authority.grant()), capture_grant::GrantStatus::Retired);
        shared.stopped.store(true, Ordering::Release);
    }

    #[test]
    fn binding_exhaustion_cannot_requalify_provenance_after_generation_wrap() {
        let (session, peer) = owned_session();
        let shared = &session.inner;
        let original = session.capture_grant();
        shared.audio_evidence.link_generation.store(CAPTURE_BINDING_TERMINATED - 1, Ordering::Release);
        for expected in [CAPTURE_BINDING_TERMINATED, u64::MAX, 0, 1] {
            shared.set_peer(Some(peer));
            assert_eq!(shared.audio_evidence.link_generation.load(Ordering::Acquire), expected);
            assert_eq!(shared.capture_binding.load(Ordering::Acquire), CAPTURE_BINDING_TERMINATED);
            assert!(session.capture_activation_grant().is_none());
            assert_eq!(session.capture_grant(), original);
            assert!(!session.capture_activation_ended());
            let proof = session.begin_capture_with_grant(&CaptureProducer::new(), original).finish(1);
            assert!(proof.contains_grant(original));
            assert!(!proof.from_binding(expected));
        }
        // Metadata exhaustion must not retire the active source or suppress
        // ordinarily authorized PCM through the existing admission path.
        let proof = session.begin_capture_with_grant(&CaptureProducer::new(), original).finish(120);
        assert_eq!(session.push_capture_with_provenance(&[123; 120 * CHANNELS], &proof), 120 * CHANNELS);
    }
}

// Read the consumer cursor first: a concurrent read then only increases free
// space. The producer write cursor and reset floor are stable under publication.
fn output_capacity(playback: &SampleRing, floor: usize) -> codec::OutputCapacity {
    let (physical, route) = playback.output_depths(floor);
    codec::OutputCapacity {
        staging_advance: 0,
        writable_frames: playout::BUFFER_SAMPLES.saturating_sub(physical) / CHANNELS,
        route_frames: route.min(playout::BUFFER_SAMPLES) / CHANNELS,
        playing_route: None,
        callback_frames: 0,
        stable_callback: None,
    }
}

#[cfg(test)]
mod output_capacity_tests;
