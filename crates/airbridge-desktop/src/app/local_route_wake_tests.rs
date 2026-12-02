mod local_route_wake_tests {
    use super::*;
    use crate::wake::Wake;

    fn wait_for<T>(mut observe: impl FnMut() -> Option<T>) -> T {
        let deadline = Instant::now() + Duration::from_secs(4);
        loop {
            if let Some(value) = observe() {
                return value;
            }
            assert!(Instant::now() < deadline, "loopback route event timed out");
            thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn disabling_receive_wakes_the_daemon_and_requests_peer_send_off_before_its_next_tick() {
        let mut engine = Engine {
            state: DaemonSnapshot {
                direction: Direction::Receive,
                ..Default::default()
            },
            ..Engine::default()
        };
        let key = PairingKey::generate().unwrap();
        let address = start_host(&mut engine, key.clone());
        let live = engine.live.as_mut().unwrap();
        live._media = None;
        let host = Arc::clone(&live.session);
        engine.desired = Some(ConnectionIntent::new(
            live.view.id.clone(),
            live.view.peer.clone().unwrap(),
            true,
            false,
        ));
        let peer = Session::start(Config {
            bind: LOOPBACK,
            mode: Mode::Join(address),
            key,
        })
        .unwrap();
        wait_for(|| (host.stats().peer.is_some() && peer.stats().peer.is_some()).then_some(()));
        engine.poll_link(Instant::now());

        let mut previous_id = None;
        // An explicit off command must reach the peer even when our own route is already off.
        for before in [Direction::Receive, Direction::Paused] {
            assert_eq!(engine.state.direction, before);
            // Isolate the local command wake from transport and worker startup notifications.
            let (wake, mut input) = Wake::pair().unwrap();
            engine.control_wake = Some(wake);
            engine
                .apply(DaemonCommand::SetPeerReceive {
                    peer_id: TEST_PREFERENCE_PEER_ID.into(),
                    enabled: false,
                })
                .unwrap();
            assert_eq!(engine.state.direction, Direction::Paused);
            assert_eq!(input.read(&mut [0]).expect("local route command wake"), 1);
            engine.handle_control_wake();
            engine.handle_control_wake();

            let request = wait_for(|| {
                let mut requests = peer.take_audio_route_requests();
                assert!(requests.len() <= 1);
                requests.pop()
            });
            assert_eq!(request.route, AudioRoute::Send);
            assert_eq!(request.intent, AudioRouteIntent::RememberOff);
            assert_ne!(previous_id, Some(request.request_id));
            previous_id = Some(request.request_id);
            peer.complete_audio_route_request(request.request_id, AudioRouteResult::Applied);
            wait_for(|| {
                (host.audio_route_status(AudioRoute::Send) == AudioRouteStatus::Applied)
                    .then_some(())
            });
            engine.handle_control_wake();
            assert_eq!(
                host.audio_route_status(AudioRoute::Send),
                AudioRouteStatus::Applied
            );
            assert!(peer.take_audio_route_requests().is_empty());
        }
    }
}
