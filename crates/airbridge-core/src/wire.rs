use std::io;
use std::sync::atomic::{AtomicU64, Ordering};

use chacha20poly1305::aead::{AeadInPlace, KeyInit};
use chacha20poly1305::{Tag, XChaCha20Poly1305, XNonce};

#[cfg(feature = "audio-latency")]
use crate::latency::TAG_BYTES;
use crate::{audio_preferences, codec, feedback_wire, media, random_bytes, routes, silence_run, PairingKey};

const MAGIC: [u8; 4] = *b"ABR6";
const HEADER: usize = 32;
const TAG: usize = 16;
pub(super) const OVERHEAD: usize = HEADER + TAG;
#[cfg(not(feature = "audio-latency"))]
const TAG_BYTES: usize = 0;
pub(crate) const MAX_FRAME: usize =
    OVERHEAD + codec::HEADER + codec::linear::CHUNK + TAG_BYTES + silence_run::WRAP_BYTES;
pub(crate) const MAX_WIRE_FRAME: usize = if MAX_FRAME > OVERHEAD + media::MAX_MEDIA_PACKET_BYTES {
    MAX_FRAME
} else {
    OVERHEAD + media::MAX_MEDIA_PACKET_BYTES
};
const _: () = assert!(codec::HEADER + codec::MAX_PACKET >= media::MAX_SNAPSHOT_BYTES);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub(crate) enum Kind {
    Hello = 1,
    Challenge = 2,
    Confirm = 3,
    Established = 4,
    Ping = 6,
    Pong = 7,
    Goodbye = 8,
    MediaSnapshot = 9,
    MediaSnapshotArtist = 34,
    MediaSnapshotState = 35,
    MediaStateCapability = 36,
    MediaItemSnapshot = 37,
    MediaItemCapability = 38,
    MediaItemState = 39,
    StreamPage = 40,
    StreamVolume = 41,
    MediaCommand = 10,
    MediaAck = 11,
    AudioFeedback = 14,
    AudioRouteRequest = 15,
    AudioRouteAck = 16,
    #[cfg(feature = "audio-latency")]
    ClockPing = 17,
    #[cfg(feature = "audio-latency")]
    ClockPong = 18,
    AudioPreferences = 26,
    AudioPreferencesAck = 27,
    MediaSnapshotReceipt = 21,
    Lc3Audio = 22,
    #[cfg(feature = "audio-latency")]
    TaggedLc3 = 23,
    SilenceSpan = 28,
    AfterSilence = 29,
    AfterSilenceRepeat = 30,
    Artwork = 31,
    ArtworkReceipt = 32,
    ArtworkCapability = 33,
    Lc3Repeat = 24,
    #[cfg(feature = "audio-latency")]
    TaggedLc3Repeat = 25,
}

impl Kind {
    pub(crate) fn as_lc3_repeat(self) -> Option<Self> {
        match self {
            Self::Lc3Audio => Some(Self::Lc3Repeat),
            Self::AfterSilence => Some(Self::AfterSilenceRepeat),
            #[cfg(feature = "audio-latency")]
            Self::TaggedLc3 => Some(Self::TaggedLc3Repeat),
            _ => None,
        }
    }

    pub(super) fn decode(tag: u8, size: usize) -> Option<Self> {
        Some(match (tag, size) {
            (1, 0) => Self::Hello,
            (2, 32) => Self::Challenge,
            (3, 16) => Self::Confirm,
            (4, 32) => Self::Established,
            (6, 8 | silence_run::PING_SPAN_BYTES | silence_run::TIMED_PING_SPAN_BYTES) => {
                Self::Ping
            }
            (7, 8) => Self::Pong,
            #[cfg(feature = "audio-latency")]
            (7, 32) => Self::Pong,
            (8, 0) => Self::Goodbye,
            (9, length)
                if (media::SNAPSHOT_HEADER..=media::MAX_SNAPSHOT_BYTES).contains(&length) =>
            {
                Self::MediaSnapshot
            }
            (40, 10..=946) => Self::StreamPage,
            (41, 17) => Self::StreamVolume,
            (36, 0) => Self::MediaStateCapability,
            (37, length)
                if (media::SNAPSHOT_HEADER + 9..=media::MAX_MEDIA_PACKET_BYTES)
                    .contains(&length) =>
            {
                Self::MediaItemSnapshot
            }
            (38, 0 | 1) => Self::MediaItemCapability,
            (39, length) if (media::STATE_BYTES..=media::MAX_STATE_BYTES).contains(&length) => {
                Self::MediaItemState
            }
            (35, length) if (media::STATE_BYTES..=media::MAX_STATE_BYTES).contains(&length) => {
                Self::MediaSnapshotState
            }
            (34, length)
                if (media::SNAPSHOT_HEADER..=media::MAX_PLAYER_PACKET_BYTES).contains(&length) =>
            {
                Self::MediaSnapshotArtist
            }
            (10, media::COMMAND_BYTES | media::SEEK_COMMAND_BYTES) => Self::MediaCommand,
            (11, media::ACK_BYTES) => Self::MediaAck,
            (14, feedback_wire::SHORT_BYTES..=feedback_wire::SAMPLE_BYTES) => Self::AudioFeedback,
            (15, routes::MESSAGE_BYTES) => Self::AudioRouteRequest,
            (16, routes::MESSAGE_BYTES) => Self::AudioRouteAck,
            (26, audio_preferences::MESSAGE_BYTES | audio_preferences::PROFILE_MESSAGE_BYTES) => {
                Self::AudioPreferences
            }
            (27, audio_preferences::MESSAGE_BYTES | audio_preferences::PROFILE_MESSAGE_BYTES) => {
                Self::AudioPreferencesAck
            }
            #[cfg(feature = "audio-latency")]
            (17, 8) => Self::ClockPing,
            #[cfg(feature = "audio-latency")]
            (18, 24) => Self::ClockPong,
            (28, silence_run::SPAN_BYTES | silence_run::DOUBLE_SPAN_BYTES) => Self::SilenceSpan,
            (29, length) if wrapped_lc3_length(length) => Self::AfterSilence,
            (30, length) if wrapped_lc3_length(length) => Self::AfterSilenceRepeat,
            (31, length)
                if (media::artwork::HEADER..=media::MAX_SNAPSHOT_BYTES).contains(&length) =>
            {
                Self::Artwork
            }
            (32, media::artwork::RECEIPT) => Self::ArtworkReceipt,
            (33, 1) => Self::ArtworkCapability,
            (21, media::SNAPSHOT_RECEIPT_BYTES) => Self::MediaSnapshotReceipt,
            (22, length) if lc3_payload_length(length) || (codec::HEADER + 1..=codec::HEADER + codec::linear::CHUNK).contains(&length) => Self::Lc3Audio,
            (24, length) if lc3_payload_length(length) => Self::Lc3Repeat,
            #[cfg(feature = "audio-latency")]
            (23, length) if tagged_lc3_payload_length(length) || (TAG_BYTES + codec::HEADER + 1..=TAG_BYTES + codec::HEADER + codec::linear::CHUNK).contains(&length) => Self::TaggedLc3,
            #[cfg(feature = "audio-latency")]
            (25, length) if tagged_lc3_payload_length(length) => Self::TaggedLc3Repeat,
            _ => return None,
        })
    }
}

/// The item trailer augments exactly one ordinary player record.
pub(crate) fn item_snapshot(body: &[u8]) -> Option<(Kind, &[u8], u64)> {
    let (row, trailer) = body.split_at(body.len().checked_sub(9)?);
    let kind = Kind::decode(trailer[0], row.len())?;
    if !matches!(
        kind,
        Kind::MediaSnapshot | Kind::MediaSnapshotArtist | Kind::MediaSnapshotState
    ) || row.get(9).copied()? == 0
    {
        return None;
    }
    let item = u64::from_le_bytes(trailer[1..].try_into().ok()?);
    (item != 0).then_some((kind, row, item))
}

fn wrapped_lc3_length(length: usize) -> bool {
    length
        .checked_sub(silence_run::WRAP_BYTES)
        .is_some_and(|inner| {
            (codec::HEADER + 1..=codec::HEADER + codec::linear::CHUNK + TAG_BYTES).contains(&inner)
        })
}

fn lc3_payload_length(length: usize) -> bool {
    // The smallest lossless representation of a zero-input LC3 record is one byte.
    (codec::HEADER + 1..=codec::HEADER + codec::MAX_PACKET).contains(&length)
}

#[cfg(feature = "audio-latency")]
fn tagged_lc3_payload_length(length: usize) -> bool {
    length
        .checked_sub(TAG_BYTES)
        .is_some_and(lc3_payload_length)
}

pub(crate) struct Wire {
    cipher: XChaCha20Poly1305,
    role: u8,
    pub(crate) epoch: [u8; 16],
    sequence: AtomicU64,
}

pub(crate) struct Frame<'a> {
    pub(crate) epoch: [u8; 16],
    pub(crate) nonce_sequence: u64,
    pub(crate) kind: Kind,
    pub(crate) payload: &'a [u8],
}

impl Wire {
    pub(crate) fn new(key: &PairingKey, host: bool) -> io::Result<Self> {
        Ok(Self {
            cipher: XChaCha20Poly1305::new((&key.0).into()),
            role: u8::from(host),
            epoch: random_bytes()?,
            sequence: AtomicU64::new(0),
        })
    }

    pub(crate) fn seal<'a>(
        &self,
        kind: Kind,
        payload: &[u8],
        packet: &'a mut [u8],
    ) -> Option<&'a [u8]> {
        Kind::decode(kind as u8, payload.len())?;
        if kind == Kind::MediaItemSnapshot {
            item_snapshot(payload)?;
        }
        if packet.len() < OVERHEAD + payload.len() {
            return None;
        }
        // A primary numbered after a binding announcement must observe that binding
        // when the sender checks capture ownership before handoff.
        let counter = self
            .sequence
            .try_update(Ordering::AcqRel, Ordering::Relaxed, |n| n.checked_add(1))
            .ok()?;
        let (header, rest) = packet.split_at_mut(HEADER);
        header[..4].copy_from_slice(&MAGIC);
        header[4] = self.role;
        header[5] = kind as u8;
        header[6..8].fill(0);
        header[8..24].copy_from_slice(&self.epoch);
        header[24..32].copy_from_slice(&counter.to_le_bytes());
        let (body, footer) = rest.split_at_mut(payload.len());
        body.copy_from_slice(payload);
        let nonce = XNonce::from_slice(&header[8..32]);
        let tag = self
            .cipher
            .encrypt_in_place_detached(nonce, header, body)
            .ok()?;
        footer[..TAG].copy_from_slice(&tag);
        Some(&packet[..HEADER + payload.len() + TAG])
    }

    pub(crate) fn open<'a>(&self, packet: &'a mut [u8]) -> Option<Frame<'a>> {
        if !(HEADER + TAG..=MAX_WIRE_FRAME).contains(&packet.len()) {
            return None;
        }
        let body_len = packet.len() - HEADER - TAG;
        let (header, rest) = packet.split_at_mut(HEADER);
        if header[..4] != MAGIC || header[4] != 1 - self.role || header[6..8] != [0, 0] {
            return None;
        }
        let kind = Kind::decode(header[5], body_len)?;
        let nonce = XNonce::from_slice(&header[8..32]);
        let (body, footer) = rest.split_at_mut(body_len);
        self.cipher
            .decrypt_in_place_detached(nonce, header, body, Tag::from_slice(footer))
            .ok()?;
        if kind == Kind::MediaItemSnapshot {
            item_snapshot(body)?;
        }
        Some(Frame {
            epoch: header[8..24].try_into().ok()?,
            nonce_sequence: u64::from_le_bytes(header[24..32].try_into().ok()?),
            kind,
            payload: body,
        })
    }
}

#[derive(Default)]
pub(crate) struct ReplayWindow {
    latest: u64,
    seen: u128,
}

impl ReplayWindow {
    pub(crate) fn accept(&mut self, counter: u64) -> bool {
        if counter > self.latest {
            let distance = counter - self.latest;
            self.seen = if distance >= 128 {
                0
            } else {
                self.seen << distance
            };
            self.latest = counter;
        }
        let age = self.latest - counter;
        if age >= 128 {
            return false;
        }
        let bit = 1 << age;
        let fresh = self.seen & bit == 0;
        self.seen |= bit;
        fresh
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn feedback_requires_authentication_and_only_canonical_bodies_supply_timing() {
        use feedback_wire::{Timing, RECEIPT_BYTES, SAMPLE_BYTES, SHORT_BYTES};
        let key = PairingKey([42; 32]);
        let join = Wire::new(&key, false).unwrap();
        let host = Wire::new(&key, true).unwrap();
        let metrics = [50, 0, 70, 0];
        let mut body = [0; SAMPLE_BYTES];
        let mut packet = [0; MAX_FRAME];
        for timing in [Timing::Unavailable, Timing::Keep(4), Timing::Withdraw(4), Timing::Sample(4, [7; RECEIPT_BYTES])] {
            let payload = timing.encode(metrics, &mut body);
            let wire = join.seal(Kind::AudioFeedback, payload, &mut packet).unwrap();
            let mut received = wire.to_vec();
            let frame = host.open(&mut received).unwrap();
            assert_eq!(&frame.payload[..4], &metrics);
            assert_eq!(Timing::decode(frame.payload), Some(timing));
            if payload.len() == SAMPLE_BYTES {
                assert!(host.open(&mut wire[..OVERHEAD + SHORT_BYTES].to_vec()).is_none());
            }
        }
        for length in [4, SHORT_BYTES - 1, SAMPLE_BYTES + 1] {
            assert_eq!(Kind::decode(14, length), None);
        }
        for length in [SHORT_BYTES, SHORT_BYTES + 1, 28, 37, SAMPLE_BYTES - 1] {
            let canonical = Timing::Sample(4, [7; RECEIPT_BYTES]).encode(metrics, &mut body);
            let payload = &canonical[..length];
            let wire = join.seal(Kind::AudioFeedback, payload, &mut packet).unwrap();
            let mut received = wire.to_vec();
            let frame = host.open(&mut received).unwrap();
            assert_eq!(&frame.payload[..4], &metrics);
            assert_eq!(Timing::decode(frame.payload), None);
        }
        assert_eq!(Kind::decode(20, 28), None);
        assert!(feedback_wire::valid_metrics(metrics));
        assert!(!feedback_wire::valid_metrics([0, 8, 70, 0]));
        assert!(!feedback_wire::valid_metrics([50, 0, 0, 8]));
    }

    #[test]
    fn previous_generation_cannot_start_a_session_with_the_same_pairing_key() {
        let key = PairingKey([42; 32]);
        let join = Wire::new(&key, false).unwrap();
        let host = Wire::new(&key, true).unwrap();
        let mut packet = [0; MAX_FRAME];
        let hello = join.seal(Kind::Hello, &[], &mut packet).unwrap();
        let mut previous_hello = hello.to_vec();
        let (header, footer) = previous_hello.split_at_mut(HEADER);
        header[..4].copy_from_slice(b"ABR5");
        let nonce = XNonce::from_slice(&header[8..32]);
        let tag = join
            .cipher
            .encrypt_in_place_detached(nonce, header, &mut [])
            .unwrap();
        footer.copy_from_slice(&tag);

        assert!(host.open(&mut previous_hello).is_none());
        assert_eq!(host.open(&mut hello.to_vec()).unwrap().kind, Kind::Hello);
    }

    #[test]
    fn preference_messages_use_the_current_revision_and_exact_small_payload() {
        assert_eq!(MAGIC, *b"ABR6");
        for kind in [Kind::AudioPreferences, Kind::AudioPreferencesAck] {
            assert_eq!(
                Kind::decode(kind as u8, audio_preferences::MESSAGE_BYTES),
                Some(kind)
            );
            assert_eq!(
                Kind::decode(kind as u8, audio_preferences::MESSAGE_BYTES - 1),
                None
            );
            assert_eq!(
                Kind::decode(kind as u8, audio_preferences::MESSAGE_BYTES + 1),
                None
            );
            assert_eq!(kind.as_lc3_repeat(), None);
        }
    }

    #[test]
    fn lc3_audio_kinds_accept_compact_units_and_ignore_retired_kinds() {
        let min = codec::HEADER + 1;

        for kind in [Kind::Lc3Audio, Kind::Lc3Repeat] {
            let max = codec::HEADER + if kind == Kind::Lc3Audio {codec::linear::CHUNK} else {codec::MAX_PACKET};
            assert_eq!(Kind::decode(kind as u8, min), Some(kind));
            assert_eq!(Kind::decode(kind as u8, max), Some(kind));
            assert_eq!(Kind::decode(kind as u8, min - 1), None);
            assert_eq!(Kind::decode(kind as u8, max + 1), None);
        }
        assert_eq!(Kind::Lc3Audio.as_lc3_repeat(), Some(Kind::Lc3Repeat));
        assert_eq!(Kind::Lc3Repeat.as_lc3_repeat(), None);
        assert_eq!(Kind::MediaSnapshot.as_lc3_repeat(), None);
        assert_eq!(Kind::decode(13, min), None);
        assert_eq!(Kind::decode(19, TAG_BYTES + min), None);
        #[cfg(feature = "audio-latency")]
        {
            for kind in [Kind::TaggedLc3, Kind::TaggedLc3Repeat] {
                let max = codec::HEADER + if kind == Kind::TaggedLc3 {codec::linear::CHUNK} else {codec::MAX_PACKET};
                assert_eq!(Kind::decode(kind as u8, TAG_BYTES + min), Some(kind));
                assert_eq!(Kind::decode(kind as u8, TAG_BYTES + max), Some(kind));
                assert_eq!(Kind::decode(kind as u8, TAG_BYTES + min - 1), None);
                assert_eq!(Kind::decode(kind as u8, TAG_BYTES + max + 1), None);
            }
            assert_eq!(Kind::TaggedLc3.as_lc3_repeat(), Some(Kind::TaggedLc3Repeat));
            assert_eq!(Kind::TaggedLc3Repeat.as_lc3_repeat(), None);
        }
        #[cfg(not(feature = "audio-latency"))]
        for code in [23, 25] {
            assert_eq!(Kind::decode(code, min), None);
        }
    }
}
