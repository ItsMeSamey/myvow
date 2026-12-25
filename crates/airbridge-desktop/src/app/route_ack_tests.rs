mod async_route_ack_tests {
    use super::*;

    // Keeping both native sessions alive preserves the peer epoch. The fixture
    // only relays datagrams between its two private loopback endpoints.
    struct TestLink {
        socket: UdpSocket,
        desktop: SocketAddr,
        phone: SocketAddr,
    }

    impl TestLink {
        fn until(&self, forward: bool, phase: &str, mut done: impl FnMut() -> bool) {
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut packet = [0; 4096];
            loop {
                loop {
                    match self.socket.recv_from(&mut packet) {
                        Ok((size, from)) => {
                            let to = if from == self.desktop {
                                self.phone
                            } else {
                                assert_eq!(from, self.phone);
                                self.desktop
                            };
                            if forward {
                                self.socket.send_to(&packet[..size], to).unwrap();
                            }
                        }
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                        Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                        Err(error) => panic!("Loopback session failed: {error}"),
                    }
                }
                if done() {
                    return;
                }
                assert!(Instant::now() < deadline, "Timed out during {phase}");
                thread::sleep(Duration::from_millis(2));
            }
        }
    }

    fn paired() -> (TestLink, Arc<Session>, Session, PairingKey) {
        let socket = UdpSocket::bind(LOOPBACK).unwrap();
        socket.set_nonblocking(true).unwrap();
        let key = PairingKey::generate().unwrap();
        let desktop = Arc::new(
            Session::start(Config {
                bind: LOOPBACK,
                mode: Mode::Host,
                key: key.clone(),
            })
            .unwrap(),
        );
        let phone = Session::start(Config {
            bind: LOOPBACK,
            mode: Mode::Join(socket.local_addr().unwrap()),
            key: key.clone(),
        })
        .unwrap();
        let link = TestLink {
            socket,
            desktop: desktop.local_addr(),
            phone: phone.local_addr(),
        };
        link.until(true, "pairing", || {
            desktop.stats().peer.is_some() && phone.stats().peer.is_some()
        });
        (link, desktop, phone, key)
    }

    fn control_engine(desktop: &Arc<Session>) -> Engine {
        // Keep a connected UI snapshot across a native outage, without
        // starting media observers, workers or physical audio devices.
        let peer = Peer {
            id: TEST_PREFERENCE_PEER_ID.into(),
            name: "Fixture phone".into(),
            kind: PeerKind::Android,
        };
        let mut app = Engine {
            desired: Some(ConnectionIntent::new(
                "test-link".into(),
                peer.clone(),
                true,
                true,
            )),
            ..Engine::default()
        };
        let mut view = seek_snapshot("same-session", None).live.unwrap();
        view.id = "test-link".into();
        view.peer = Some(peer);
        view.stats = desktop.stats();
        app.live = Some(AudioLink {
            view,
            diagnostics: AudioDiagnostics::default(),
            worker_retry_at: None,
            last_drop_report: None,
            worker: None,
            route_problem: None,
            route: Route::default(),
            _media: None,
            remote_players: Default::default(),
            media_presentation: Default::default(),
            media_peer_revision: None,
            session: Arc::clone(desktop),
            connection_deadline: Instant::now(),
            has_connected: true,
            audio_route_synced: true,
            route_acks: [None; 2],
            deferred_routes: [None; 2],
            soft_recovery_deadline: None,
        });
        app
    }

    #[test]
    fn worker_restart_respects_an_intervening_pause() {
        let (_link, desktop, _phone, _key) = paired();
        let mut engine = control_engine(&desktop);
        let now = Instant::now();
        let retry = now + WORKER_RETRY;
        engine.live.as_mut().unwrap().worker_retry_at = Some(retry);
        engine.poll_link(now);
        assert!(engine.live.as_ref().unwrap().worker.is_none());
        engine.state.direction = Direction::Paused;
        engine.poll_link(retry);
        let live = engine.live.as_ref().unwrap();
        assert!(live.worker.is_some());
        assert!(live.worker_retry_at.is_none());
        assert!(live.route.capture.is_none() && live.route.playback.is_none());
    }

    #[test]
    fn delivered_route_results_survive_a_same_session_outage_without_redelivery() {
        let (link, desktop, phone, _) = paired();
        phone
            .request_audio_route(AudioRoute::Receive, AudioRouteIntent::RememberOn)
            .unwrap();
        phone
            .request_audio_route(AudioRoute::Send, AudioRouteIntent::RememberOff)
            .unwrap();
        let mut ids = [None; 2];
        link.until(true, "delivery", || {
            for request in desktop.take_audio_route_requests() {
                assert_eq!(
                    request.intent.enabled(),
                    request.route == AudioRoute::Receive
                );
                assert!(ids[route_index(request.route)]
                    .replace(request.request_id)
                    .is_none());
            }
            ids.iter().all(Option::is_some)
        });
        let opening_id = ids[route_index(AudioRoute::Receive)].unwrap();
        let disabled_id = ids[route_index(AudioRoute::Send)].unwrap();

        let mut app = control_engine(&desktop);
        app.live.as_mut().unwrap().route_acks[route_index(AudioRoute::Receive)] =
            Some(PendingRouteAck {
                request_id: opening_id,
                result: None,
            });
        link.until(false, "native link expiry", || {
            desktop.stats().peer.is_none() && phone.stats().peer.is_none()
        });
        assert!(app.live.as_ref().unwrap().view.stats.peer.is_some());
        for id in [opening_id, disabled_id] {
            assert!(!desktop.is_audio_route_request_current(id));
            assert!(desktop.is_audio_route_request_pending(id));
        }

        // One result was waiting for a worker. The independent disable
        // acquired a definite outcome while its original request was offline.
        app.finish_peer_route(disabled_id, AudioRoute::Send, false, true);
        app.live.as_mut().unwrap().complete_route_acks();
        assert!(app
            .live
            .as_ref()
            .unwrap()
            .route_acks
            .iter()
            .all(Option::is_some));

        link.until(true, "same-session authentication", || {
            desktop.is_audio_route_request_current(opening_id)
                && desktop.is_audio_route_request_current(disabled_id)
        });
        link.until(true, "saved terminal results", || {
            assert!(desktop.take_audio_route_requests().is_empty());
            app.live.as_mut().unwrap().complete_route_acks();
            // No local output can open; the already completed disable
            // must keep its separate Applied result.
            phone.audio_route_status(AudioRoute::Receive) == AudioRouteStatus::Rejected
                && phone.audio_route_status(AudioRoute::Send) == AudioRouteStatus::Applied
        });
        assert!(app
            .live
            .as_ref()
            .unwrap()
            .route_acks
            .iter()
            .all(Option::is_none));
    }
    #[test]
    fn a_delivered_unapplied_edit_resumes_only_for_its_original_epoch() {
        for replace_phone in [false, true] {
            let (mut link, desktop, mut phone, key) = paired();
            let mut app = control_engine(&desktop);
            app.state.direction = Direction::Receive;
            let prompt = if replace_phone {
                None
            } else {
                phone
                    .request_audio_route(AudioRoute::Send, AudioRouteIntent::RememberOn)
                    .unwrap();
                link.until(true, "show capture consent", || {
                    app.poll_peer_audio(Instant::now());
                    app.state.capture_request.is_some()
                });
                Some(app.state.capture_request.clone().unwrap())
            };
            phone
                .request_audio_route(AudioRoute::Receive, AudioRouteIntent::RememberOff)
                .unwrap();
            let slot = route_index(AudioRoute::Receive);
            // The request was handed to the frontend, but native connectivity
            // disappeared before it could be checked and applied.
            link.until(true, "deliver edit", || {
                let request = desktop.take_audio_route_requests().pop();
                if let Some(request) = request {
                    app.live.as_mut().unwrap().deferred_routes[slot] = Some(request);
                    return true;
                }
                false
            });
            link.until(false, "lose native binding", || {
                desktop.stats().peer.is_none() && phone.stats().peer.is_none()
            });
            app.poll_peer_audio(Instant::now());
            assert_eq!(app.state.direction, Direction::Receive);
            assert!(app.live.as_ref().unwrap().deferred_routes[slot].is_some());
            if let Some(prompt) = prompt {
                assert!(desktop.is_audio_route_request_pending(prompt.request_id));
                assert!(!desktop.is_audio_route_request_current(prompt.request_id));
                app.apply(DaemonCommand::SetPeerSend {
                    peer_id: TEST_PREFERENCE_PEER_ID.into(),
                    enabled: false,
                })
                .unwrap();
                assert!(app.state.capture_request.is_none());
                assert_eq!(app.state.direction, Direction::Receive);
            }

            if replace_phone {
                // A new native session using the same key has a new epoch. Drop
                // the old sender and drain any final local datagrams before
                // the new sender is made visible to the desktop.
                drop(phone);
                link.until(false, "drain previous sender", || true);
                phone = Session::start(Config {
                    bind: LOOPBACK,
                    mode: Mode::Join(link.socket.local_addr().unwrap()),
                    key,
                })
                .unwrap();
                link.phone = phone.local_addr();
            }
            link.until(true, "authenticate returning sender", || {
                desktop.stats().peer.is_some() && phone.stats().peer.is_some()
            });
            link.until(true, "resolve deferred edit", || {
                assert!(desktop.take_audio_route_requests().is_empty());
                app.poll_peer_audio(Instant::now());
                app.live.as_ref().unwrap().deferred_routes[slot].is_none()
                    && (replace_phone
                        || phone.audio_route_status(AudioRoute::Receive)
                            == AudioRouteStatus::Applied
                            && phone.audio_route_status(AudioRoute::Send)
                                == AudioRouteStatus::Rejected)
            });
            if replace_phone {
                assert_eq!(app.state.direction, Direction::Receive);
                assert_eq!(
                    phone.audio_route_status(AudioRoute::Receive),
                    AudioRouteStatus::Idle
                );
            } else {
                assert_eq!(app.state.direction, Direction::Paused);
                assert_eq!(
                    app.peer_directions.get(TEST_PREFERENCE_PEER_ID).direction,
                    Direction::Paused
                );
            }
            assert!(app.state.capture_request.is_none());
        }
    }
}
