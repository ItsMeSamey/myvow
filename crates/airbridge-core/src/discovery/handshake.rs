use std::io::{self, Read, Write};
use std::net::TcpStream;

use chacha20poly1305::{
    aead::{AeadInPlace, KeyInit},
    XChaCha20Poly1305, XNonce,
};
use hkdf::Hkdf;
use sha2::Sha256;
use x25519_dalek::{PublicKey, StaticSecret};
use zeroize::Zeroizing;

use crate::{random_bytes, PairingKey};

const MAGIC: &[u8; 4] = b"VOW1";
const TAG_BYTES: usize = 16;
pub(super) const NAME_BYTES: usize = 64;
const META_BYTES: usize = 4 + NAME_BYTES;
const INFO: &[u8] = b"voiceover-wifi/offer/v1";

#[derive(Clone)]
pub(super) struct Metadata {
    pub name: String,
    pub port: u16,
    pub prefer_host: bool,
}

impl Metadata {
    fn write(&self, plain: &mut [u8]) {
        plain[..2].copy_from_slice(&self.port.to_be_bytes());
        plain[2] = u8::from(self.prefer_host);
        plain[3] = self.name.len().try_into().expect("bounded device name");
        plain[4..4 + self.name.len()].copy_from_slice(self.name.as_bytes());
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
        Ok(Self {
            name: name.to_owned(),
            port,
            prefer_host: plain[2] != 0,
        })
    }
}

pub(super) enum Reply {
    Accepted,
    Declined,
    Busy,
    Expired,
}

pub(super) struct Exchange(Zeroizing<[u8; 96]>);

impl Exchange {
    pub fn outgoing(
        stream: &mut TcpStream,
        secret: &StaticSecret,
        requester: &[u8; 32],
        receiver: &[u8; 32],
        id: &[u8; 16],
        metadata: &Metadata,
    ) -> io::Result<Self> {
        let mut header = [0; 52];
        header[..4].copy_from_slice(MAGIC);
        header[4..36].copy_from_slice(requester);
        header[36..].copy_from_slice(id);
        stream.write_all(&header)?;
        let mut challenge = [0; 16];
        stream.read_exact(&mut challenge)?;
        let exchange = Self::derive(secret, receiver, requester, receiver, id, &challenge)?;
        let mut offer = [0; META_BYTES];
        metadata.write(&mut offer);
        write_box(stream, exchange.request_key(), 0, offer)?;
        Ok(exchange)
    }

    pub fn incoming(
        stream: &mut TcpStream,
        secret: &StaticSecret,
        receiver: &[u8; 32],
    ) -> io::Result<([u8; 32], [u8; 16], Metadata, Self)> {
        let mut header = [0; 52];
        stream.read_exact(&mut header)?;
        if &header[..4] != MAGIC {
            return Err(invalid("Unsupported connection offer"));
        }
        let requester: [u8; 32] = header[4..36].try_into().unwrap();
        let id: [u8; 16] = header[36..].try_into().unwrap();
        if &requester == receiver {
            return Err(invalid("Cannot connect a device to itself"));
        }
        let challenge = random_bytes()?;
        let exchange = Self::derive(secret, &requester, &requester, receiver, &id, &challenge)?;
        stream.write_all(&challenge)?;
        let offer = read_box::<META_BYTES>(stream, exchange.request_key(), 0)?;
        let metadata = Metadata::read(&offer)?;
        Ok((requester, id, metadata, exchange))
    }

    pub fn reply(
        &self,
        stream: &mut TcpStream,
        reply: Reply,
        metadata: &Metadata,
    ) -> io::Result<()> {
        let mut response = [0; META_BYTES + 1];
        response[0] = match reply {
            Reply::Declined => 0,
            Reply::Accepted => 1,
            Reply::Busy => 2,
            Reply::Expired => 3,
        };
        metadata.write(&mut response[1..]);
        write_box(stream, self.response_key(), 0, response)
    }

    pub fn read_reply(&self, stream: &mut TcpStream) -> io::Result<(Reply, Metadata)> {
        let response = read_box::<{ META_BYTES + 1 }>(stream, self.response_key(), 0)?;
        let reply = match response[0] {
            0 => Reply::Declined,
            1 => Reply::Accepted,
            2 => Reply::Busy,
            3 => Reply::Expired,
            _ => return Err(invalid("Invalid offer reply")),
        };
        Ok((reply, Metadata::read(&response[1..])?))
    }

    pub fn acknowledge(&self, stream: &mut TcpStream) -> io::Result<()> {
        write_box(stream, self.request_key(), 1, [1])
    }

    pub fn read_acknowledgment(&self, stream: &mut TcpStream) -> io::Result<()> {
        if read_box::<1>(stream, self.request_key(), 1)? != [1] {
            return Err(invalid("Invalid offer confirmation"));
        }
        Ok(())
    }

    pub fn audio_key(&self) -> PairingKey {
        PairingKey(self.0[64..96].try_into().unwrap())
    }

    fn request_key(&self) -> &[u8] {
        &self.0[..32]
    }

    fn response_key(&self) -> &[u8] {
        &self.0[32..64]
    }

    fn derive(
        secret: &StaticSecret,
        peer: &[u8; 32],
        requester: &[u8; 32],
        receiver: &[u8; 32],
        id: &[u8; 16],
        challenge: &[u8; 16],
    ) -> io::Result<Self> {
        let shared = secret.diffie_hellman(&PublicKey::from(*peer));
        if !shared.was_contributory() {
            return Err(invalid("Invalid discovery identity"));
        }
        let hkdf = Hkdf::<Sha256>::new(Some(challenge), shared.as_bytes());
        let mut keys = Zeroizing::new([0; 96]);
        hkdf.expand_multi_info(&[INFO, requester, receiver, id], keys.as_mut())
            .map_err(|_| io::Error::other("Could not derive connection keys"))?;
        Ok(Self(keys))
    }
}

fn write_box<const N: usize>(
    stream: &mut TcpStream,
    key: &[u8],
    sequence: u8,
    mut value: [u8; N],
) -> io::Result<()> {
    let cipher = XChaCha20Poly1305::new_from_slice(key).expect("fixed key length");
    let mut nonce = XNonce::default();
    nonce[0] = sequence;
    let tag = cipher
        .encrypt_in_place_detached(&nonce, MAGIC, &mut value)
        .map_err(|_| invalid("Could not encrypt connection details"))?;
    stream.write_all(&value)?;
    stream.write_all(&tag)
}

fn read_box<const N: usize>(
    stream: &mut TcpStream,
    key: &[u8],
    sequence: u8,
) -> io::Result<[u8; N]> {
    let cipher = XChaCha20Poly1305::new_from_slice(key).expect("fixed key length");
    let mut nonce = XNonce::default();
    nonce[0] = sequence;
    let mut value = [0; N];
    let mut tag = [0; TAG_BYTES];
    stream.read_exact(&mut value)?;
    stream.read_exact(&mut tag)?;
    cipher
        .decrypt_in_place_detached(&nonce, MAGIC, &mut value, (&tag).into())
        .map_err(|_| invalid("Could not authenticate connection details"))?;
    Ok(value)
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
