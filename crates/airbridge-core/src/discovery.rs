//! Local DNS-SD discovery and explicit connection offers. Only an accepted,
//! confirmed offer yields audio session configuration.

mod handshake;
#[cfg(unix)]
mod pairing;
mod transport;

#[cfg(not(unix))]
mod pairing {
    use super::{io, Device, DeviceKind, Path, StaticSecret};

    pub(super) struct PairingStore;

    impl PairingStore {
        pub(super) fn open(_: &Path) -> io::Result<(StaticSecret, Self)> {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "Private pairing storage is unavailable on this platform",
            ))
        }

        pub(super) fn contains(&self, _: &[u8; 32]) -> bool {
            false
        }

        pub(super) fn devices(&self) -> Vec<Device> {
            Vec::new()
        }

        pub(super) fn forget(&self, _: [u8; 32]) -> io::Result<()> {
            Ok(())
        }

        pub(super) fn remember(&self, _: [u8; 32], _: &str, _: DeviceKind) -> io::Result<()> {
            Ok(())
        }
    }
}

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use mdns_sd::{Receiver, ServiceDaemon, ServiceEvent, ServiceInfo};
use x25519_dalek::{PublicKey, StaticSecret};

use crate::{random_bytes, Config, Mode, PairingKey};
use handshake::{Exchange, Kind, Metadata, OfferId, Packet, Reply, MAX_PACKET, NAME_BYTES};
use pairing::PairingStore;

const SERVICE: &str = "_vow._udp.local.";
// This discovery generation requires VOH3 offers and ABR6 sessions.
const PROTOCOL: &str = "7";
const OFFER_TIME: Duration = Duration::from_secs(60);
const RECOVERY_ANSWER_TIME: Duration = Duration::from_secs(3);
const HANDSHAKE_TIME: Duration = Duration::from_secs(3);
const RECOVERY_HANDSHAKE_TIME: Duration = Duration::from_millis(700);
const LOOKUP_TICK: Duration = Duration::from_millis(15);
const RETRY: Duration = Duration::from_millis(100);
const KEEPALIVE: Duration = Duration::from_millis(300);
const PUNCH_INTERVAL: Duration = Duration::from_secs(2);
const MAX_CONTROL_BURST: usize = 32;
const ROUTE_CAPACITY: usize = 8;

const MAX_EVENTS: usize = 32;
const MAX_DEVICES: usize = 128;
const MAX_INCOMING_HANDSHAKES: usize = 4;

pub struct DiscoveryConfig {
    pub name: String,
    pub audio_port: u16,
    pub prefer_host: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[repr(u8)]
pub enum DeviceKind {
    #[default]
    Unknown = 0,
    Desktop = 1,
    Laptop = 2,
    Ipad = 3,
    Android = 4,
    Ios = 5,
    Pc = 6,
}

impl DeviceKind {
    const KNOWN: [Self; 6] = [
        Self::Desktop,
        Self::Laptop,
        Self::Ipad,
        Self::Android,
        Self::Ios,
        Self::Pc,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Desktop => "desktop",
            Self::Laptop => "laptop",
            Self::Ipad => "ipad",
            Self::Android => "android",
            Self::Ios => "ios",
            Self::Pc => "pc",
        }
    }

    fn from_txt(value: &str) -> Self {
        Self::KNOWN
            .into_iter()
            .find(|kind| kind.as_str() == value)
            .unwrap_or_default()
    }

    fn from_wire(value: u8) -> Self {
        Self::KNOWN
            .into_iter()
            .find(|kind| *kind as u8 == value)
            .unwrap_or_default()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Device {
    pub id: String,
    pub name: String,
    pub kind: DeviceKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Offer {
    pub id: String,
    pub device: Device,
    /// The offer authenticated a peer from this installation's pairing store.
    pub remembered: bool,
    /// A verified request to restore an existing connection intent.
    pub recovering: bool,
}

#[derive(Debug)]
pub enum Event {
    Incoming(Offer),
    Connected {
        id: String,
        device: Device,
        config: Config,
        socket: UdpSocket,
    },
    Declined {
        id: String,
        device: Device,
    },
    Expired {
        id: String,
        device: Device,
    },
    Failed {
        id: String,
        device: Device,
        message: String,
    },
}

pub struct Discovery {
    shared: Arc<Shared>,
    daemon: ServiceDaemon,
    worker: Option<JoinHandle<()>>,
}

#[derive(Clone, PartialEq, Eq)]
struct Peer {
    instance: String,
    device: Device,
    public: [u8; 32],
    addresses: Vec<SocketAddr>,
    supports_recovery: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OfferMode {
    Manual,
    Recovery,
}

impl OfferMode {
    fn answer_time(self) -> Duration {
        match self {
            Self::Manual => OFFER_TIME,
            Self::Recovery => RECOVERY_ANSWER_TIME,
        }
    }
}

struct Pending {
    id: String,
    peer: Device,
    mode: OfferMode,
    outgoing: bool,
    answer: Option<mpsc::SyncSender<Reply>>,
    committed: bool,
}

type ExchangeAddress = (OfferId, SocketAddr);

#[derive(Default)]
struct Routing {
    active: HashMap<ExchangeAddress, mpsc::SyncSender<Packet>>,
    completed: VecDeque<(ExchangeAddress, Confirmation)>,
}

struct Confirmation {
    ack: Vec<u8>,
    confirmation: Vec<u8>,
    until: Instant,
}

struct Route<'a> {
    shared: &'a Shared,
    key: ExchangeAddress,
    rx: mpsc::Receiver<Packet>,
}

impl Drop for Route<'_> {
    fn drop(&mut self) {
        self.shared.routing.lock().unwrap().active.remove(&self.key);
    }
}

struct Shared {
    listening: AtomicBool,
    control: UdpSocket,
    routing: Mutex<Routing>,
    receiving: AtomicUsize,
    audio_port: AtomicU16,
    prefer_host: bool,
    device: Device,
    public: [u8; 32],
    secret: StaticSecret,
    pairing: Option<PairingStore>,
    peers: Mutex<HashMap<String, Peer>>,
    next_browse: Mutex<Option<Receiver<ServiceEvent>>>,
    pending: Mutex<Option<Pending>>,
    events: Mutex<VecDeque<Event>>,
    changes: DiscoveryChanges,
}

// Offer workers publish while holding the pending-offer lock. Deliver from the existing
// discovery worker after those writes, so user code never runs under our locks.
#[derive(Default)]
struct DiscoveryChanges {
    listener: OnceLock<Box<dyn Fn() + Send + Sync>>,
    dirty: AtomicBool,
}

impl DiscoveryChanges {
    fn mark(&self) {
        self.dirty.store(true, Ordering::Release);
    }

    fn deliver(&self) {
        if let Some(listener) = self.listener.get() {
            // Delivery has exactly one consumer, but a producer can mark it during the callback.
            if self.dirty.load(Ordering::Acquire) {
                self.dirty.swap(false, Ordering::AcqRel);
                listener();
            }
        }
    }
}

impl Discovery {
    pub fn start(config: DiscoveryConfig) -> io::Result<Self> {
        Self::start_with_kind(config, DeviceKind::Unknown)
    }

    pub fn start_with_kind(config: DiscoveryConfig, kind: DeviceKind) -> io::Result<Self> {
        Self::start_with_kind_on(config, kind, 0)
    }

    /// Start discovery with a preferred UDP control port.
    ///
    /// A zero or occupied port uses an available ephemeral port. Discovery
    /// advertises the actual bound port in either case.
    pub fn start_with_kind_on(
        config: DiscoveryConfig,
        kind: DeviceKind,
        preferred_control_port: u16,
    ) -> io::Result<Self> {
        check_port(config.audio_port)?;
        let secret = StaticSecret::from(random_bytes::<32>()?);
        Self::start_with_identity(config, kind, preferred_control_port, secret, None)
    }

    /// Reuse this installation's identity and remember mutually supported pairings.
    ///
    /// The storage directory must be dedicated to VOW and private to the current user.
    pub fn start_remembering(
        config: DiscoveryConfig,
        kind: DeviceKind,
        preferred_control_port: u16,
        storage_dir: &Path,
    ) -> io::Result<Self> {
        check_port(config.audio_port)?;
        let (secret, pairing) = PairingStore::open(storage_dir)?;
        Self::start_with_identity(config, kind, preferred_control_port, secret, Some(pairing))
    }

    fn start_with_identity(
        config: DiscoveryConfig,
        kind: DeviceKind,
        preferred_control_port: u16,
        secret: StaticSecret,
        pairing: Option<PairingStore>,
    ) -> io::Result<Self> {
        let public = PublicKey::from(&secret).to_bytes();
        let id = hex(&public);
        let name = clean_name(&config.name);
        let listener = match UdpSocket::bind((Ipv4Addr::UNSPECIFIED, preferred_control_port)) {
            Err(error)
                if preferred_control_port != 0 && error.kind() == io::ErrorKind::AddrInUse =>
            {
                UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?
            }
            result => result?,
        };
        listener.set_nonblocking(true)?;
        let control_port = listener.local_addr()?.port();
        let daemon = ServiceDaemon::new().map_err(io::Error::other)?;
        let setup = (|| {
            let instance = format!("vow-{}", &id[..20]);
            let hostname = format!("{instance}.local.");
            let properties = [
                ("protocol", PROTOCOL),
                ("id", id.as_str()),
                ("name", name.as_str()),
                ("kind", kind.as_str()),
                ("recover", if pairing.is_some() { "1" } else { "0" }),
            ];
            let info = ServiceInfo::new(
                SERVICE,
                &instance,
                &hostname,
                "",
                control_port,
                &properties[..],
            )
            .map_err(io::Error::other)?
            .enable_addr_auto();
            let events = daemon.browse(SERVICE).map_err(io::Error::other)?;
            daemon.register(info).map_err(io::Error::other)?;
            Ok::<_, io::Error>(events)
        })();
        let receiver = match setup {
            Ok(receiver) => receiver,
            Err(error) => {
                let _ = daemon.shutdown();
                return Err(error);
            }
        };
        let shared = Arc::new(Shared {
            listening: AtomicBool::new(true),
            control: listener,
            routing: Mutex::new(Routing::default()),
            receiving: AtomicUsize::new(0),
            audio_port: AtomicU16::new(config.audio_port),
            prefer_host: config.prefer_host,
            device: Device { id, name, kind },
            public,
            secret,
            pairing,
            peers: Mutex::new(HashMap::new()),
            next_browse: Mutex::new(None),
            pending: Mutex::new(None),
            events: Mutex::new(VecDeque::new()),
            changes: DiscoveryChanges::default(),
        });
        let worker_shared = Arc::clone(&shared);
        let worker = thread::Builder::new()
            .name("vow-discovery".to_owned())
            .spawn(move || {
                let mut receiver = receiver;
                let mut next_punch = Instant::now();
                while worker_shared.listening.load(Ordering::Acquire) {
                    if let Ok(event) = receiver.recv_timeout(LOOKUP_TICK) {
                        worker_shared.handle_service(event);
                    } else if receiver.is_disconnected() && receiver.is_empty() {
                        let next_browse = worker_shared.next_browse.lock().unwrap().take();
                        if let Some(next_browse) = next_browse {
                            receiver = next_browse;
                        } else {
                            thread::sleep(LOOKUP_TICK);
                        }
                    }
                    worker_shared.receive_datagrams();
                    worker_shared.changes.deliver();
                    if Instant::now() >= next_punch {
                        worker_shared.punch_discovered();
                        next_punch = Instant::now() + PUNCH_INTERVAL;
                    }
                }
            });
        match worker {
            Ok(worker) => Ok(Self {
                shared,
                daemon,
                worker: Some(worker),
            }),
            Err(error) => {
                let _ = daemon.shutdown();
                Err(error)
            }
        }
    }

    /// Wake a consumer when new events or a changed peer list can be read. Register once
    /// per discovery instance. The callback runs on the discovery worker and must only post work.
    pub fn set_change_listener(
        &self,
        listener: impl Fn() + Send + Sync + 'static,
    ) -> io::Result<()> {
        self.shared
            .changes
            .listener
            .set(Box::new(listener))
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "Discovery listener already set",
                )
            })
    }

    /// Schedule a fresh browse on the current discovery service.
    pub fn refresh(&self) -> io::Result<()> {
        let mut next_browse = self.shared.next_browse.lock().unwrap();
        if next_browse.is_none() {
            // Browsing the same type replaces its subscription. The worker drains the old
            // receiver before switching so queued removal events still reach the peer list.
            *next_browse = Some(self.daemon.browse(SERVICE).map_err(io::Error::other)?);
        }
        Ok(())
    }

    pub fn devices(&self) -> Vec<Device> {
        snapshot_devices(&self.shared.peers, None).expect("unconditional snapshot")
    }

    /// Return a sorted snapshot only when the visible peer list differs from `previous`.
    /// Compare and collect under the same lock, including ordering and exact device fields.
    /// The ordinary empty/event-only polling path does not allocate a peer snapshot.
    pub fn devices_if_changed(&self, previous: &[Device]) -> Option<Vec<Device>> {
        snapshot_devices(&self.shared.peers, Some(previous))
    }

    /// Return remembered peers, including devices outside mDNS range.
    pub fn known_devices(&self) -> Vec<Device> {
        self.shared
            .pairing
            .as_ref()
            .map_or_else(Vec::new, PairingStore::devices)
    }

    /// Remove this peer's saved trust without disconnecting an established session.
    pub fn forget(&self, device_id: &str) -> io::Result<()> {
        let public = decode_public(device_id).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "Invalid device identity")
        })?;
        let Some(store) = &self.shared.pairing else {
            return Ok(());
        };
        let mut pending = self.shared.pending.lock().unwrap();
        store.forget(public)?;
        if pending.as_ref().is_some_and(|p| p.peer.id == device_id) {
            pending.take();
        }
        self.shared
            .events
            .lock()
            .unwrap()
            .retain(|event| match event {
                Event::Incoming(offer) => offer.device.id != device_id,
                Event::Connected { device, .. }
                | Event::Declined { device, .. }
                | Event::Expired { device, .. }
                | Event::Failed { device, .. } => device.id != device_id,
            });
        Ok(())
    }

    pub fn local_id(&self) -> &str {
        &self.shared.device.id
    }

    /// Query the pairing store even when the device is out of mDNS range.
    pub fn is_remembered(&self, device_id: &str) -> bool {
        decode_public(device_id).is_some_and(|key| self.shared.is_remembered(&key))
    }

    pub fn set_audio_port(&self, port: u16) -> io::Result<()> {
        check_port(port)?;
        self.shared.audio_port.store(port, Ordering::Release);
        Ok(())
    }

    pub fn offer(&self, device_id: &str) -> io::Result<String> {
        self.begin_offer(device_id, OfferMode::Manual)
    }

    /// Attempt recovery using the current mDNS endpoints and saved peer identity.
    /// The receiver must still confirm that its connection intent is active.
    pub fn reconnect(&self, device_id: &str) -> io::Result<String> {
        if !self.is_remembered(device_id) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Pair with the device before reconnecting",
            ));
        }
        self.begin_offer(device_id, OfferMode::Recovery)
    }

    fn begin_offer(&self, device_id: &str, mode: OfferMode) -> io::Result<String> {
        let peer = self
            .shared
            .peers
            .lock()
            .unwrap()
            .get(device_id)
            .cloned()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "Device is no longer nearby"))?;
        if mode == OfferMode::Recovery && !peer.supports_recovery {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "This device does not advertise automatic recovery",
            ));
        }
        let id_bytes = random_bytes::<16>()?;
        let id = hex(&id_bytes);
        self.shared.reserve(Pending {
            id: id.clone(),
            peer: peer.device.clone(),
            mode,
            outgoing: true,
            answer: None,
            committed: false,
        })?;
        let shared = Arc::clone(&self.shared);
        let worker_id = id.clone();
        if let Err(error) = thread::Builder::new()
            .name("vow-offer".to_owned())
            .spawn(move || {
                let outcome = shared.send_offer(&worker_id, &id_bytes, &peer, mode);
                shared.finish(&worker_id, peer.device, outcome);
            })
        {
            let _ = self.cancel(&id);
            return Err(error);
        }
        Ok(id)
    }

    pub fn accept(&self, offer_id: &str) -> io::Result<()> {
        self.shared.answer(offer_id, Reply::Accepted)
    }

    pub fn decline(&self, offer_id: &str) -> io::Result<()> {
        self.shared.answer(offer_id, Reply::Declined)
    }

    /// Ask the requester to retry after a temporary local operation.
    pub fn busy(&self, offer_id: &str) -> io::Result<()> {
        self.shared.answer(offer_id, Reply::Busy)
    }

    pub fn cancel(&self, offer_id: &str) -> io::Result<()> {
        let mut pending = self.shared.pending.lock().unwrap();
        let current = pending
            .as_ref()
            .filter(|p| p.id == offer_id)
            .ok_or_else(inactive_offer)?;
        if current.committed {
            return Err(io::Error::new(
                io::ErrorKind::ResourceBusy,
                "The offer was already accepted",
            ));
        }
        pending.take();
        Ok(())
    }

    pub fn poll(&self) -> Vec<Event> {
        self.shared.events.lock().unwrap().drain(..).collect()
    }
}

fn device_order(a: &Device, b: &Device) -> std::cmp::Ordering {
    a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id))
}

fn snapshot_devices(peers: &Mutex<HashMap<String, Peer>>, previous: Option<&[Device]>) -> Option<Vec<Device>> {
    let peers = peers.lock().unwrap();
    if previous.is_some_and(|previous| {
        previous.len() == peers.len()
            && previous.windows(2).all(|pair| device_order(&pair[0], &pair[1]).is_lt())
            && previous.iter().all(|row| peers.get(&row.id).is_some_and(|peer| peer.device == *row))
    }) {
        return None;
    }
    let mut devices: Vec<_> = peers.values().map(|peer| peer.device.clone()).collect();
    drop(peers);
    devices.sort_by(device_order);
    Some(devices)
}

impl Drop for Discovery {
    fn drop(&mut self) {
        self.shared.listening.store(false, Ordering::Release);
        self.shared.pending.lock().unwrap().take();
        let shutdown = self.daemon.shutdown();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        if self.shared.pairing.is_some() {
            // A restarted listener advertises the same identity. Allow the old
            // daemon to send its goodbye before the new listener advertises.
            if let Ok(shutdown) = shutdown {
                let _ = shutdown.recv_timeout(Duration::from_millis(250));
            }
        }
    }
}

enum Outcome {
    Connected {
        config: Config,
        socket: UdpSocket,
        persistent_peer: Option<([u8; 32], Metadata)>,
    },
    Declined,
    Expired,
}

impl Shared {
    fn control_target(&self, address: &SocketAddr, interfaces: &[if_addrs::Ifv4Addr]) -> bool {
        on_link(address, interfaces)
            && !self.control.local_addr().is_ok_and(|local| {
                local.port() == address.port()
                    && interfaces
                        .iter()
                        .any(|interface| IpAddr::from(interface.ip) == address.ip())
            })
    }

    fn is_remembered(&self, peer: &[u8; 32]) -> bool {
        self.pairing
            .as_ref()
            .is_some_and(|store| store.contains(peer))
    }

    fn metadata(&self, port: u16) -> Metadata {
        Metadata {
            name: self.device.name.clone(),
            port,
            prefer_host: self.prefer_host,
            kind: self.device.kind,
            persistent_identity: self.pairing.is_some(),
        }
    }

    fn preferred_port(&self) -> u16 {
        self.audio_port.load(Ordering::Acquire)
    }

    fn reserve_audio(&self) -> io::Result<(UdpSocket, SocketAddr)> {
        let mut port = self.preferred_port();
        loop {
            match UdpSocket::bind((Ipv4Addr::UNSPECIFIED, port)) {
                Ok(socket) => {
                    let bind = socket.local_addr()?;
                    return Ok((socket, bind));
                }
                Err(error) if error.kind() == io::ErrorKind::AddrInUse && port != 0 => {
                    port = port.checked_add(1).unwrap_or(0);
                }
                Err(error) => return Err(error),
            }
        }
    }

    fn handle_service(&self, event: ServiceEvent) {
        match event {
            ServiceEvent::ServiceResolved(info) => {
                if info.get_property_val_str("protocol") != Some(PROTOCOL) {
                    return;
                }
                let Some(id) = info.get_property_val_str("id") else {
                    return;
                };
                let Some(public) = decode_public(id) else {
                    return;
                };
                if public == self.public || info.get_port() == 0 {
                    return;
                }
                let interfaces = local_interfaces();
                let mut addresses: Vec<_> = info
                    .get_addresses_v4()
                    .into_iter()
                    .filter(|ip| !ip.is_unspecified() && !ip.is_multicast() && !ip.is_broadcast())
                    .map(|address| SocketAddr::new(address.into(), info.get_port()))
                    .filter(|addr| self.control_target(addr, &interfaces))
                    .collect();
                addresses.sort_unstable();
                addresses.truncate(8);
                if addresses.is_empty() {
                    return;
                }
                let mut peers = self.peers.lock().unwrap();
                if peers.len() < MAX_DEVICES || peers.contains_key(id) {
                    let changed = peers.get(id).is_none_or(|peer| peer.addresses != addresses);
                    if changed {
                        let punch = Packet::encode(Kind::Punch, [0; 16], &[]);
                        for &address in &addresses {
                            let _ = self.control.send_to(&punch, address);
                        }
                    }
                    let resolved = Peer {
                        instance: info.get_fullname().to_owned(),
                        device: Device {
                            id: id.to_owned(),
                            name: clean_name(info.get_property_val_str("name").unwrap_or("")),
                            kind: DeviceKind::from_txt(
                                info.get_property_val_str("kind").unwrap_or_default(),
                            ),
                        },
                        public,
                        addresses,
                        supports_recovery: info.get_property_val_str("recover") == Some("1"),
                    };
                    if peers.get(id) != Some(&resolved) {
                        peers.insert(id.to_owned(), resolved);
                        self.changes.mark();
                    }
                }
            }
            ServiceEvent::ServiceRemoved(_, instance) => {
                let mut peers = self.peers.lock().unwrap();
                let before = peers.len();
                peers.retain(|_, peer| peer.instance != instance);
                if before != peers.len() {
                    self.changes.mark();
                }
            }
            _ => {}
        }
    }

    fn reserve(&self, offer: Pending) -> io::Result<()> {
        self.reserve_locked(&mut self.pending.lock().unwrap(), offer)
    }

    fn reserve_locked(&self, pending: &mut Option<Pending>, offer: Pending) -> io::Result<()> {
        if !self.listening.load(Ordering::Acquire) {
            return Err(inactive_offer());
        }
        if let Some(current) = pending.as_ref() {
            // For crossed recovery attempts, the smaller identity remains requester.
            // Manual or already accepted requests are never replaced.
            if current.committed
                || current.mode != OfferMode::Recovery
                || offer.mode != OfferMode::Recovery
                || !current.outgoing
                || offer.outgoing
                || current.peer.id != offer.peer.id
                || self.device.id < offer.peer.id
            {
                return Err(io::Error::new(
                    io::ErrorKind::ResourceBusy,
                    "Resolve the current connection offer first",
                ));
            }
        }
        if let Some(displaced) = pending.replace(offer) {
            self.event(Event::Failed {
                id: displaced.id,
                device: displaced.peer,
                message: "Connection recovery moved to the peer's request".to_owned(),
            });
        }
        Ok(())
    }

    fn answer(&self, id: &str, answer: Reply) -> io::Result<()> {
        let mut pending = self.pending.lock().unwrap();
        let current = pending
            .as_mut()
            .filter(|p| p.id == id)
            .ok_or_else(inactive_offer)?;
        let sender = current.answer.take().ok_or_else(inactive_offer)?;
        let committed = matches!(answer, Reply::Accepted);
        sender.try_send(answer).map_err(|_| inactive_offer())?;
        current.committed = committed;
        Ok(())
    }

    fn commit(&self, id: &str) -> io::Result<()> {
        let mut pending = self.pending.lock().unwrap();
        let current = pending
            .as_mut()
            .filter(|p| p.id == id)
            .ok_or_else(inactive_offer)?;
        current.committed = true;
        Ok(())
    }

    fn event(&self, event: Event) {
        let mut events = self.events.lock().unwrap();
        if events.len() == MAX_EVENTS {
            events.pop_front();
        }
        events.push_back(event);
        self.changes.mark();
    }

    fn finish(&self, id: &str, device: Device, outcome: io::Result<Outcome>) {
        let mut pending = self.pending.lock().unwrap();
        if !pending.as_ref().is_some_and(|p| p.id == id) {
            return;
        }
        *pending = None;
        let id = id.to_owned();
        let event = match outcome {
            Ok(Outcome::Connected {
                config,
                socket,
                persistent_peer,
            }) => {
                if let (Some(store), Some((peer, metadata))) = (&self.pairing, persistent_peer) {
                    // An approved link can proceed if storage fails. An unsaved peer
                    // will need approval on a later request.
                    let _ = store.remember(peer, &clean_name(&metadata.name), metadata.kind);
                }
                Event::Connected {
                    id,
                    device,
                    config,
                    socket,
                }
            }
            Ok(Outcome::Declined) => Event::Declined { id, device },
            Ok(Outcome::Expired) => Event::Expired { id, device },
            Err(error) => Event::Failed {
                id,
                device,
                message: error.to_string(),
            },
        };
        self.event(event);
    }
}

fn local_interfaces() -> Vec<if_addrs::Ifv4Addr> {
    if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|interface| match interface.addr {
            if_addrs::IfAddr::V4(address) => Some(address),
            _ => None,
        })
        .collect()
}

fn on_link(address: &SocketAddr, interfaces: &[if_addrs::Ifv4Addr]) -> bool {
    let IpAddr::V4(ip) = address.ip() else {
        return false;
    };
    if address.port() == 0 || ip.is_unspecified() || ip.is_multicast() || ip.is_broadcast() {
        return false;
    }
    interfaces.iter().any(|interface| {
        let host = u32::from(interface.ip);
        let mask = u32::from(interface.netmask);
        let peer = u32::from(ip);
        let subnet = host & mask;
        mask != 0
            && peer & mask == subnet
            && (mask.count_ones() >= 31 || (peer != subnet && peer != (subnet | !mask)))
    })
}

fn audio_config(
    bind: SocketAddr,
    local: &Metadata,
    remote: &Metadata,
    address: IpAddr,
    outgoing: bool,
    key: PairingKey,
) -> Config {
    let host = if local.prefer_host == remote.prefer_host {
        !outgoing
    } else {
        local.prefer_host
    };
    let mode = if host {
        Mode::Host
    } else {
        Mode::Join(SocketAddr::new(address, remote.port))
    };
    Config { bind, mode, key }
}

fn clean_name(name: &str) -> String {
    let mut clean = String::new();
    for c in name.trim().chars().filter(|c| !c.is_control()) {
        if clean.len() + c.len_utf8() > NAME_BYTES {
            break;
        }
        clean.push(c);
    }
    if clean.trim().is_empty() {
        "VoiceOver Wi-Fi device".to_owned()
    } else {
        clean
    }
}

fn check_port(port: u16) -> io::Result<()> {
    if port == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Enter a listen port from 1 to 65535",
        ));
    }
    Ok(())
}

fn inactive_offer() -> io::Error {
    io::Error::new(
        io::ErrorKind::NotFound,
        "Connection offer is no longer active",
    )
}

fn hex(value: &[u8]) -> String {
    let mut text = String::with_capacity(value.len() * 2);
    for byte in value {
        use fmt::Write;
        write!(text, "{byte:02x}").unwrap();
    }
    text
}

fn decode_public(id: &str) -> Option<[u8; 32]> {
    if id.len() != 64
        || !id
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    {
        return None;
    }
    let mut key = [0; 32];
    for (index, byte) in key.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&id[index * 2..index * 2 + 2], 16).ok()?;
    }
    Some(key)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn roster_peer(id: &str, name: &str, kind: DeviceKind) -> Peer {
        Peer {
            instance: format!("{id}._vow._udp.local."),
            device: Device { id: id.to_owned(), name: name.to_owned(), kind },
            public: [0; 32],
            addresses: vec![(Ipv4Addr::LOCALHOST, 49760).into()],
            supports_recovery: true,
        }
    }

    #[test]
    fn conditional_roster_matches_owned_snapshot_for_all_visible_changes() {
        let peers = Mutex::new(HashMap::new());
        let compare = |prior: &[Device]| {
            let owned = snapshot_devices(&peers, None).unwrap();
            let expected = (owned != prior).then_some(owned);
            assert_eq!(snapshot_devices(&peers, Some(prior)), expected);
        };
        compare(&[]);
        for (id, name, kind) in [
            ("z", "same", DeviceKind::Android), ("a", "same", DeviceKind::Desktop),
            ("c", "Écran", DeviceKind::Laptop), ("d", "🦀", DeviceKind::Pc),
        ] {
            peers.lock().unwrap().insert(id.to_owned(), roster_peer(id, name, kind));
        }
        let stable = snapshot_devices(&peers, None).unwrap();
        assert_eq!(stable.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(), ["a", "z", "c", "d"]);
        compare(&[]);
        compare(&stable);
        let mut wrong = stable.clone();
        wrong.swap(0, 1);
        compare(&wrong);
        wrong = stable.clone();
        wrong[1] = wrong[0].clone();
        compare(&wrong);
        wrong = stable.clone();
        wrong[0].kind = DeviceKind::Unknown;
        compare(&wrong);
        // Transport-only change must not publish a different visible list.
        peers.lock().unwrap().get_mut("a").unwrap().addresses.push((Ipv4Addr::LOCALHOST, 49761).into());
        compare(&stable);
        peers.lock().unwrap().get_mut("a").unwrap().device.name = "renamed".into();
        compare(&stable);
        let changed = snapshot_devices(&peers, None).unwrap();
        compare(&changed);
        peers.lock().unwrap().get_mut("a").unwrap().device.kind = DeviceKind::Laptop;
        compare(&changed);
        let changed = snapshot_devices(&peers, None).unwrap();
        peers.lock().unwrap().remove("d");
        compare(&changed);
        let changed = snapshot_devices(&peers, None).unwrap();
        peers.lock().unwrap().clear();
        compare(&changed);
        compare(&[]);
    }

    #[test]
    fn steady_roster_skips_allocations_at_one_and_maximum_peers() {
        use crate::streams::tests::count_allocations;
        for count in [1, MAX_DEVICES] {
            let peers = Mutex::new((0..count).map(|n| {
                // Actual discovery IDs are 64 hexadecimal bytes; valid names can be 64 bytes.
                let id = format!("{n:064x}");
                (id.clone(), roster_peer(&id, &"a".repeat(NAME_BYTES), DeviceKind::Desktop))
            }).collect::<HashMap<_, _>>());
            let prior = snapshot_devices(&peers, None).unwrap();
            let (unchanged_owned, owned) = count_allocations(|| snapshot_devices(&peers, None).unwrap() == prior);
            let (unchanged_borrowed, borrowed) = count_allocations(|| snapshot_devices(&peers, Some(&prior)).is_none());
            assert!(unchanged_owned && unchanged_borrowed && owned >= 2 * count + 1);
            assert_eq!(borrowed, 0);
            println!("steady peer roster {count}: owned={owned} conditional={borrowed}");
            // Timing is informational only; allocation parity is the deterministic assertion.
            // Include the old caller's equality comparison, and use protocol-sized strings.
            const ITERATIONS: usize = 1_000;
            let run = |conditional| {
                let start = Instant::now();
                for _ in 0..ITERATIONS {
                    let unchanged = if conditional {
                        snapshot_devices(std::hint::black_box(&peers), Some(std::hint::black_box(&prior))).is_none()
                    } else {
                        snapshot_devices(std::hint::black_box(&peers), None).unwrap() == *std::hint::black_box(&prior)
                    };
                    assert!(std::hint::black_box(unchanged));
                }
                start.elapsed().as_nanos() / ITERATIONS as u128
            };
            let owned_ns = run(false);
            let conditional_ns = run(true);
            println!("steady peer roster {count}: owned_ns={owned_ns} conditional_ns={conditional_ns}");
        }
    }

    #[test]
    fn discovery_change_wakes_coalesce_and_preserve_changes_during_delivery() {
        let changes = Arc::new(DiscoveryChanges::default());
        let weak = Arc::downgrade(&changes);
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = calls.clone();
        changes.mark();
        changes.deliver(); // An early change survives until registration.
        assert!(changes
            .listener
            .set(Box::new(move || {
                if observed.fetch_add(1, Ordering::Relaxed) == 0 {
                    weak.upgrade().unwrap().mark();
                }
            }))
            .is_ok());
        changes.deliver();
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        changes.deliver(); // The first callback marked it again.
        changes.deliver();
        assert_eq!(calls.load(Ordering::Relaxed), 2);
        changes.mark();
        changes.mark();
        changes.deliver();
        changes.deliver();
        assert_eq!(calls.load(Ordering::Relaxed), 3);
    }

    #[test]
    fn punch_targets_are_unicast_and_on_link() {
        let interface = if_addrs::Ifv4Addr {
            ip: Ipv4Addr::new(192, 168, 50, 4),
            netmask: Ipv4Addr::new(255, 255, 255, 0),
            prefixlen: 24,
            broadcast: Some(Ipv4Addr::new(192, 168, 50, 255)),
        };
        let eligible = |ip| {
            on_link(
                &(Ipv4Addr::from(ip), 49760).into(),
                std::slice::from_ref(&interface),
            )
        };
        assert!(eligible([192, 168, 50, 5]));
        assert!(!eligible([192, 168, 50, 0]));
        assert!(!eligible([192, 168, 50, 255]));
        assert!(!eligible([192, 168, 51, 5]));
        assert!(!eligible([8, 8, 8, 8]));
        assert!(!eligible([224, 0, 0, 251]));
    }

    #[test]
    fn reciprocal_punches_and_dropped_confirmation_preserve_one_approval() {
        let start = |name: &str| {
            let discovery = Discovery::start(DiscoveryConfig {
                name: name.to_owned(),
                audio_port: 49760,
                prefer_host: false,
            })
            .unwrap();
            discovery.daemon.stop_browse(SERVICE).unwrap();
            discovery
        };
        let a = start("Relay A");
        let b = start("Relay B");
        let relay = [
            UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap(),
            UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap(),
        ];
        for socket in &relay {
            socket.set_nonblocking(true).unwrap();
        }
        let routes = relay.each_ref().map(|socket| socket.local_addr().unwrap());
        let endpoints = [&a, &b].map(|peer| {
            SocketAddr::from((
                Ipv4Addr::LOCALHOST,
                peer.shared.control.local_addr().unwrap().port(),
            ))
        });
        let seed = |discovery: &Discovery, remote: &Discovery, address| {
            discovery.shared.peers.lock().unwrap().insert(
                remote.local_id().to_owned(),
                Peer {
                    instance: remote.local_id().to_owned(),
                    device: remote.shared.device.clone(),
                    public: remote.shared.public,
                    addresses: vec![address],
                    supports_recovery: false,
                },
            );
        };

        let dropped_open = Arc::new(AtomicBool::new(false));
        let dropped_ack = Arc::new(AtomicBool::new(false));
        let done = Arc::new(AtomicBool::new(false));
        let relay_thread = {
            let (dropped_open, dropped_ack, done) =
                (dropped_open.clone(), dropped_ack.clone(), done.clone());
            thread::spawn(move || {
                let mut bytes = [0; MAX_PACKET + 1];
                let mut outbound = [false; 2];
                let safety = Instant::now() + Duration::from_secs(7);
                while !done.load(Ordering::Relaxed) && Instant::now() < safety {
                    for sender in 0..2 {
                        let Ok((size, endpoint)) = relay[sender].recv_from(&mut bytes) else {
                            continue;
                        };
                        assert_eq!(endpoint, endpoints[sender]);
                        outbound[sender] = true;
                        let packet = Packet::decode(&bytes[..size]).unwrap();
                        let receiver = 1 - sender;
                        if !outbound[receiver] {
                            if packet.kind == Kind::Start {
                                dropped_open.store(true, Ordering::Relaxed);
                            }
                            continue;
                        }
                        if packet.kind == Kind::Confirm
                            && !dropped_ack.swap(true, Ordering::Relaxed)
                        {
                            continue;
                        }
                        relay[receiver]
                            .send_to(&bytes[..size], endpoints[receiver])
                            .unwrap();
                    }
                    thread::sleep(Duration::from_millis(2));
                }
            })
        };
        // Neither relay lane permits a new inbound packet until the destination has sent.
        seed(&a, &b, routes[0]);
        let offer_id = a.offer(b.local_id()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(6);
        while !dropped_open.load(Ordering::Relaxed) {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(2));
        }
        seed(&b, &a, routes[1]);
        b.shared.punch_discovered();
        let mut incoming = 0;
        let mut connected = [false; 2];
        while !connected.iter().all(|value| *value) {
            for (index, discovery) in [&a, &b].into_iter().enumerate() {
                for event in discovery.poll() {
                    match event {
                        Event::Incoming(offer) if offer.id == offer_id => {
                            incoming += 1;
                            assert_eq!(index, 1);
                            assert_eq!(incoming, 1);
                            discovery.accept(&offer.id).unwrap();
                        }
                        Event::Connected { id, .. } if id == offer_id => {
                            assert!(!connected[index]);
                            connected[index] = true;
                        }
                        Event::Failed { message, .. } => panic!("{message}"),
                        _ => {}
                    }
                }
            }
            assert!(
                Instant::now() < deadline,
                "offer did not complete through filtered relay"
            );
            thread::sleep(Duration::from_millis(3));
        }
        assert!(dropped_ack.load(Ordering::Relaxed));
        done.store(true, Ordering::Relaxed);
        relay_thread.join().unwrap();
    }

    #[test]
    #[ignore = "requires IPv4 multicast loopback on the default network interface"]
    fn recovery_checks_a_new_endpoint_after_a_stale_address_fails() {
        struct TestDirectory(std::path::PathBuf);
        impl Drop for TestDirectory {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let unique = hex(&random_bytes::<8>().unwrap());
        let directory = TestDirectory(std::env::temp_dir().join(format!("vow-roaming-{unique}")));
        let stale = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let available = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap();
        let control_port = available.local_addr().unwrap().port();
        let start = |name: &str, prefer_host, control_port| {
            Discovery::start_remembering(
                DiscoveryConfig {
                    name: format!("{name} {unique}"),
                    audio_port: 49760,
                    prefer_host,
                },
                DeviceKind::Unknown,
                control_port,
                &directory.0.join(name),
            )
            .unwrap()
        };
        let sender = start("sender", false, 0);
        drop(available);
        let recipient = start("recipient", true, control_port);
        for (local, remote) in [(&sender, &recipient), (&recipient, &sender)] {
            local
                .shared
                .pairing
                .as_ref()
                .unwrap()
                .remember(
                    remote.shared.public,
                    &remote.shared.device.name,
                    remote.shared.device.kind,
                )
                .unwrap();
        }

        recipient.shared.peers.lock().unwrap().insert(
            sender.local_id().to_owned(),
            Peer {
                instance: format!("sender-{unique}"),
                device: sender.shared.device.clone(),
                public: sender.shared.public,
                addresses: vec![(
                    Ipv4Addr::LOCALHOST,
                    sender.shared.control.local_addr().unwrap().port(),
                )
                    .into()],
                supports_recovery: true,
            },
        );

        let current: SocketAddr = (Ipv4Addr::LOCALHOST, control_port).into();
        // An outdated address in the discovery cache cannot authenticate the saved peer.
        sender.shared.peers.lock().unwrap().insert(
            recipient.local_id().to_owned(),
            Peer {
                instance: format!("roaming-{unique}"),
                device: recipient.shared.device.clone(),
                public: recipient.shared.public,
                addresses: vec![stale.local_addr().unwrap(), current],
                supports_recovery: true,
            },
        );
        let offer_id = sender.reconnect(recipient.local_id()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            for event in recipient.poll() {
                if let Event::Incoming(offer) = event {
                    assert_eq!(offer.id, offer_id);
                    assert_eq!(offer.device.id, sender.local_id());
                    assert!(offer.remembered && offer.recovering);
                    recipient.accept(&offer.id).unwrap();
                }
            }
            for event in sender.poll() {
                match event {
                    Event::Connected {
                        id, device, config, ..
                    } => {
                        assert_eq!(id, offer_id);
                        assert_eq!(device.id, recipient.local_id());
                        assert!(
                            matches!(config.mode, Mode::Join(address) if address.ip() == current.ip())
                        );
                        return;
                    }
                    Event::Failed { message, .. } => panic!("recovery failed: {message}"),
                    _ => {}
                }
            }
            assert!(Instant::now() < deadline, "recovery did not connect");
            thread::sleep(Duration::from_millis(10));
        }
    }
}
