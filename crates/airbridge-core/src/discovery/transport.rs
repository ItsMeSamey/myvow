use super::{
    audio_config, hex, inactive_offer, io, mpsc, random_bytes, thread, Arc, Device, Event,
    Exchange, ExchangeAddress, Instant, Kind, Metadata, Offer, OfferId, OfferMode, Outcome, Packet,
    Peer, Pending, Reply, Route, Shared, SocketAddr, UdpSocket, HANDSHAKE_TIME, KEEPALIVE,
    MAX_CONTROL_BURST, MAX_INCOMING_HANDSHAKES, MAX_PACKET, RECOVERY_HANDSHAKE_TIME, RETRY,
    ROUTE_CAPACITY,
};
use std::sync::atomic::Ordering;
use std::time::Duration;

const AUDIO_PUNCH: &[u8] = b"VOW-AUDIO-PUNCH";

impl Shared {
    pub(super) fn punch_discovered(&self) {
        let interfaces = super::local_interfaces();
        let peers = self.peers.lock().unwrap();
        let punch = Packet::encode(Kind::Punch, [0; 16], &[]);
        let mut addresses: Vec<_> = peers
            .values()
            .flat_map(|peer| peer.addresses.iter().copied())
            .filter(|addr| self.control_target(addr, &interfaces))
            .collect();
        addresses.sort_unstable();
        addresses.dedup();
        for address in addresses {
            self.send(&punch, address);
        }
    }

    pub(super) fn receive_datagrams(self: &Arc<Self>) {
        let mut bytes = [0; MAX_PACKET + 1];
        for _ in 0..MAX_CONTROL_BURST {
            let Ok((len, address)) = self.control.recv_from(&mut bytes) else {
                break;
            };
            let Some(packet) = Packet::decode(&bytes[..len]) else {
                continue;
            };
            if packet.kind == Kind::Punch {
                continue;
            }
            let key = (packet.id, address);
            {
                let mut routing = self.routing.lock().unwrap();
                let now = Instant::now();
                routing.completed.retain(|(_, confirm)| confirm.until > now);
                if let Some((_, confirm)) =
                    routing.completed.iter().find(|(entry, _)| *entry == key)
                {
                    if packet.kind == Kind::Ack && confirm.ack == packet.payload {
                        self.send(&confirm.confirmation, address);
                    }
                    continue;
                }
                if let Some(route) = routing.active.get(&key) {
                    let _ = route.try_send(packet);
                    continue;
                }
            }
            if packet.kind == Kind::Start {
                self.open_incoming(packet, address);
            }
        }
    }

    fn open_incoming(self: &Arc<Self>, packet: Packet, address: SocketAddr) {
        let Some((public, mode)) = packet.requester() else {
            return;
        };
        if public == self.public
            || !self
                .peers
                .lock()
                .unwrap()
                .get(&hex(&public))
                .is_some_and(|peer| peer.addresses.contains(&address))
        {
            return;
        }
        if self.receiving.fetch_add(1, Ordering::AcqRel) >= MAX_INCOMING_HANDSHAKES {
            self.receiving.fetch_sub(1, Ordering::AcqRel);
            return;
        }
        if !self.control_target(&address, &super::local_interfaces()) {
            self.receiving.fetch_sub(1, Ordering::AcqRel);
            return;
        }
        let receiver = Arc::clone(self);
        let key = (packet.id, address);
        let rx = self.register(key);
        let result = thread::Builder::new()
            .name("vow-incoming".to_owned())
            .spawn(move || {
                let route = Route {
                    shared: &receiver,
                    key,
                    rx,
                };
                let _ = receiver.receive_offer(&route, public, mode);
                receiver.receiving.fetch_sub(1, Ordering::AcqRel);
            });
        if result.is_err() {
            self.routing.lock().unwrap().active.remove(&key);
            self.receiving.fetch_sub(1, Ordering::AcqRel);
        }
    }

    fn register(&self, key: ExchangeAddress) -> mpsc::Receiver<Packet> {
        let (tx, rx) = mpsc::sync_channel(ROUTE_CAPACITY);
        self.routing.lock().unwrap().active.insert(key, tx);
        rx
    }

    fn send(&self, packet: &[u8], address: SocketAddr) {
        let _ = self.control.send_to(packet, address);
    }

    fn is_pending(&self, id: &str) -> bool {
        self.pending
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|pending| pending.id == id)
    }

    pub(super) fn send_offer(
        &self,
        id: &str,
        id_bytes: &OfferId,
        peer: &Peer,
        mode: OfferMode,
    ) -> io::Result<Outcome> {
        let (socket, bind) = self.reserve_audio()?;
        let local = self.metadata(bind.port());
        let start = Packet::start(*id_bytes, &self.public, mode);
        let interfaces = super::local_interfaces();
        for &address in &peer.addresses {
            if !self.control_target(&address, &interfaces) {
                continue;
            }
            let key = (*id_bytes, address);
            let route = Route {
                shared: self,
                key,
                rx: self.register(key),
            };
            let deadline = Instant::now() + probe_timeout(mode);
            let challenge = |packet: Packet| {
                if packet.kind == Kind::Challenge {
                    packet.payload.try_into().ok()
                } else {
                    None
                }
            };
            let Some(challenge): Option<[u8; 16]> =
                route.exchange(&start, deadline, RETRY, || self.is_pending(id), challenge)?
            else {
                continue;
            };
            let exchange = Exchange::new(
                &self.secret,
                &peer.public,
                &self.public,
                &peer.public,
                *id_bytes,
                &challenge,
                mode,
            )?;
            let proof = exchange.offer(&local);
            let accepted_proof = |packet: Packet| {
                if let Ok(reply) = exchange.open_reply(&packet) {
                    Some(Some(reply))
                } else {
                    exchange.has_marker(Kind::Waiting, &packet).then_some(None)
                }
            };
            let proof_result = route.exchange(
                &proof,
                deadline,
                RETRY,
                || self.is_pending(id),
                accepted_proof,
            );
            let initial = match proof_result {
                Ok(Some(initial)) => initial,
                Ok(None) => {
                    route.transmit(&exchange.marker(Kind::Cancel));
                    continue;
                }
                Err(error) => {
                    route.transmit(&exchange.marker(Kind::Cancel));
                    return Err(error);
                }
            };
            let reply = if let Some(reply) = initial {
                Ok(Some(reply))
            } else {
                route.exchange(
                    &proof,
                    Instant::now() + mode.answer_time() + RETRY,
                    KEEPALIVE,
                    || self.is_pending(id),
                    |packet| exchange.open_reply(&packet).ok(),
                )
            };
            let (reply, remote) = match reply {
                Ok(Some(reply)) => reply,
                Ok(None) => return Ok(Outcome::Expired),
                Err(error) => {
                    route.transmit(&exchange.marker(Kind::Cancel));
                    return Err(error);
                }
            };
            if matches!(reply, Reply::Accepted) {
                if let Err(error) = self.commit(id) {
                    route.transmit(&exchange.marker(Kind::Cancel));
                    return Err(error);
                }
                // Punch from the retained audio socket, not the control socket.
                send_audio_punch(&socket, address, remote.port)?;
            }
            let ack = exchange.marker(Kind::Ack);
            let confirm =
                |packet: Packet| exchange.has_marker(Kind::Confirm, &packet).then_some(());
            if route
                .exchange(
                    &ack,
                    Instant::now() + HANDSHAKE_TIME,
                    RETRY,
                    || self.is_pending(id),
                    confirm,
                )?
                .is_none()
            {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "The device did not confirm the connection offer",
                ));
            }
            return result_for(reply, || Outcome::Connected {
                config: audio_config(
                    bind,
                    &local,
                    &remote,
                    address.ip(),
                    true,
                    exchange.audio_key(),
                ),
                socket,
                persistent_peer: remote.persistent_identity.then_some((peer.public, remote)),
            });
        }
        Err(io::Error::new(
            io::ErrorKind::NotConnected,
            "Could not reach the device on this network",
        ))
    }

    fn receive_offer(
        &self,
        route: &Route<'_>,
        public: [u8; 32],
        mode: OfferMode,
    ) -> io::Result<()> {
        let (raw_id, address) = route.key;
        let challenge = random_bytes()?;
        let exchange = Exchange::new(
            &self.secret,
            &public,
            &public,
            &self.public,
            raw_id,
            &challenge,
            mode,
        )?;
        let challenge = Packet::encode(Kind::Challenge, raw_id, &challenge);
        let listening = || self.listening.load(Ordering::Acquire);
        let Some(remote) = await_proof(route, &exchange, &challenge, public, mode, listening)
        else {
            return Ok(());
        };

        let device = Device {
            id: hex(&public),
            name: remote.name.clone(),
            kind: remote.kind,
        };
        let id = hex(&raw_id);
        let (answer, decision) = mpsc::sync_channel(1);
        let rejected = {
            // The same pending lock serializes trust lookup and Forget.
            let mut pending = self.pending.lock().unwrap();
            let remembered = remote.persistent_identity && self.is_remembered(&public);
            let recovering = mode == OfferMode::Recovery;
            if recovering && !remembered {
                Some(Reply::Declined)
            } else if self
                .reserve_locked(
                    &mut pending,
                    Pending {
                        id: id.clone(),
                        peer: device.clone(),
                        mode,
                        outgoing: false,
                        answer: Some(answer),
                        committed: false,
                    },
                )
                .is_err()
            {
                Some(Reply::Busy)
            } else {
                self.event(Event::Incoming(Offer {
                    id: id.clone(),
                    device: device.clone(),
                    remembered,
                    recovering,
                }));
                None
            }
        };

        if let Some(reply) = rejected {
            return confirm_decision(
                route,
                &exchange,
                reply,
                &self.metadata(self.preferred_port()),
                listening,
            );
        }

        let result = (|| {
            let Some(reply) = await_decision(route, &exchange, &decision, &id, mode)? else {
                return Ok(Outcome::Expired);
            };
            let audio = if matches!(reply, Reply::Accepted) {
                let (socket, bind) = self.reserve_audio()?;
                send_audio_punch(&socket, address, remote.port)?;
                Some((socket, bind))
            } else {
                None
            };
            let local = self.metadata(
                audio
                    .as_ref()
                    .map_or(self.preferred_port(), |(_, bind)| bind.port()),
            );
            confirm_decision(route, &exchange, reply, &local, || self.is_pending(&id))?;
            result_for(reply, || {
                let (socket, bind) = audio.expect("accepted offers reserve audio");
                Outcome::Connected {
                    config: audio_config(
                        bind,
                        &local,
                        &remote,
                        address.ip(),
                        false,
                        exchange.audio_key(),
                    ),
                    socket,
                    persistent_peer: remote.persistent_identity.then_some((public, remote)),
                }
            })
        })();
        self.finish(&id, device, result);
        Ok(())
    }
}

impl Route<'_> {
    fn transmit(&self, packet: &[u8]) {
        self.shared.send(packet, self.key.1);
    }

    fn exchange<T>(
        &self,
        packet: &[u8],
        deadline: Instant,
        retry: Duration,
        active: impl Fn() -> bool,
        mut accept: impl FnMut(Packet) -> Option<T>,
    ) -> io::Result<Option<T>> {
        let mut next_send = Instant::now();
        loop {
            if !active() {
                return Err(inactive_offer());
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(None);
            }
            if now >= next_send {
                self.transmit(packet);
                next_send = now + retry;
            }
            let wait = deadline
                .min(next_send)
                .saturating_duration_since(now)
                .min(RETRY);
            if let Ok(packet) = self.rx.recv_timeout(wait) {
                if let Some(result) = accept(packet) {
                    return Ok(Some(result));
                }
            }
        }
    }

    fn cache_confirmation(&self, ack: Packet, confirmation: Vec<u8>) {
        let mut routing = self.shared.routing.lock().unwrap();
        while routing.completed.len() >= ROUTE_CAPACITY {
            routing.completed.pop_front();
        }
        routing.completed.push_back((
            self.key,
            super::Confirmation {
                ack: ack.payload,
                confirmation,
                until: Instant::now() + HANDSHAKE_TIME,
            },
        ));
    }
}

fn probe_timeout(mode: OfferMode) -> Duration {
    match mode {
        OfferMode::Manual => HANDSHAKE_TIME,
        OfferMode::Recovery => RECOVERY_HANDSHAKE_TIME,
    }
}

fn await_proof(
    route: &Route<'_>,
    exchange: &Exchange,
    challenge: &[u8],
    public: [u8; 32],
    mode: OfferMode,
    listening: impl Fn() -> bool,
) -> Option<Metadata> {
    let until = Instant::now() + probe_timeout(mode);
    route.transmit(challenge);
    let mut last_sent = Instant::now();
    while listening() && Instant::now() < until {
        let remaining = until.saturating_duration_since(Instant::now());
        if let Ok(packet) = route.rx.recv_timeout(RETRY.min(remaining)) {
            if let Ok(metadata) = exchange.open_offer(&packet) {
                return Some(metadata);
            }
            // Each unauthenticated retry yields at most one smaller challenge.
            if packet.kind == Kind::Start
                && packet.requester() == Some((public, mode))
                && last_sent.elapsed() >= RETRY / 2
            {
                route.transmit(challenge);
                last_sent = Instant::now();
            }
        }
    }
    None
}

fn await_decision(
    route: &Route<'_>,
    exchange: &Exchange,
    decision: &mpsc::Receiver<Reply>,
    id: &str,
    mode: OfferMode,
) -> io::Result<Option<Reply>> {
    let until = Instant::now() + mode.answer_time();
    let mut last_proof = Instant::now();
    let waiting = exchange.marker(Kind::Waiting);
    route.transmit(&waiting);
    loop {
        if !route.shared.is_pending(id) {
            return Err(inactive_offer());
        }
        match decision.try_recv() {
            Ok(reply) => return Ok(Some(reply)),
            Err(mpsc::TryRecvError::Disconnected) => return Ok(None),
            Err(mpsc::TryRecvError::Empty) => {}
        }
        if Instant::now() >= until {
            return Ok(Some(Reply::Expired));
        }
        if last_proof.elapsed() >= HANDSHAKE_TIME {
            return Ok(None);
        }
        if let Ok(packet) = route.rx.recv_timeout(RETRY) {
            if exchange.has_marker(Kind::Cancel, &packet) {
                return Ok(None);
            }
            if exchange.open_offer(&packet).is_ok() {
                last_proof = Instant::now();
                route.transmit(&waiting);
            }
        }
    }
}

fn confirm_decision(
    route: &Route<'_>,
    exchange: &Exchange,
    reply: Reply,
    local: &Metadata,
    active: impl Fn() -> bool,
) -> io::Result<()> {
    let decision = exchange.reply(reply, local);
    let Some(ack) = route.exchange(
        &decision,
        Instant::now() + HANDSHAKE_TIME,
        RETRY,
        active,
        |packet| exchange.has_marker(Kind::Ack, &packet).then_some(packet),
    )?
    else {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "The requester did not confirm the connection offer",
        ));
    };
    let confirmation = exchange.marker(Kind::Confirm);
    route.transmit(&confirmation);
    route.cache_confirmation(ack, confirmation);
    Ok(())
}

fn result_for(reply: Reply, connected: impl FnOnce() -> Outcome) -> io::Result<Outcome> {
    match reply {
        Reply::Accepted => Ok(connected()),
        Reply::Declined => Ok(Outcome::Declined),
        Reply::Busy => Err(io::Error::new(
            io::ErrorKind::ResourceBusy,
            "The device is busy with another operation",
        )),
        Reply::Expired => Ok(Outcome::Expired),
    }
}

fn send_audio_punch(socket: &UdpSocket, control_address: SocketAddr, port: u16) -> io::Result<()> {
    socket.send_to(AUDIO_PUNCH, SocketAddr::new(control_address.ip(), port))?;
    Ok(())
}
