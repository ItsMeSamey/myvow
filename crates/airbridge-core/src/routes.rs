use std::io;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::{wire::Kind, Session};

pub(crate) const MESSAGE_BYTES: usize = 10;
const RETRY: Duration = Duration::from_millis(250);
const CONSENT_POLL: Duration = Duration::from_secs(1);
const TIMEOUT: Duration = Duration::from_secs(60);

/// The receiving device's local audio route.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum AudioRoute {
    Send = 0,
    Receive = 1,
}

impl AudioRoute {
    fn from_wire(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::Send),
            1 => Some(Self::Receive),
            _ => None,
        }
    }
}

/// A live route advertisement or a remembered user choice for the receiving device.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum AudioRouteIntent {
    StopLive = 0,
    StartLive = 1,
    RememberOff = 2,
    RememberOn = 3,
}

impl AudioRouteIntent {
    pub fn enabled(self) -> bool {
        matches!(self, Self::StartLive | Self::RememberOn)
    }

    pub fn is_remembered(self) -> bool {
        matches!(self, Self::RememberOff | Self::RememberOn)
    }

    pub fn from_wire(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::StopLive),
            1 => Some(Self::StartLive),
            2 => Some(Self::RememberOff),
            3 => Some(Self::RememberOn),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioRouteRequest {
    pub request_id: u64,
    pub route: AudioRoute,
    pub intent: AudioRouteIntent,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioRouteResult {
    Applied,
    Rejected,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum AudioRouteStatus {
    #[default]
    Idle,
    Pending,
    Applied,
    Rejected,
    TimedOut,
    Disconnected,
}

impl Session {
    /// Register a nonblocking hint to recheck this session's route requests and results.
    /// The receiver of a hint must still validate the current request before acting.
    pub fn set_audio_route_wake(&self, wake: Arc<dyn Fn() + Send + Sync>) {
        self.inner.routes.set_wake(wake, Instant::now());
    }

    /// Request a peer's local route change. The peer decides whether to apply it.
    pub fn request_audio_route(
        &self,
        route: AudioRoute,
        intent: AudioRouteIntent,
    ) -> io::Result<()> {
        self.inner.routes.request(route, intent, Instant::now())?;
        self.inner.wake_sender();
        Ok(())
    }

    /// Take the most recent pending request for each route. A Send request never
    /// starts local capture unless the application explicitly approves it.
    pub fn take_audio_route_requests(&self) -> Vec<AudioRouteRequest> {
        self.inner.routes.take(Instant::now())
    }

    /// Recheck a request before acting on asynchronous permission or consent.
    pub fn is_audio_route_request_current(&self, request_id: u64) -> bool {
        self.inner.routes.is_current(request_id, Instant::now())
    }

    /// Retain a delivered prompt during a transient outage. Use the current check
    /// before acting on it, since a pending request need not be connected.
    pub fn is_audio_route_request_pending(&self, request_id: u64) -> bool {
        self.inner.routes.is_pending(request_id, Instant::now())
    }

    pub fn complete_audio_route_request(&self, request_id: u64, result: AudioRouteResult) {
        if self
            .inner
            .routes
            .complete(request_id, result, Instant::now())
        {
            self.inner.wake_sender();
        }
    }

    pub fn audio_route_status(&self, route: AudioRoute) -> AudioRouteStatus {
        self.inner.routes.status(route, Instant::now())
    }
}

#[derive(Default)]
pub(crate) struct RouteState {
    data: Mutex<RouteData>,
}

#[derive(Default)]
struct RouteData {
    epoch: Option<[u8; 16]>,
    connected: bool,
    starts_paused: bool,
    next_id: u64,
    routes: [RouteSlot; 2],
    wake: Option<Arc<dyn Fn() + Send + Sync>>,
}

#[derive(Default)]
struct RouteSlot {
    outbound: Option<Outbound>,
    inbound: Option<Inbound>,
    status: AudioRouteStatus,
}

struct Outbound {
    id: u64,
    intent: AudioRouteIntent,
    deadline: Instant,
    retry_at: Instant,
    received: bool,
}

struct Inbound {
    wire_id: u64,
    request: AudioRouteRequest,
    deadline: Instant,
    delivered: bool,
    result: Option<AudioRouteResult>,
    ack_due: bool,
}

#[derive(Clone, Copy)]
struct Prepared {
    kind: Kind,
    route: AudioRoute,
    id: u64,
    value: u8,
}

impl Prepared {
    fn current(&self, data: &RouteData, epoch: [u8; 16]) -> bool {
        if !data.connected || data.epoch != Some(epoch) {
            return false;
        }
        let slot = &data.routes[self.route as usize];
        match self.kind {
            Kind::AudioRouteAck => slot
                .inbound
                .as_ref()
                .is_some_and(|request| request.wire_id == self.id && request.value() == self.value),
            Kind::AudioRouteRequest => slot
                .outbound
                .as_ref()
                .is_some_and(|request| request.id == self.id && request.intent as u8 == self.value),
            _ => false,
        }
    }
}

impl Inbound {
    fn expire(&mut self, now: Instant) {
        if self.result.is_none() && now >= self.deadline {
            self.result = Some(AudioRouteResult::Rejected);
            self.ack_due = true;
        }
    }

    fn value(&self) -> u8 {
        match self.result {
            None => 0,
            Some(AudioRouteResult::Applied) => 1,
            Some(AudioRouteResult::Rejected) => 2,
        }
    }
}

impl RouteState {
    fn set_wake(&self, wake: Arc<dyn Fn() + Send + Sync>, now: Instant) {
        let mut data = self.data.lock().unwrap();
        data.wake = Some(Arc::clone(&wake));
        let pending = data.routes.iter().any(|slot| {
            (data.connected
                && slot.inbound.as_ref().is_some_and(|request| {
                    request.result.is_none() && !request.delivered && now < request.deadline
                }))
                || matches!(
                    slot.status,
                    AudioRouteStatus::Applied
                        | AudioRouteStatus::Rejected
                        | AudioRouteStatus::Disconnected
                        | AudioRouteStatus::TimedOut
                )
        });
        drop(data);
        if pending {
            wake();
        }
    }

    pub(crate) fn wake_observer(&self) {
        let wake = self.data.lock().unwrap().wake.clone();
        if let Some(wake) = wake {
            wake();
        }
    }

    // The caller publishes the peer binding before it issues this wake.
    pub(crate) fn bind_peer(&self, epoch: Option<[u8; 16]>) -> bool {
        let mut data = self.data.lock().unwrap();
        let changed = epoch.is_some() != data.connected || (epoch.is_some() && data.epoch != epoch);
        let pending = changed
            && data.wake.is_some()
            && data.routes.iter().any(|slot| {
                slot.outbound.is_some() || slot.inbound.as_ref().is_some_and(|r| r.result.is_none())
            });
        if epoch.is_some() && data.epoch != epoch {
            data.epoch = epoch;
            for slot in &mut data.routes {
                slot.inbound = None;
                slot.status = if slot.outbound.take().is_some() {
                    AudioRouteStatus::Disconnected
                } else {
                    AudioRouteStatus::Idle
                };
            }
        }
        // Preserve IDs and outstanding requests across transient loss of an epoch.
        data.connected = epoch.is_some();
        pending
    }

    pub(crate) fn set_starts_paused(&self, paused: bool) {
        let mut data = self.data.lock().unwrap();
        data.starts_paused = paused;
        if paused {
            for slot in &mut data.routes {
                if let Some(request) = slot.inbound.as_mut()
                    .filter(|request| request.request.intent.enabled())
                {
                    request.result = Some(AudioRouteResult::Rejected);
                    request.ack_due = false;
                }
                if slot.outbound.as_ref().is_some_and(|request| request.intent.enabled()) {
                    slot.outbound = None;
                    slot.status = AudioRouteStatus::Disconnected;
                }
            }
        }
    }

    pub(crate) fn resume_starts_if(&self, eligible: impl FnOnce(Option<Instant>) -> bool) -> bool {
        let mut data = self.data.lock().unwrap();
        let send_stop = data.routes[AudioRoute::Send as usize].inbound.as_ref()
            .filter(|request| !request.request.intent.enabled() && request.result.is_none())
            .map(|request| request.deadline);
        if !eligible(send_stop) {
            return false;
        }
        data.starts_paused = false;
        true
    }

    fn request(&self, route: AudioRoute, intent: AudioRouteIntent, now: Instant) -> io::Result<()> {
        let mut data = self.data.lock().unwrap();
        if !data.connected || (data.starts_paused && intent.enabled()) {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "The VOW peer is not connected",
            ));
        }
        let id = data.id()?;
        let slot = &mut data.routes[route as usize];
        slot.outbound = Some(Outbound {
            id,
            intent,
            deadline: now + TIMEOUT,
            retry_at: now,
            received: false,
        });
        slot.status = AudioRouteStatus::Pending;
        Ok(())
    }

    fn take(&self, now: Instant) -> Vec<AudioRouteRequest> {
        let mut data = self.data.lock().unwrap();
        if !data.connected {
            return Vec::new();
        }
        data.routes
            .iter_mut()
            .filter_map(|slot| {
                let inbound = slot.inbound.as_mut()?;
                inbound.expire(now);
                if inbound.delivered || inbound.result.is_some() {
                    return None;
                }
                inbound.delivered = true;
                Some(inbound.request)
            })
            .collect()
    }

    fn is_current(&self, request_id: u64, now: Instant) -> bool {
        let data = self.data.lock().unwrap();
        data.connected && data.has_pending_request(request_id, now)
    }

    fn is_pending(&self, request_id: u64, now: Instant) -> bool {
        self.data
            .lock()
            .unwrap()
            .has_pending_request(request_id, now)
    }

    fn complete(&self, request_id: u64, result: AudioRouteResult, now: Instant) -> bool {
        let mut data = self.data.lock().unwrap();
        if !data.connected {
            return false;
        }
        let Some(inbound) = data
            .routes
            .iter_mut()
            .filter_map(|slot| slot.inbound.as_mut())
            .find(|inbound| inbound.request.request_id == request_id && inbound.delivered)
        else {
            return false;
        };
        inbound.expire(now);
        if inbound.result.is_some() {
            return inbound.ack_due;
        }
        inbound.result = Some(result);
        inbound.ack_due = true;
        true
    }

    fn status(&self, route: AudioRoute, now: Instant) -> AudioRouteStatus {
        let mut data = self.data.lock().unwrap();
        let slot = &mut data.routes[route as usize];
        slot.expire_outbound(now);
        slot.status
    }

    pub(crate) fn receive(&self, epoch: [u8; 16], kind: Kind, body: &[u8], now: Instant) -> bool {
        let [id_bytes @ .., route, value] = body else {
            return false;
        };
        let Some((id, route)) = <[u8; 8]>::try_from(id_bytes)
            .ok()
            .map(u64::from_le_bytes)
            .filter(|id| *id != 0)
            .zip(AudioRoute::from_wire(*route))
        else {
            return false;
        };
        let mut data = self.data.lock().unwrap();
        if !data.connected || data.epoch != Some(epoch) {
            return false;
        }
        let (ack_due, changed) = match (kind, value) {
            (Kind::AudioRouteRequest, value) => {
                let Some(intent) = AudioRouteIntent::from_wire(*value) else {
                    return false;
                };
                if data.starts_paused && intent.enabled() {
                    return false;
                }
                match data.ingest_request(id, route, intent, now) {
                    Incoming::New => (true, true),
                    Incoming::Duplicate => (true, false),
                    Incoming::Ignored => (false, false),
                }
            }
            (Kind::AudioRouteAck, 0..=2) => {
                let slot = &mut data.routes[route as usize];
                let old = slot.status;
                slot.ingest_ack(id, *value, now);
                (false, old != slot.status)
            }
            _ => return false,
        };
        if changed {
            let wake = data.wake.clone();
            drop(data);
            if let Some(wake) = wake {
                wake();
            }
        }
        ack_due
    }

    pub(crate) fn transmit(
        &self,
        epoch: [u8; 16],
        now: Instant,
        mut send: impl FnMut(Kind, &[u8]) -> bool,
    ) {
        let mut prepared = [None; 4];
        {
            let mut data = self.data.lock().unwrap();
            if !data.connected || data.epoch != Some(epoch) {
                return;
            }
            for (index, (route, slot)) in [AudioRoute::Send, AudioRoute::Receive]
                .into_iter()
                .zip(&mut data.routes)
                .enumerate()
            {
                if let Some(request) = &mut slot.inbound {
                    request.expire(now);
                    if request.ack_due {
                        prepared[index * 2] = Some(Prepared {
                            kind: Kind::AudioRouteAck,
                            route,
                            id: request.wire_id,
                            value: request.value(),
                        });
                        // A missing ack is recovered by retrying the same request ID.
                        request.ack_due = false;
                    }
                }
                slot.expire_outbound(now);
                if let Some(request) = &mut slot.outbound {
                    if request.retry_at <= now {
                        prepared[index * 2 + 1] = Some(Prepared {
                            kind: Kind::AudioRouteRequest,
                            route,
                            id: request.id,
                            value: request.intent as u8,
                        });
                        request.retry_at = now
                            + if request.received {
                                CONSENT_POLL
                            } else {
                                RETRY
                            };
                    }
                }
            }
        }
        for prepared in prepared.into_iter().flatten() {
            // Rebinding or replacing a request can invalidate the rest of a batch
            // while an earlier send waits. Admit each message separately, then
            // release the lock before socket I/O. A completion never mutates state.
            let current = prepared.current(&self.data.lock().unwrap(), epoch);
            if current {
                send(
                    prepared.kind,
                    &packet(prepared.id, prepared.route, prepared.value),
                );
            }
        }
    }

    pub(crate) fn wait_time(&self, now: Instant) -> Duration {
        Self::wait_time_for(&self.data.lock().unwrap(), now)
    }

    pub(crate) fn try_wait_time(&self, now: Instant) -> Option<Duration> {
        let data = self.data.try_lock().ok()?;
        Some(Self::wait_time_for(&data, now))
    }

    fn wait_time_for(data: &RouteData, now: Instant) -> Duration {
        let mut wait = TIMEOUT;
        for slot in &data.routes {
            if let Some(request) = &slot.inbound {
                if request.ack_due {
                    return Duration::ZERO;
                }
                if request.result.is_none() {
                    wait = wait.min(request.deadline.saturating_duration_since(now));
                }
            }
            if let Some(request) = &slot.outbound {
                wait = wait.min(
                    request
                        .retry_at
                        .min(request.deadline)
                        .saturating_duration_since(now),
                );
            }
        }
        wait
    }
}

impl RouteSlot {
    fn expire_outbound(&mut self, now: Instant) {
        if self
            .outbound
            .as_ref()
            .is_some_and(|request| now >= request.deadline)
        {
            self.outbound = None;
            self.status = AudioRouteStatus::TimedOut;
        }
    }

    fn ingest_ack(&mut self, id: u64, value: u8, now: Instant) {
        self.expire_outbound(now);
        let Some(request) = self.outbound.as_mut().filter(|request| request.id == id) else {
            return;
        };
        if value == 0 {
            request.received = true;
            request.retry_at = now + CONSENT_POLL;
        } else {
            self.outbound = None;
            self.status = if value == 1 {
                AudioRouteStatus::Applied
            } else {
                AudioRouteStatus::Rejected
            };
        }
    }
}

impl RouteData {
    fn has_pending_request(&self, request_id: u64, now: Instant) -> bool {
        self.routes.iter().any(|slot| {
            slot.inbound.as_ref().is_some_and(|request| {
                request.request.request_id == request_id
                    && request.delivered
                    && request.result.is_none()
                    && now < request.deadline
            })
        })
    }

    fn id(&mut self) -> io::Result<u64> {
        self.next_id = self
            .next_id
            .checked_add(1)
            .ok_or_else(|| io::Error::other("Audio route request IDs exhausted"))?;
        Ok(self.next_id)
    }

    fn ingest_request(
        &mut self,
        id: u64,
        route: AudioRoute,
        intent: AudioRouteIntent,
        now: Instant,
    ) -> Incoming {
        if let Some(request) = &mut self.routes[route as usize].inbound {
            if id <= request.wire_id {
                if id == request.wire_id && intent == request.request.intent {
                    request.ack_due = true;
                    return Incoming::Duplicate;
                }
                return Incoming::Ignored;
            }
        }
        let Ok(request_id) = self.id() else {
            return Incoming::Ignored;
        };
        self.routes[route as usize].inbound = Some(Inbound {
            wire_id: id,
            request: AudioRouteRequest {
                request_id,
                route,
                intent,
            },
            deadline: now + TIMEOUT,
            delivered: false,
            result: None,
            ack_due: true,
        });
        Incoming::New
    }
}

enum Incoming {
    Ignored,
    Duplicate,
    New,
}

fn packet(id: u64, route: AudioRoute, value: u8) -> [u8; MESSAGE_BYTES] {
    let mut bytes = [0; MESSAGE_BYTES];
    bytes[..8].copy_from_slice(&id.to_le_bytes());
    bytes[8] = route as u8;
    bytes[9] = value;
    bytes
}

#[cfg(test)]
mod return_ack_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::mpsc, thread};

    const EPOCH: [u8; 16] = [1; 16];
    const NEXT: [u8; 16] = [2; 16];

    fn frames(state: &RouteState, now: Instant) -> Vec<(Kind, Vec<u8>)> {
        let mut output = Vec::new();
        state.transmit(EPOCH, now, |kind, body| {
            output.push((kind, body.to_vec()));
            true
        });
        output
    }

    fn transfer(sender: &RouteState, receiver: &RouteState, now: Instant) {
        for (kind, body) in frames(sender, now) {
            receiver.receive(EPOCH, kind, &body, now);
        }
    }

    fn watch(state: &Arc<RouteState>, now: Instant) -> mpsc::Receiver<()> {
        let (send, receive) = mpsc::channel();
        let weak = Arc::downgrade(state);
        state.set_wake(
            Arc::new(move || {
                let state = weak.upgrade().unwrap();
                assert!(state.data.try_lock().is_ok(), "wake held the route mutex");
                send.send(()).unwrap();
            }),
            now,
        );
        receive
    }

    #[test]
    fn route_wake_tracks_new_requests_and_their_current_epoch() {
        let now = Instant::now();
        let state = Arc::new(RouteState::default());
        state.bind_peer(Some(EPOCH));
        let enable = packet(1, AudioRoute::Receive, 1);
        let disable = packet(2, AudioRoute::Receive, 0);
        assert!(state.receive(EPOCH, Kind::AudioRouteRequest, &enable, now));
        // An incoming request may already exist when the daemon installs its hint.
        let wake = watch(&state, now);
        assert_eq!(wake.try_iter().count(), 1);
        let first = state.take(now).pop().unwrap();
        // The duplicate still warrants a wire receipt, without a second app wake.
        assert!(state.receive(EPOCH, Kind::AudioRouteRequest, &enable, now));
        assert!(!state.receive(NEXT, Kind::AudioRouteRequest, &disable, now));
        assert_eq!(wake.try_iter().count(), 0);
        assert!(state.receive(EPOCH, Kind::AudioRouteRequest, &disable, now));
        assert_eq!(wake.try_iter().count(), 1);
        assert!(!state.complete(first.request_id, AudioRouteResult::Applied, now));
        assert!(state.bind_peer(None));
        assert!(state.take(now).is_empty());
        assert!(state.bind_peer(Some(EPOCH)));
        state.wake_observer();
        assert_eq!(wake.try_iter().count(), 1);
        let second = state.take(now).pop().unwrap();
        assert_eq!(second.intent, AudioRouteIntent::StopLive);
        assert!(state.bind_peer(Some(NEXT)));
        assert!(!state.is_current(second.request_id, now));
        assert!(!state.receive(EPOCH, Kind::AudioRouteRequest, &disable, now));
        assert!(state.take(now).is_empty());
        assert_eq!(wake.try_iter().count(), 0);
    }

    #[test]
    fn route_wake_reports_matching_terminal_results_once() {
        let now = Instant::now();
        let state = Arc::new(RouteState::default());
        state.bind_peer(Some(EPOCH));
        let wake = watch(&state, now);
        for (id, result) in [(1, 1), (2, 2)] {
            state
                .request(AudioRoute::Receive, AudioRouteIntent::StartLive, now)
                .unwrap();
            let receipt = packet(id, AudioRoute::Receive, 0);
            let outcome = packet(id, AudioRoute::Receive, result);
            assert!(!state.receive(EPOCH, Kind::AudioRouteAck, &receipt, now));
            assert!(!state.receive(NEXT, Kind::AudioRouteAck, &outcome, now));
            assert_eq!(wake.try_iter().count(), 0);
            assert!(!state.receive(EPOCH, Kind::AudioRouteAck, &outcome, now));
            assert!(!state.receive(EPOCH, Kind::AudioRouteAck, &outcome, now));
            assert_eq!(wake.try_iter().count(), 1);
        }
        let replacement = watch(&state, now);
        assert_eq!(replacement.try_iter().count(), 1);
        assert_eq!(wake.try_iter().count(), 0);
    }

    // The first send stays in flight until another thread has inspected the
    // mutex and, if admitted, exercised the public state operations. Old code
    // fails the admission check without deadlocking this regression fixture.
    fn failed_send_with_change(
        state: &RouteState,
        now: Instant,
        change: impl FnOnce(&RouteState) + Send,
    ) -> (Vec<(Kind, Vec<u8>)>, bool) {
        thread::scope(|scope| {
            let (started, start) = mpsc::channel();
            let (finished, finish) = mpsc::channel();
            let update = scope.spawn(move || {
                if start.recv().is_err() {
                    return;
                }
                let admitted = state.data.try_lock().is_ok();
                if admitted {
                    change(state);
                }
                finished.send(admitted).unwrap();
            });
            let mut sent = Vec::new();
            let mut admitted = false;
            state.transmit(EPOCH, now, |kind, body| {
                sent.push((kind, body.to_vec()));
                if sent.len() == 1 {
                    started.send(()).unwrap();
                    admitted = finish.recv().unwrap();
                }
                false
            });
            drop(started);
            update.join().unwrap();
            (sent, admitted)
        })
    }

    #[test]
    fn blocked_failed_send_keeps_route_state_available_and_new_ack_due() {
        let now = Instant::now();
        let state = RouteState::default();
        state.bind_peer(Some(EPOCH));
        let incoming = packet(10, AudioRoute::Send, 1);
        assert!(state.receive(EPOCH, Kind::AudioRouteRequest, &incoming, now));
        state
            .request(AudioRoute::Receive, AudioRouteIntent::StartLive, now)
            .unwrap();
        let (sent, admitted) = failed_send_with_change(&state, now, |state| {
            assert_eq!(
                state.status(AudioRoute::Receive, now),
                AudioRouteStatus::Pending
            );
            // A duplicate requests a fresh ack while its earlier ack is still
            // in flight. The failed completion must not clear this new work.
            assert!(state.receive(EPOCH, Kind::AudioRouteRequest, &incoming, now));
        });
        assert!(admitted, "socket I/O held the route-state mutex");
        assert_eq!(sent.len(), 2);
        assert_eq!(
            sent[0],
            (
                Kind::AudioRouteAck,
                packet(10, AudioRoute::Send, 0).to_vec()
            )
        );
        let ack = frames(&state, now);
        assert_eq!(
            ack,
            vec![(
                Kind::AudioRouteAck,
                packet(10, AudioRoute::Send, 0).to_vec()
            )]
        );
        assert!(frames(&state, now + RETRY - Duration::from_nanos(1)).is_empty());
        assert_eq!(frames(&state, now + RETRY), vec![sent[1].clone()]);
    }

    #[test]
    fn new_epoch_during_send_suppresses_unsent_batch_and_preserves_new_work() {
        let now = Instant::now();
        let state = RouteState::default();
        state.bind_peer(Some(EPOCH));
        for route in [AudioRoute::Send, AudioRoute::Receive] {
            assert!(state.receive(EPOCH, Kind::AudioRouteRequest, &packet(10, route, 1), now));
            state
                .request(route, AudioRouteIntent::StartLive, now)
                .unwrap();
        }
        let (sent, admitted) = failed_send_with_change(&state, now, |state| {
            state.bind_peer(Some(NEXT));
            state
                .request(AudioRoute::Send, AudioRouteIntent::StopLive, now)
                .unwrap();
            assert!(state.receive(
                NEXT,
                Kind::AudioRouteRequest,
                &packet(20, AudioRoute::Receive, 0),
                now,
            ));
        });
        assert!(admitted, "rebind waited for socket I/O");
        assert_eq!(sent.len(), 1, "unadmitted old-epoch frames escaped");
        let mut fresh = Vec::new();
        state.transmit(NEXT, now, |kind, body| {
            fresh.push((kind, body.to_vec()));
            true
        });
        assert_eq!(fresh.len(), 2);
        assert_eq!(fresh[0].0, Kind::AudioRouteRequest);
        assert_eq!(fresh[0].1[8..], [AudioRoute::Send as u8, 0]);
        assert_eq!(
            fresh[1],
            (
                Kind::AudioRouteAck,
                packet(20, AudioRoute::Receive, 0).to_vec()
            )
        );
    }

    #[test]
    fn replacement_and_completed_consent_suppress_old_unadmitted_values() {
        let now = Instant::now();
        let state = RouteState::default();
        state.bind_peer(Some(EPOCH));
        state
            .request(AudioRoute::Send, AudioRouteIntent::StartLive, now)
            .unwrap();
        assert!(state.receive(
            EPOCH,
            Kind::AudioRouteRequest,
            &packet(10, AudioRoute::Receive, 1),
            now,
        ));
        let received = state.take(now).pop().unwrap();
        state
            .request(AudioRoute::Receive, AudioRouteIntent::StartLive, now)
            .unwrap();
        let (sent, admitted) = failed_send_with_change(&state, now, |state| {
            assert!(state.complete(received.request_id, AudioRouteResult::Applied, now));
            state
                .request(AudioRoute::Receive, AudioRouteIntent::StopLive, now)
                .unwrap();
        });
        assert!(admitted);
        assert_eq!(sent.len(), 1);
        let fresh = frames(&state, now);
        assert_eq!(fresh.len(), 2);
        assert_eq!(
            fresh[0],
            (
                Kind::AudioRouteAck,
                packet(10, AudioRoute::Receive, 1).to_vec()
            )
        );
        assert_eq!(fresh[1].0, Kind::AudioRouteRequest);
        assert_eq!(fresh[1].1[8..], [AudioRoute::Receive as u8, 0]);
    }

    #[test]
    fn same_epoch_rebind_keeps_the_original_four_message_order() {
        let now = Instant::now();
        let state = RouteState::default();
        state.bind_peer(Some(EPOCH));
        for route in [AudioRoute::Send, AudioRoute::Receive] {
            assert!(state.receive(EPOCH, Kind::AudioRouteRequest, &packet(10, route, 1), now));
            state
                .request(route, AudioRouteIntent::StartLive, now)
                .unwrap();
        }
        let (sent, admitted) = failed_send_with_change(&state, now, |state| {
            state.bind_peer(None);
            state.bind_peer(Some(EPOCH));
        });
        assert!(admitted);
        assert_eq!(sent.len(), 4);
        for (index, route) in [AudioRoute::Send, AudioRoute::Receive]
            .into_iter()
            .enumerate()
        {
            assert_eq!(
                sent[index * 2],
                (Kind::AudioRouteAck, packet(10, route, 0).to_vec())
            );
            assert_eq!(sent[index * 2 + 1].0, Kind::AudioRouteRequest);
            assert_eq!(sent[index * 2 + 1].1[8..], [route as u8, 1]);
        }
        assert!(frames(&state, now).is_empty());
        assert_eq!(
            frames(&state, now + RETRY),
            vec![sent[1].clone(), sent[3].clone()]
        );
    }

    #[test]
    fn keeps_consent_pending_and_retries_a_lost_result_after_reconnect() {
        let start = Instant::now();
        let sender = RouteState::default();
        let receiver = RouteState::default();
        assert_eq!(
            sender
                .request(AudioRoute::Send, AudioRouteIntent::RememberOn, start)
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotConnected,
        );
        sender.bind_peer(Some(EPOCH));
        receiver.bind_peer(Some(EPOCH));
        sender
            .request(AudioRoute::Send, AudioRouteIntent::RememberOn, start)
            .unwrap();
        let original = frames(&sender, start); // lost before first retry
        let [(kind, body)] = original.as_slice() else {
            panic!("expected one initial Send request");
        };
        assert_eq!(*kind, Kind::AudioRouteRequest);
        assert_eq!(
            body[8..],
            [AudioRoute::Send as u8, AudioRouteIntent::RememberOn as u8]
        );

        let retry = start + RETRY;
        let retry_frames = frames(&sender, retry);
        assert_eq!(retry_frames, original);
        assert!(receiver.receive(EPOCH, *kind, body, retry));
        transfer(&receiver, &sender, retry);
        assert_eq!(
            sender.status(AudioRoute::Send, retry),
            AudioRouteStatus::Pending
        );
        assert!(frames(&sender, retry + RETRY).is_empty());

        let requests = receiver.take(retry);
        let [request] = requests.as_slice() else {
            panic!("expected one Send request");
        };
        assert_eq!(request.route, AudioRoute::Send);
        assert_eq!(request.intent, AudioRouteIntent::RememberOn);
        assert!(receiver.is_current(request.request_id, retry));

        let awaiting_consent = retry + CONSENT_POLL;
        transfer(&sender, &receiver, awaiting_consent);
        transfer(&receiver, &sender, awaiting_consent);
        assert!(receiver.take(awaiting_consent).is_empty());
        assert!(receiver.is_current(request.request_id, awaiting_consent));
        assert!(receiver.complete(
            request.request_id,
            AudioRouteResult::Applied,
            awaiting_consent
        ));
        assert_eq!(frames(&receiver, awaiting_consent).len(), 1); // lost result

        receiver.bind_peer(None);
        assert!(!receiver.is_current(request.request_id, awaiting_consent));
        receiver.bind_peer(Some(EPOCH));
        let resumed = awaiting_consent + CONSENT_POLL;
        transfer(&sender, &receiver, resumed);
        assert!(receiver.take(resumed).is_empty());
        transfer(&receiver, &sender, resumed);
        assert_eq!(
            sender.status(AudioRoute::Send, resumed),
            AudioRouteStatus::Applied
        );
        assert!(frames(&sender, resumed + RETRY).is_empty());
    }

    #[test]
    fn delivered_consent_stays_pending_but_cannot_be_used_during_an_outage() {
        let now = Instant::now();
        let state = RouteState::default();
        state.bind_peer(Some(EPOCH));
        let message = packet(1, AudioRoute::Send, 1);
        assert!(state.receive(EPOCH, Kind::AudioRouteRequest, &message, now));
        let request = state.take(now).pop().unwrap();
        state.bind_peer(None);
        assert!(state.is_pending(request.request_id, now));
        assert!(!state.is_current(request.request_id, now));
        assert!(!state.complete(request.request_id, AudioRouteResult::Applied, now));
        assert!(!state.is_pending(request.request_id, now + TIMEOUT));

        state.bind_peer(Some(EPOCH));
        assert!(state.take(now).is_empty());
        assert!(state.is_current(request.request_id, now));
        state.bind_peer(Some(NEXT));
        assert!(!state.is_pending(request.request_id, now));
    }

    #[test]
    fn superseded_consent_and_older_datagrams_cannot_restore_a_route() {
        let now = Instant::now();
        let state = RouteState::default();
        state.bind_peer(Some(EPOCH));
        let start = packet(2, AudioRoute::Send, 1);
        assert!(state.receive(EPOCH, Kind::AudioRouteRequest, &start, now));
        let first = state.take(now).pop().unwrap();

        let stop = packet(4, AudioRoute::Send, 0);
        assert!(state.receive(EPOCH, Kind::AudioRouteRequest, &stop, now));
        assert!(!state.receive(EPOCH, Kind::AudioRouteRequest, &start, now));
        assert!(!state.is_current(first.request_id, now));
        assert!(!state.complete(first.request_id, AudioRouteResult::Applied, now));

        // The Receive channel has its own generation and may arrive out of order.
        let receive = packet(3, AudioRoute::Receive, 1);
        assert!(state.receive(EPOCH, Kind::AudioRouteRequest, &receive, now));
        let requests = state.take(now);
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].route, AudioRoute::Send);
        assert_eq!(requests[0].intent, AudioRouteIntent::StopLive);
        assert_eq!(requests[1].route, AudioRoute::Receive);
        assert_eq!(requests[1].intent, AudioRouteIntent::StartLive);
        assert!(state.take(now).is_empty());
    }

    #[test]
    fn new_epoch_retires_pending_requests_and_consent_expires() {
        let now = Instant::now();
        let state = RouteState::default();
        state.bind_peer(Some(EPOCH));
        state
            .request(AudioRoute::Receive, AudioRouteIntent::StartLive, now)
            .unwrap();
        let message = packet(5, AudioRoute::Send, 1);
        assert!(state.receive(EPOCH, Kind::AudioRouteRequest, &message, now));
        let before_rebind = state.take(now).pop().unwrap();
        state.bind_peer(Some(NEXT));
        assert_eq!(
            state.status(AudioRoute::Receive, now),
            AudioRouteStatus::Disconnected,
        );
        assert!(!state.is_current(before_rebind.request_id, now));

        assert!(state.receive(NEXT, Kind::AudioRouteRequest, &message, now));
        let after_rebind = state.take(now).pop().unwrap();
        assert_ne!(before_rebind.request_id, after_rebind.request_id);
        assert!(!state.complete(before_rebind.request_id, AudioRouteResult::Applied, now));
        assert!(!state.is_current(after_rebind.request_id, now + TIMEOUT));
        state
            .request(AudioRoute::Receive, AudioRouteIntent::StartLive, now)
            .unwrap();
        assert_eq!(
            state.status(AudioRoute::Receive, now + TIMEOUT),
            AudioRouteStatus::TimedOut,
        );
    }
}
