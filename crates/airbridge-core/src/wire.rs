use std::io;
use std::sync::atomic::{AtomicU64, Ordering};

use chacha20poly1305::aead::{AeadInPlace, KeyInit};
use chacha20poly1305::{Tag, XChaCha20Poly1305, XNonce};

use crate::{random_bytes, PairingKey, PACKET_SAMPLES};

const MAGIC: [u8; 4] = *b"ABR1";
const HEADER: usize = 32;
const TAG: usize = 16;
pub(crate) const MAX_FRAME: usize = HEADER + 8 + PACKET_SAMPLES * 2 + TAG;
pub(crate) const AUDIO_BYTES: usize = 8 + PACKET_SAMPLES * 2;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub(crate) enum Kind {
    Hello = 1,
    Challenge = 2,
    Confirm = 3,
    Established = 4,
    Audio = 5,
    Ping = 6,
    Pong = 7,
}

impl Kind {
    fn decode(tag: u8, size: usize) -> Option<Self> {
        Some(match (tag, size) {
            (1, 0) => Self::Hello,
            (2, 32) => Self::Challenge,
            (3, 16) => Self::Confirm,
            (4, 32) => Self::Established,
            (5, AUDIO_BYTES) => Self::Audio,
            (6, 8) => Self::Ping,
            (7, 8) => Self::Pong,
            _ => return None,
        })
    }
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
        packet: &'a mut [u8; MAX_FRAME],
    ) -> Option<&'a [u8]> {
        Kind::decode(kind as u8, payload.len())?;
        let counter = self
            .sequence
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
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
        if !(HEADER + TAG..=MAX_FRAME).contains(&packet.len()) {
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
