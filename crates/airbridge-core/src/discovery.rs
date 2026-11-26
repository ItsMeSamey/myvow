//! Local DNS-SD discovery and explicit connection offers. Only an accepted,
//! confirmed offer yields audio session configuration.

mod handshake;

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};
use x25519_dalek::{PublicKey, StaticSecret};

use crate::{random_bytes, Config, Mode, PairingKey};
use handshake::{Exchange, Metadata, Reply, NAME_BYTES};

const SERVICE: &str = "_vow._tcp.local.";
const OFFER_TIME: Duration = Duration::from_secs(60);
const HANDSHAKE_TIME: Duration = Duration::from_secs(3);
const LOOKUP_TICK: Duration = Duration::from_millis(35);
const INCOMING_TICK: Duration = Duration::from_millis(150);
const MAX_EVENTS: usize = 32;
const MAX_DEVICES: usize = 128;
const MAX_INCOMING_HANDSHAKES: usize = 4;

pub struct DiscoveryConfig {
    pub name: String,
    pub audio_port: u16,
    pub prefer_host: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Device {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Offer {
    pub id: String,
    pub device: Device,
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

#[derive(Clone)]
struct Peer {
    instance: String,
    device: Device,
    public: [u8; 32],
    addresses: Vec<SocketAddr>,
}

struct Pending {
    id: String,
    answer: Option<mpsc::SyncSender<Reply>>,
    socket: Option<TcpStream>,
    committed: bool,
}

struct Shared {
    listening: AtomicBool,
    receiving: AtomicUsize,
    audio_port: AtomicU16,
    prefer_host: bool,
    device: Device,
    public: [u8; 32],
    secret: StaticSecret,
    peers: Mutex<HashMap<String, Peer>>,
    pending: Mutex<Option<Pending>>,
    events: Mutex<VecDeque<Event>>,
}

impl Discovery {
    pub fn start(config: DiscoveryConfig) -> io::Result<Self> {
        check_port(config.audio_port)?;
        let secret = StaticSecret::from(random_bytes::<32>()?);
        let public = PublicKey::from(&secret).to_bytes();
        let id = hex(&public);
        let name = clean_name(&config.name);
        let listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0))?;
        listener.set_nonblocking(true)?;
        let control_port = listener.local_addr()?.port();
        let daemon = ServiceDaemon::new().map_err(io::Error::other)?;
        let setup = (|| {
            let instance = format!("vow-{}", &id[..20]);
            let hostname = format!("{instance}.local.");
            let properties = [("id", id.as_str()), ("name", name.as_str())];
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
            receiving: AtomicUsize::new(0),
            audio_port: AtomicU16::new(config.audio_port),
            prefer_host: config.prefer_host,
            device: Device { id, name },
            public,
            secret,
            peers: Mutex::new(HashMap::new()),
            pending: Mutex::new(None),
            events: Mutex::new(VecDeque::new()),
        });
        let worker_shared = Arc::clone(&shared);
        let worker = thread::Builder::new()
            .name("vow-discovery".to_owned())
            .spawn(move || {
                while worker_shared.listening.load(Ordering::Acquire) {
                    if let Ok(event) = receiver.recv_timeout(LOOKUP_TICK) {
                        worker_shared.handle_service(event);
                    }
                    if let Ok((stream, address)) = listener.accept() {
                        worker_shared.open_incoming(stream, address);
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

    pub fn devices(&self) -> Vec<Device> {
        let mut devices: Vec<_> = self
            .shared
            .peers
            .lock()
            .unwrap()
            .values()
            .map(|peer| peer.device.clone())
            .collect();
        devices.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
        devices
    }

    pub fn set_audio_port(&self, port: u16) -> io::Result<()> {
        check_port(port)?;
        self.shared.audio_port.store(port, Ordering::Release);
        Ok(())
    }

    pub fn offer(&self, device_id: &str) -> io::Result<String> {
        let peer = self
            .shared
            .peers
            .lock()
            .unwrap()
            .get(device_id)
            .cloned()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "Device is no longer nearby"))?;
        let id_bytes = random_bytes::<16>()?;
        let id = hex(&id_bytes);
        self.shared.reserve(Pending {
            id: id.clone(),
            answer: None,
            socket: None,
            committed: false,
        })?;
        let shared = Arc::clone(&self.shared);
        let worker_id = id.clone();
        if let Err(error) = thread::Builder::new()
            .name("vow-offer".to_owned())
            .spawn(move || {
                let outcome = shared.send_offer(&worker_id, &id_bytes, &peer);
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
        if let Some(socket) = pending.take().and_then(|p| p.socket) {
            let _ = socket.shutdown(Shutdown::Both);
        }
        Ok(())
    }

    pub fn poll(&self) -> Vec<Event> {
        self.shared.events.lock().unwrap().drain(..).collect()
    }
}

impl Drop for Discovery {
    fn drop(&mut self) {
        self.shared.listening.store(false, Ordering::Release);
        if let Some(socket) = self
            .shared
            .pending
            .lock()
            .unwrap()
            .take()
            .and_then(|p| p.socket)
        {
            let _ = socket.shutdown(Shutdown::Both);
        }
        let _ = self.daemon.shutdown();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

enum Outcome {
    Connected(Config, UdpSocket),
    Declined,
    Expired,
}

impl Shared {
    fn metadata(&self, port: u16) -> Metadata {
        Metadata {
            name: self.device.name.clone(),
            port,
            prefer_host: self.prefer_host,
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
                let Some(id) = info.get_property_val_str("id") else {
                    return;
                };
                let Some(public) = decode_public(id) else {
                    return;
                };
                if public == self.public || info.get_port() == 0 {
                    return;
                }
                let mut addresses: Vec<_> = info
                    .get_addresses_v4()
                    .into_iter()
                    .filter(|ip| !ip.is_unspecified() && !ip.is_multicast() && !ip.is_broadcast())
                    .map(|address| SocketAddr::new(address.into(), info.get_port()))
                    .collect();
                addresses.sort_unstable();
                addresses.truncate(8);
                if addresses.is_empty() {
                    return;
                }
                let mut peers = self.peers.lock().unwrap();
                if peers.len() < MAX_DEVICES || peers.contains_key(id) {
                    peers.insert(
                        id.to_owned(),
                        Peer {
                            instance: info.get_fullname().to_owned(),
                            device: Device {
                                id: id.to_owned(),
                                name: clean_name(info.get_property_val_str("name").unwrap_or("")),
                            },
                            public,
                            addresses,
                        },
                    );
                }
            }
            ServiceEvent::ServiceRemoved(_, instance) => {
                self.peers
                    .lock()
                    .unwrap()
                    .retain(|_, peer| peer.instance != instance);
            }
            _ => {}
        }
    }

    fn reserve(&self, offer: Pending) -> io::Result<()> {
        let mut pending = self.pending.lock().unwrap();
        if !self.listening.load(Ordering::Acquire) {
            return Err(inactive_offer());
        }
        if pending.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::ResourceBusy,
                "Resolve the current connection offer first",
            ));
        }
        *pending = Some(offer);
        Ok(())
    }

    fn socket(&self, id: &str, stream: &TcpStream) -> io::Result<()> {
        let mut pending = self.pending.lock().unwrap();
        let current = pending
            .as_mut()
            .filter(|p| p.id == id)
            .ok_or_else(inactive_offer)?;
        current.socket = Some(stream.try_clone()?);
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
    }

    fn finish(&self, id: &str, device: Device, outcome: io::Result<Outcome>) {
        let mut pending = self.pending.lock().unwrap();
        if !pending.as_ref().is_some_and(|p| p.id == id) {
            return;
        }
        *pending = None;
        let id = id.to_owned();
        let event = match outcome {
            Ok(Outcome::Connected(config, socket)) => Event::Connected {
                id,
                device,
                config,
                socket,
            },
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

    fn open_incoming(self: &Arc<Self>, stream: TcpStream, address: SocketAddr) {
        if self.receiving.fetch_add(1, Ordering::AcqRel) >= MAX_INCOMING_HANDSHAKES {
            self.receiving.fetch_sub(1, Ordering::AcqRel);
            return;
        }
        let receiver = Arc::clone(self);
        let worker = thread::Builder::new()
            .name("vow-incoming".to_owned())
            .spawn(move || {
                let _ = receiver.receive_offer(stream, address);
                receiver.receiving.fetch_sub(1, Ordering::AcqRel);
            });
        if worker.is_err() {
            self.receiving.fetch_sub(1, Ordering::AcqRel);
        }
    }

    fn send_offer(&self, id: &str, id_bytes: &[u8; 16], peer: &Peer) -> io::Result<Outcome> {
        let mut connection = None;
        for address in &peer.addresses {
            if !self
                .pending
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|p| p.id == id)
            {
                return Err(inactive_offer());
            }
            if let Ok(stream) = TcpStream::connect_timeout(address, HANDSHAKE_TIME) {
                connection = Some((*address, stream));
                break;
            }
        }
        let (address, mut stream) = connection.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotConnected,
                "Could not reach the device on this network",
            )
        })?;
        self.socket(id, &stream)?;
        prepare(&stream)?;
        let (socket, bind) = self.reserve_audio()?;
        let local = self.metadata(bind.port());
        let exchange = Exchange::outgoing(
            &mut stream,
            &self.secret,
            &self.public,
            &peer.public,
            id_bytes,
            &local,
        )?;
        stream.set_read_timeout(Some(OFFER_TIME + HANDSHAKE_TIME))?;
        let (reply, remote) = match exchange.read_reply(&mut stream) {
            Ok(reply) => reply,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) =>
            {
                return Ok(Outcome::Expired);
            }
            Err(error) => return Err(error),
        };
        match reply {
            Reply::Declined => Ok(Outcome::Declined),
            Reply::Expired => Ok(Outcome::Expired),
            Reply::Busy => Err(io::Error::new(
                io::ErrorKind::ResourceBusy,
                "The other device already has a connection offer",
            )),
            Reply::Accepted => {
                self.commit(id)?;
                exchange.acknowledge(&mut stream)?;
                let config = audio_config(
                    bind,
                    &local,
                    &remote,
                    address.ip(),
                    true,
                    exchange.audio_key(),
                );
                Ok(Outcome::Connected(config, socket))
            }
        }
    }

    fn receive_offer(&self, mut stream: TcpStream, address: SocketAddr) -> io::Result<()> {
        prepare(&stream)?;
        let (public, raw_id, metadata, exchange) =
            Exchange::incoming(&mut stream, &self.secret, &self.public)?;
        let device = Device {
            id: hex(&public),
            name: metadata.name.clone(),
        };
        let id = hex(&raw_id);
        let (answer, decision) = mpsc::sync_channel(1);
        if self
            .reserve(Pending {
                id: id.clone(),
                answer: Some(answer),
                socket: Some(stream.try_clone()?),
                committed: false,
            })
            .is_err()
        {
            return exchange.reply(
                &mut stream,
                Reply::Busy,
                &self.metadata(self.preferred_port()),
            );
        }
        self.event(Event::Incoming(Offer {
            id: id.clone(),
            device: device.clone(),
        }));
        let outcome = (|| {
            let Some(reply) = await_answer(&stream, &decision)? else {
                let _ = exchange.reply(
                    &mut stream,
                    Reply::Expired,
                    &self.metadata(self.preferred_port()),
                );
                return Ok(Outcome::Expired);
            };
            if !matches!(reply, Reply::Accepted) {
                exchange.reply(&mut stream, reply, &self.metadata(self.preferred_port()))?;
                return Ok(Outcome::Declined);
            }
            let (socket, bind) = self.reserve_audio()?;
            let local = self.metadata(bind.port());
            exchange.reply(&mut stream, reply, &local)?;
            exchange.read_acknowledgment(&mut stream)?;
            let config = audio_config(
                bind,
                &local,
                &metadata,
                address.ip(),
                false,
                exchange.audio_key(),
            );
            Ok(Outcome::Connected(config, socket))
        })();
        self.finish(&id, device, outcome);
        Ok(())
    }
}

fn await_answer(stream: &TcpStream, receiver: &mpsc::Receiver<Reply>) -> io::Result<Option<Reply>> {
    let deadline = Instant::now() + OFFER_TIME;
    stream.set_nonblocking(true)?;
    let outcome = loop {
        let wait = deadline
            .saturating_duration_since(Instant::now())
            .min(INCOMING_TICK);
        if wait.is_zero() {
            break Ok(None);
        }
        match receiver.recv_timeout(wait) {
            Ok(reply) => break Ok(Some(reply)),
            Err(mpsc::RecvTimeoutError::Disconnected) => break Ok(None),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        match stream.peek(&mut [0]) {
            Ok(_) => break Ok(None),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(error) => break Err(error),
        }
    };
    stream.set_nonblocking(false)?;
    outcome
}

fn prepare(stream: &TcpStream) -> io::Result<()> {
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(HANDSHAKE_TIME))?;
    stream.set_write_timeout(Some(HANDSHAKE_TIME))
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
    Config {
        bind,
        mode,
        key,
        jitter_packets: 2,
    }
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
