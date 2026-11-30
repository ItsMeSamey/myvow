use std::io;

use chacha20poly1305::{
    aead::{AeadInPlace, KeyInit},
    XChaCha20Poly1305, XNonce,
};
use hkdf::Hkdf;
use sha2::Sha256;
use x25519_dalek::{PublicKey, StaticSecret};
use zeroize::Zeroizing;

use super::{DeviceKind, OfferMode};
use crate::PairingKey;

const MAGIC: &[u8; 4] = b"VOH3";
const TAG_BYTES: usize = 16;
pub(super) const NAME_BYTES: usize = 64;
const META_BYTES: usize = 6 + NAME_BYTES;
const INFO: &[u8] = b"voiceover-wifi/udp-offer/v2";
const RECOVERY_INFO: &[u8] = b"voiceover-wifi/udp-reconnect/v2";

#[derive(Clone)]
pub(super) struct Metadata {
    pub name: String,
    pub port: u16,
    pub prefer_host: bool,
    pub kind: DeviceKind,
    pub persistent_identity: bool,
}

impl Metadata {
    fn write(&self, plain: &mut [u8]) {
        plain[..2].copy_from_slice(&self.port.to_be_bytes());
        plain[2] = u8::from(self.prefer_host);
        plain[3] = self.name.len().try_into().expect("bounded device name");
        plain[4..4 + self.name.len()].copy_from_slice(self.name.as_bytes());
        plain[META_BYTES - 1] = self.kind as u8;
        plain[META_BYTES - 2] = u8::from(self.persistent_identity);
    }

    fn read(plain: &[u8]) -> io::Result<Self> {
        let port = u16::from_be_bytes([plain[0], plain[1]]);
        let name_len = usize::from(plain[3]);
        if port == 0 || plain[2] > 1 || name_len == 0 || name_len > NAME_BYTES {
            return Err(invalid("Invalid connection details"));
        }
        let name = std::str::from_utf8(&plain[4..4 + name_len])
            .map_err(|_| invalid("Invalid device name"))?;
        if name.chars().any(char::is_control) {
            return Err(invalid("Invalid device name"));
        }
        let kind = DeviceKind::from_wire(plain[META_BYTES - 1]);
        if kind as u8 != plain[META_BYTES - 1] || plain[META_BYTES - 2] > 1 {
            return Err(invalid("Invalid device metadata"));
        }
        Ok(Self {
            name: name.to_owned(),
            port,
            prefer_host: plain[2] != 0,
            kind,
            persistent_identity: plain[META_BYTES - 2] == 1,
        })
    }
}

#[derive(Clone, Copy)]
pub(super) enum Reply {
    Accepted,
    Declined,
    Busy,
    Expired,
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    Punch = 1,
    Start,
    Challenge,
    Offer,
    Waiting,
    Decision,
    Ack,
    Confirm,
    Cancel,
}

const HEADER_BYTES: usize = 21;
pub(super) const MAX_PACKET: usize = HEADER_BYTES + META_BYTES + 1 + TAG_BYTES;
pub(super) type OfferId = [u8; 16];

pub(super) struct Packet {
    pub kind: Kind,
    pub id: OfferId,
    pub payload: Vec<u8>,
}

impl Packet {
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        if !bytes.starts_with(MAGIC) || bytes.len() < HEADER_BYTES || bytes.len() > MAX_PACKET {
            return None;
        }
        let kind = match bytes[4] {
            1 => Kind::Punch,
            2 => Kind::Start,
            3 => Kind::Challenge,
            4 => Kind::Offer,
            5 => Kind::Waiting,
            6 => Kind::Decision,
            7 => Kind::Ack,
            8 => Kind::Confirm,
            9 => Kind::Cancel,
            _ => return None,
        };
        Some(Self {
            kind,
            id: bytes[5..HEADER_BYTES].try_into().ok()?,
            payload: bytes[HEADER_BYTES..].to_vec(),
        })
    }

    pub fn encode(kind: Kind, id: OfferId, payload: &[u8]) -> Vec<u8> {
        let mut datagram = Vec::with_capacity(HEADER_BYTES + payload.len());
        datagram.extend_from_slice(MAGIC);
        datagram.push(kind as u8);
        datagram.extend_from_slice(&id);
        datagram.extend_from_slice(payload);
        datagram
    }

    pub fn start(id: OfferId, requester: &[u8; 32], mode: OfferMode) -> Vec<u8> {
        let mut payload = [0; 33];
        payload[..32].copy_from_slice(requester);
        payload[32] = u8::from(mode == OfferMode::Recovery);
        Self::encode(Kind::Start, id, &payload)
    }

    pub fn requester(&self) -> Option<([u8; 32], OfferMode)> {
        let requester = self.payload.get(..32)?.try_into().ok()?;
        let mode = match self.payload.get(32..)? {
            [0] => OfferMode::Manual,
            [1] => OfferMode::Recovery,
            _ => return None,
        };
        Some((requester, mode))
    }
}

pub(super) struct Exchange {
    keys: Zeroizing<[u8; 96]>,
    id: OfferId,
}

impl Exchange {
    pub fn new(
        secret: &StaticSecret,
        peer: &[u8; 32],
        requester: &[u8; 32],
        receiver: &[u8; 32],
        id: OfferId,
        challenge: &[u8; 16],
        mode: OfferMode,
    ) -> io::Result<Self> {
        let shared = secret.diffie_hellman(&PublicKey::from(*peer));
        if !shared.was_contributory() {
            return Err(invalid("Invalid discovery identity"));
        }
        let hkdf = Hkdf::<Sha256>::new(Some(challenge), shared.as_bytes());
        let mut keys = Zeroizing::new([0; 96]);
        let info = match mode {
            OfferMode::Manual => INFO,
            OfferMode::Recovery => RECOVERY_INFO,
        };
        hkdf.expand_multi_info(&[info, requester, receiver, &id], keys.as_mut())
            .map_err(|_| io::Error::other("Could not derive connection keys"))?;
        Ok(Self { keys, id })
    }

    pub fn offer(&self, metadata: &Metadata) -> Vec<u8> {
        let mut bytes = [0; META_BYTES];
        metadata.write(&mut bytes);
        self.seal(Kind::Offer, bytes)
    }

    pub fn open_offer(&self, packet: &Packet) -> io::Result<Metadata> {
        Metadata::read(&self.open::<META_BYTES>(Kind::Offer, packet)?)
    }

    pub fn reply(&self, reply: Reply, metadata: &Metadata) -> Vec<u8> {
        let mut bytes = [0; META_BYTES + 1];
        bytes[0] = match reply {
            Reply::Declined => 0,
            Reply::Accepted => 1,
            Reply::Busy => 2,
            Reply::Expired => 3,
        };
        metadata.write(&mut bytes[1..]);
        self.seal(Kind::Decision, bytes)
    }

    pub fn open_reply(&self, packet: &Packet) -> io::Result<(Reply, Metadata)> {
        let bytes = self.open::<{ META_BYTES + 1 }>(Kind::Decision, packet)?;
        let reply = match bytes[0] {
            0 => Reply::Declined,
            1 => Reply::Accepted,
            2 => Reply::Busy,
            3 => Reply::Expired,
            _ => return Err(invalid("Invalid offer reply")),
        };
        Ok((reply, Metadata::read(&bytes[1..])?))
    }

    pub fn marker(&self, kind: Kind) -> Vec<u8> {
        self.seal(kind, [])
    }

    pub fn has_marker(&self, kind: Kind, packet: &Packet) -> bool {
        self.open::<0>(kind, packet).is_ok()
    }

    pub fn audio_key(&self) -> PairingKey {
        PairingKey(self.keys[64..96].try_into().unwrap())
    }

    fn material(&self, kind: Kind) -> (&[u8], XNonce, [u8; HEADER_BYTES]) {
        let key = match kind {
            Kind::Offer | Kind::Ack | Kind::Cancel => &self.keys[..32],
            Kind::Waiting | Kind::Decision | Kind::Confirm => &self.keys[32..64],
            _ => unreachable!("unauthenticated offer header"),
        };
        let mut nonce = XNonce::default();
        nonce[0] = kind as u8;
        let mut header = [0; HEADER_BYTES];
        header[..4].copy_from_slice(MAGIC);
        header[4] = kind as u8;
        header[5..].copy_from_slice(&self.id);
        (key, nonce, header)
    }

    fn seal<const N: usize>(&self, kind: Kind, mut value: [u8; N]) -> Vec<u8> {
        let (key, nonce, header) = self.material(kind);
        let cipher = XChaCha20Poly1305::new_from_slice(key).expect("fixed key length");
        let tag = cipher
            .encrypt_in_place_detached(&nonce, &header, &mut value)
            .expect("fixed offer frame");
        let mut packet = Vec::with_capacity(HEADER_BYTES + N + TAG_BYTES);
        packet.extend_from_slice(&header);
        packet.extend_from_slice(&value);
        packet.extend_from_slice(&tag);
        packet
    }

    fn open<const N: usize>(&self, kind: Kind, packet: &Packet) -> io::Result<[u8; N]> {
        if packet.kind != kind || packet.id != self.id || packet.payload.len() != N + TAG_BYTES {
            return Err(invalid("Invalid offer frame"));
        }
        let (key, nonce, header) = self.material(kind);
        let cipher = XChaCha20Poly1305::new_from_slice(key).expect("fixed key length");
        let (body, tag) = packet.payload.split_at(N);
        let mut value: [u8; N] = body.try_into().unwrap();
        cipher
            .decrypt_in_place_detached(&nonce, &header, &mut value, tag.into())
            .map_err(|_| invalid("Could not authenticate connection details"))?;
        Ok(value)
    }
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn previous_offer_generation_is_rejected() {
        let id = [42; 16];
        let mut packet = Packet::encode(Kind::Start, id, &[]);
        let current = Packet::decode(&packet).unwrap();
        assert_eq!(current.kind, Kind::Start);
        assert_eq!(current.id, id);

        packet[..4].copy_from_slice(b"VOH2");
        assert!(Packet::decode(&packet).is_none());
    }

    #[test]
    fn obsolete_offer_headers_are_rejected() {
        let mut header = [0; HEADER_BYTES];
        header[4] = Kind::Punch as u8;
        header[..4].copy_from_slice(MAGIC);
        assert!(Packet::decode(&header).is_some());
        for magic in [b"VOW1", b"VOW2", b"VOW3", b"VOW4", b"VOH1"] {
            header[..4].copy_from_slice(magic);
            assert!(Packet::decode(&header).is_none());
        }
    }

    #[test]
    fn authenticated_retries_cannot_change_phase_or_cross_challenges() {
        let requester_secret = StaticSecret::from([42; 32]);
        let receiver_secret = StaticSecret::from([43; 32]);
        let requester = PublicKey::from(&requester_secret).to_bytes();
        let receiver = PublicKey::from(&receiver_secret).to_bytes();
        let challenge = [41; 16];
        let id = [40; 16];
        let client = Exchange::new(
            &requester_secret,
            &receiver,
            &requester,
            &receiver,
            id,
            &challenge,
            OfferMode::Manual,
        )
        .unwrap();
        let server = Exchange::new(
            &receiver_secret,
            &requester,
            &requester,
            &receiver,
            id,
            &challenge,
            OfferMode::Manual,
        )
        .unwrap();
        let new_attempt = Exchange::new(
            &receiver_secret,
            &requester,
            &requester,
            &receiver,
            id,
            &[39; 16],
            OfferMode::Manual,
        )
        .unwrap();
        let ack = client.marker(Kind::Ack);
        assert_eq!(ack, client.marker(Kind::Ack));
        let mut ack = Packet::decode(&ack).unwrap();
        assert!(server.has_marker(Kind::Ack, &ack));
        assert!(!new_attempt.has_marker(Kind::Ack, &ack));
        ack.kind = Kind::Cancel;
        assert!(!server.has_marker(Kind::Cancel, &ack));
        ack.kind = Kind::Ack;
        ack.payload[0] ^= 1;
        assert!(!server.has_marker(Kind::Ack, &ack));
    }

    #[test]
    fn explicit_metadata_preserves_full_names_and_rejects_unknown_tags() {
        let mut bytes = [0; META_BYTES];
        let metadata = Metadata {
            name: "V".repeat(NAME_BYTES),
            port: 49760,
            prefer_host: true,
            kind: DeviceKind::Laptop,
            persistent_identity: true,
        };
        metadata.write(&mut bytes);
        let decoded = Metadata::read(&bytes).unwrap();
        assert_eq!(decoded.kind, DeviceKind::Laptop);
        assert_eq!(decoded.name, metadata.name);
        assert!(decoded.persistent_identity);
        bytes[META_BYTES - 1] = 255;
        assert!(Metadata::read(&bytes).is_err());
        bytes[META_BYTES - 1] = DeviceKind::Laptop as u8;
        bytes[META_BYTES - 2] = 2;
        assert!(Metadata::read(&bytes).is_err());
    }
}
