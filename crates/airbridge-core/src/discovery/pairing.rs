use std::collections::VecDeque;
use std::fs::{DirBuilder, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::Path;
use std::sync::Mutex;

use rustix::fs::{open, openat, renameat, unlinkat, AtFlags, Mode, OFlags};
use rustix::process::geteuid;
use sha2::{Digest, Sha256};
use x25519_dalek::{PublicKey, StaticSecret};
use zeroize::Zeroizing;

use super::{hex, Device, DeviceKind, NAME_BYTES};
use crate::random_bytes;

const STATE: &str = "pairing";
const LOCK: &str = "lock";
const HEADER_V2: &[u8; 8] = b"VOWPAIR\x02";
const KEY_BYTES: usize = 32;
const CHECKSUM_BYTES: usize = 32;
const MAX_PEERS: usize = 128;
const MAX_BYTES: usize =
    HEADER_V2.len() + KEY_BYTES + (KEY_BYTES + 2 + NAME_BYTES) * MAX_PEERS + CHECKSUM_BYTES;

pub(super) struct PairingStore {
    directory: File,
    identity: [u8; KEY_BYTES],
    devices: Mutex<Vec<Device>>,
}

struct SavedPeer {
    key: [u8; KEY_BYTES],
    name: String,
    kind: DeviceKind,
}

struct State {
    secret: StaticSecret,
    peers: VecDeque<SavedPeer>,
}

impl State {
    fn devices(&self) -> Vec<Device> {
        let mut devices: Vec<_> = self
            .peers
            .iter()
            .map(|peer| Device {
                id: hex(&peer.key),
                name: peer.name.clone(),
                kind: peer.kind,
            })
            .collect();
        devices.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
        devices
    }
}

impl PairingStore {
    pub(super) fn open(path: &Path) -> io::Result<(StaticSecret, Self)> {
        DirBuilder::new().mode(0o700).recursive(true).create(path)?;
        let directory = File::from(open(
            path,
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::DIRECTORY | OFlags::NOFOLLOW,
            Mode::empty(),
        )?);
        let _lock = lock_store(&directory)?;
        let state = match read_state(&directory) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let state = State {
                    secret: StaticSecret::from(random_bytes::<KEY_BYTES>()?),
                    peers: VecDeque::new(),
                };
                write_state(&directory, &state)?;
                state
            }
            result => result?,
        };
        let identity = PublicKey::from(&state.secret).to_bytes();
        let devices = Mutex::new(state.devices());
        Ok((
            state.secret,
            Self {
                directory,
                identity,
                devices,
            },
        ))
    }

    pub(super) fn contains(&self, peer: &[u8; KEY_BYTES]) -> bool {
        let Ok(_lock) = lock_store(&self.directory) else {
            return false;
        };
        self.read_current()
            .is_ok_and(|state| state.peers.iter().any(|saved| &saved.key == peer))
    }

    pub(super) fn devices(&self) -> Vec<Device> {
        self.devices.lock().unwrap().clone()
    }

    pub(super) fn forget(&self, peer: [u8; KEY_BYTES]) -> io::Result<()> {
        let _lock = lock_store(&self.directory)?;
        let mut state = self.read_current()?;
        if let Some(index) = state.peers.iter().position(|saved| saved.key == peer) {
            state.peers.remove(index);
            write_state(&self.directory, &state)?;
        }
        *self.devices.lock().unwrap() = state.devices();
        Ok(())
    }

    pub(super) fn remember(
        &self,
        peer: [u8; KEY_BYTES],
        name: &str,
        kind: DeviceKind,
    ) -> io::Result<()> {
        if !valid_name(name) {
            return Err(invalid_state());
        }
        let _lock = lock_store(&self.directory)?;
        let mut state = self.read_current()?;
        let changed = match state.peers.iter_mut().find(|saved| saved.key == peer) {
            Some(saved) if saved.name == name && saved.kind == kind => false,
            Some(saved) => {
                saved.name = name.to_owned();
                saved.kind = kind;
                true
            }
            None => {
                if state.peers.len() == MAX_PEERS {
                    state.peers.pop_front();
                }
                state.peers.push_back(SavedPeer {
                    key: peer,
                    name: name.to_owned(),
                    kind,
                });
                true
            }
        };
        if changed {
            write_state(&self.directory, &state)?;
        }
        *self.devices.lock().unwrap() = state.devices();
        Ok(())
    }

    fn read_current(&self) -> io::Result<State> {
        let state = read_state(&self.directory)?;
        if PublicKey::from(&state.secret).to_bytes() != self.identity {
            return Err(invalid_state());
        }
        Ok(state)
    }
}

fn private_directory(directory: &File) -> io::Result<()> {
    let metadata = directory.metadata()?;
    if metadata.uid() != geteuid().as_raw() || metadata.mode() & 0o7777 != 0o700 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Pairing directory must be private to the current user",
        ));
    }
    Ok(())
}

fn private_file(directory: &File, name: &str, flags: OFlags) -> io::Result<File> {
    let file = File::from(openat(
        directory,
        name,
        flags | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::RUSR | Mode::WUSR,
    )?);
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.uid() != geteuid().as_raw()
        || metadata.nlink() != 1
        || metadata.mode() & 0o7777 != 0o600
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Pairing file must be private to the current user",
        ));
    }
    Ok(file)
}

fn lock_store(directory: &File) -> io::Result<File> {
    private_directory(directory)?;
    let file = private_file(directory, LOCK, OFlags::RDWR | OFlags::CREATE)?;
    file.lock()?;
    Ok(file)
}

fn read_state(directory: &File) -> io::Result<State> {
    private_directory(directory)?;
    let file = private_file(directory, STATE, OFlags::RDONLY)?;
    let mut bytes = Zeroizing::new(Vec::with_capacity(MAX_BYTES + 1));
    file.take((MAX_BYTES + 1) as u64).read_to_end(&mut bytes)?;
    if bytes.len() < CHECKSUM_BYTES || bytes.len() > MAX_BYTES {
        return Err(invalid_state());
    }
    let (payload, checksum) = bytes.split_at(bytes.len() - CHECKSUM_BYTES);
    if &Sha256::digest(payload)[..] != checksum {
        return Err(invalid_state());
    }
    let (version, payload) = payload.split_first_chunk::<8>().ok_or_else(invalid_state)?;
    if version != HEADER_V2 {
        return Err(invalid_state());
    }
    let (secret, mut entries) = payload
        .split_first_chunk::<KEY_BYTES>()
        .ok_or_else(invalid_state)?;
    if secret == &[0; KEY_BYTES] {
        return Err(invalid_state());
    }
    let secret = StaticSecret::from(*secret);
    let own = PublicKey::from(&secret).to_bytes();
    let mut peers = VecDeque::new();
    while !entries.is_empty() {
        let (peer, remaining) = read_peer(entries)?;
        if peers.len() == MAX_PEERS
            || peer.key == [0; KEY_BYTES]
            || peer.key == own
            || peers.iter().any(|saved: &SavedPeer| saved.key == peer.key)
        {
            return Err(invalid_state());
        }
        peers.push_back(peer);
        entries = remaining;
    }
    Ok(State { secret, peers })
}

fn read_peer(entries: &[u8]) -> io::Result<(SavedPeer, &[u8])> {
    let (&key, entries) = entries
        .split_first_chunk::<KEY_BYTES>()
        .ok_or_else(invalid_state)?;
    let (&[kind, name_len], entries) =
        entries.split_first_chunk::<2>().ok_or_else(invalid_state)?;
    let (name, remaining) = entries
        .split_at_checked(usize::from(name_len))
        .ok_or_else(invalid_state)?;
    let name = std::str::from_utf8(name).map_err(|_| invalid_state())?;
    let device_kind = DeviceKind::from_wire(kind);
    if device_kind as u8 != kind || !valid_name(name) {
        return Err(invalid_state());
    }
    Ok((
        SavedPeer {
            key,
            name: name.to_owned(),
            kind: device_kind,
        },
        remaining,
    ))
}

fn valid_name(name: &str) -> bool {
    name.len() <= NAME_BYTES && !name.trim().is_empty() && !name.chars().any(char::is_control)
}

fn write_state(directory: &File, state: &State) -> io::Result<()> {
    let temporary = format!(".pairing-{}.tmp", hex(&random_bytes::<16>()?));
    let mut file = private_file(
        directory,
        &temporary,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL,
    )?;
    let result = (|| {
        let mut payload = Zeroizing::new(Vec::with_capacity(MAX_BYTES));
        payload.extend_from_slice(HEADER_V2);
        payload.extend_from_slice(state.secret.as_bytes());
        for peer in &state.peers {
            payload.extend_from_slice(&peer.key);
            payload.extend_from_slice(&[peer.kind as u8, peer.name.len() as u8]);
            payload.extend_from_slice(peer.name.as_bytes());
        }
        let checksum = Sha256::digest(&*payload);
        file.write_all(&payload)?;
        file.write_all(&checksum)?;
        file.sync_all()?;
        renameat(directory, &temporary, directory, STATE)?;
        directory.sync_all()
    })();
    if result.is_err() {
        let _ = unlinkat(directory, &temporary, AtFlags::empty());
    }
    result
}

fn invalid_state() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "Invalid pairing state")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::thread;

    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn new() -> Self {
            let suffix = hex(&random_bytes::<16>().unwrap());
            Self(std::env::temp_dir().join(format!("vow-pairing-test-{suffix}")))
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn forgetting_is_durable_and_preserves_other_trust() {
        let directory = TestDirectory::new();
        let (secret, store) = PairingStore::open(&directory.0).unwrap();
        let phone = PublicKey::from(&StaticSecret::from([42; KEY_BYTES])).to_bytes();
        let desktop = PublicKey::from(&StaticSecret::from([43; KEY_BYTES])).to_bytes();
        store.remember(phone, "Phone", DeviceKind::Android).unwrap();
        store
            .remember(desktop, "Desktop", DeviceKind::Desktop)
            .unwrap();
        store.forget(phone).unwrap();
        store.forget(phone).unwrap();
        assert!(!store.contains(&phone));
        assert_eq!(store.devices().len(), 1);
        let (reopened_secret, reopened) = PairingStore::open(&directory.0).unwrap();
        assert_eq!(PublicKey::from(&secret), PublicKey::from(&reopened_secret));
        assert!(!reopened.contains(&phone));
        assert!(reopened.contains(&desktop));
    }

    #[test]
    fn pairing_store_enforces_privacy_and_rejects_malformed_state() {
        let directory = TestDirectory::new();
        let path = &directory.0;
        let (_, store) = PairingStore::open(path).unwrap();
        let peer = PublicKey::from(&StaticSecret::from([42; KEY_BYTES])).to_bytes();
        store.remember(peer, "Phone", DeviceKind::Android).unwrap();

        let file = path.join(STATE);
        assert_eq!(fs::metadata(path).unwrap().mode() & 0o777, 0o700);
        assert_eq!(fs::metadata(&file).unwrap().mode() & 0o777, 0o600);
        assert_eq!(fs::metadata(path.join(LOCK)).unwrap().mode() & 0o777, 0o600);

        for (entry, insecure, private) in [(path, 0o755, 0o700), (&file, 0o644, 0o600)] {
            fs::set_permissions(entry, fs::Permissions::from_mode(insecure)).unwrap();
            assert!(!store.contains(&peer));
            assert_eq!(
                PairingStore::open(path).err().unwrap().kind(),
                io::ErrorKind::PermissionDenied
            );
            fs::set_permissions(entry, fs::Permissions::from_mode(private)).unwrap();
        }
        assert!(store.contains(&peer));

        fs::write(&file, b"malformed state").unwrap();
        assert!(!store.contains(&peer));
        assert_eq!(
            store
                .remember(peer, "Phone", DeviceKind::Android)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(
            PairingStore::open(path).err().unwrap().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(fs::read(&file).unwrap(), b"malformed state");
    }

    #[test]
    fn independent_store_writers_preserve_both_pairings() {
        let directory = TestDirectory::new();
        let (_, first) = PairingStore::open(&directory.0).unwrap();
        let (_, second) = PairingStore::open(&directory.0).unwrap();
        assert!(first.identity == second.identity);
        let first_peer = PublicKey::from(&StaticSecret::from([42; KEY_BYTES])).to_bytes();
        let second_peer = PublicKey::from(&StaticSecret::from([43; KEY_BYTES])).to_bytes();
        thread::scope(|scope| {
            scope.spawn(|| {
                first
                    .remember(first_peer, "Desktop", DeviceKind::Desktop)
                    .unwrap()
            });
            scope.spawn(|| {
                second
                    .remember(second_peer, "Phone", DeviceKind::Android)
                    .unwrap()
            });
        });
        assert!(first.contains(&first_peer) && first.contains(&second_peer));
        assert!(second.contains(&first_peer) && second.contains(&second_peer));
    }

    #[test]
    fn obsolete_pairing_format_is_rejected_without_rewriting() {
        let directory = TestDirectory::new();
        let (secret, store) = PairingStore::open(&directory.0).unwrap();
        drop(store);
        let mut obsolete = Zeroizing::new(Vec::new());
        obsolete.extend_from_slice(b"VOWPAIR\x01");
        obsolete.extend_from_slice(secret.as_bytes());
        let checksum = Sha256::digest(&*obsolete);
        obsolete.extend_from_slice(&checksum);
        let file = directory.0.join(STATE);
        fs::write(&file, &*obsolete).unwrap();
        assert_eq!(
            PairingStore::open(&directory.0).err().unwrap().kind(),
            io::ErrorKind::InvalidData
        );
        assert!(fs::read(&file).unwrap() == *obsolete);
    }
}
