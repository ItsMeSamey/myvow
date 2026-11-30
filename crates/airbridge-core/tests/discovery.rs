use airbridge_core::discovery::{Device, DeviceKind, Discovery, DiscoveryConfig, Event, Offer};
use airbridge_core::{Config, Mode, Session, CHANNELS, SAMPLE_RATE};
use mdns_sd::{ServiceDaemon, ServiceEvent};
use std::io::ErrorKind;
use std::net::{Ipv4Addr, UdpSocket};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const WAIT: Duration = Duration::from_secs(8);

fn wait_for<T>(timeout: Duration, description: &str, mut check: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(result) = check() {
            return result;
        }
        assert!(
            Instant::now() < deadline,
            "Timed out waiting for {description}"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

fn find_peer(discovery: &Discovery, name: &str) -> Device {
    wait_for(WAIT, "peer advertisement", || {
        discovery
            .devices()
            .into_iter()
            .find(|peer| peer.name == name)
    })
}

fn wait_for_event<T>(
    discovery: &Discovery,
    timeout: Duration,
    description: &str,
    mut select: impl FnMut(Event) -> Option<T>,
) -> T {
    wait_for(timeout, description, || {
        discovery.poll().into_iter().find_map(&mut select)
    })
}

fn offer(sender: &Discovery, recipient: &Discovery, from: &Device, to: &Device) -> String {
    incoming_offer(sender, recipient, from, to).id
}

fn incoming_offer(sender: &Discovery, recipient: &Discovery, from: &Device, to: &Device) -> Offer {
    let id = sender.offer(&to.id).expect("send connection request");
    let incoming = wait_for_event(recipient, WAIT, "incoming offer", |event| match event {
        Event::Incoming(offer) if offer.id == id => Some(offer),
        _ => None,
    });
    assert_eq!(incoming.device.id, from.id);
    assert_eq!(incoming.device.name, from.name);
    assert_eq!(incoming.device.kind, from.kind);
    assert!(!incoming.recovering, "manual requests must remain distinct");
    assert!(!sender
        .poll()
        .into_iter()
        .chain(recipient.poll())
        .any(|event| matches!(event, Event::Connected { .. })));
    incoming
}

fn connected(discovery: &Discovery, offer_id: &str, expected_peer: &Device) -> (Config, UdpSocket) {
    wait_for_event(
        discovery,
        WAIT,
        "accepted connection",
        |event| match event {
            Event::Connected {
                id,
                device,
                config,
                socket,
            } if id == offer_id => {
                assert_eq!(device.id, expected_peer.id);
                assert_eq!(device.name, expected_peer.name);
                assert_eq!(device.kind, expected_peer.kind);
                assert_eq!(config.bind, socket.local_addr().unwrap());
                Some((config, socket))
            }
            Event::Failed { id, message, .. } if id == offer_id => {
                panic!("Accepted offer failed: {message}");
            }
            _ => None,
        },
    )
}

fn transfer_audio(sender: &Session, recipient: &Session, frequency: f32) {
    let frames = SAMPLE_RATE as usize / 100;
    let samples: Vec<i16> = (0..frames)
        .flat_map(|i| {
            let phase = i as f32 * std::f32::consts::TAU * frequency / SAMPLE_RATE as f32;
            [(phase.sin() * 12000.0) as i16; CHANNELS]
        })
        .collect();
    for count in 1..=2 {
        assert_eq!(sender.push_capture(&samples), samples.len());
        wait_for(WAIT, "authenticated LC3 packet", || {
            (recipient.stats().received_packets >= count).then_some(())
        });
    }
    let mut received = vec![0; samples.len() * 2];
    wait_for(WAIT, "decoded audio in playback queue", || {
        (recipient.stats().queued_frames >= frames * 2).then_some(())
    });
    assert_eq!(recipient.pull_playback(&mut received), received.len());
    assert!(received.iter().any(|s| s.unsigned_abs() > 1000));
}

fn discovered_pair(desktop_port: u16, android_port: u16) -> (Discovery, Discovery, Device, Device) {
    let suffix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let name = format!("Smoke {} {suffix:x}", std::process::id());

    let desktop = Discovery::start_with_kind(
        DiscoveryConfig {
            name: name.clone(),
            audio_port: desktop_port,
            prefer_host: false,
        },
        DeviceKind::Desktop,
    )
    .expect("start desktop discovery");
    let android = Discovery::start_with_kind(
        DiscoveryConfig {
            name: name.clone(),
            audio_port: android_port,
            prefer_host: true,
        },
        DeviceKind::Android,
    )
    .expect("start Android discovery");

    let android_peer = find_peer(&desktop, &name);
    let desktop_peer = find_peer(&android, &name);
    assert_ne!(android_peer.id, desktop_peer.id);
    assert_eq!(android_peer.kind, DeviceKind::Android);
    assert_eq!(desktop_peer.kind, DeviceKind::Desktop);

    (desktop, android, desktop_peer, android_peer)
}

#[test]
#[ignore = "requires IPv4 multicast loopback on the default network interface"]
fn discovery_offer_lifecycle() {
    let (desktop, android, desktop_peer, android_peer) = discovered_pair(49760, 49760);
    let declined = offer(&desktop, &android, &desktop_peer, &android_peer);
    android.decline(&declined).expect("decline incoming offer");
    wait_for_event(
        &desktop,
        WAIT,
        "decline on the sender",
        |event| match event {
            Event::Declined { id, device } if id == declined => {
                assert_eq!(device.id, android_peer.id);
                Some(())
            }
            Event::Connected { id, .. } if id == declined => panic!("Declined offer connected"),
            _ => None,
        },
    );

    let canceled = offer(&desktop, &android, &desktop_peer, &android_peer);
    desktop.cancel(&canceled).expect("cancel outbound offer");
    wait_for_event(&android, WAIT, "canceled offer on the recipient", |event| {
        matches!(event, Event::Expired { id, .. } if id == canceled).then_some(())
    });

    let unanswered = offer(&desktop, &android, &desktop_peer, &android_peer);
    wait_for_event(
        &desktop,
        Duration::from_secs(65),
        "expiry of unanswered offer",
        |event| match event {
            Event::Expired { id, device } if id == unanswered => {
                assert_eq!(device.id, android_peer.id);
                Some(())
            }
            Event::Connected { id, .. } if id == unanswered => panic!("Unanswered offer connected"),
            _ => None,
        },
    );
}

#[cfg(unix)]
#[test]
#[ignore = "requires IPv4 multicast loopback on the default network interface"]
fn remembered_pairings_survive_restart_and_require_the_authenticated_key() {
    use std::path::PathBuf;

    struct TestDirectory(PathBuf);
    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    let suffix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let directory = TestDirectory(std::env::temp_dir().join(format!(
        "vow-discovery-test-{}-{suffix:x}",
        std::process::id()
    )));
    let desktop_name = format!("Desktop {suffix:x}");
    let phone_name = format!("Phone {suffix:x}");
    let config = |name: &str| DiscoveryConfig {
        name: name.into(),
        audio_port: 49760,
        prefer_host: name == phone_name,
    };
    let start_desktop = || {
        Discovery::start_remembering(
            config(&desktop_name),
            DeviceKind::Desktop,
            0,
            &directory.0.join("desktop"),
        )
        .unwrap()
    };
    let start_phone = |install: &str, control_port| {
        Discovery::start_remembering(
            config(&phone_name),
            DeviceKind::Android,
            control_port,
            &directory.0.join(install),
        )
        .unwrap()
    };
    let connect =
        |sender: &Discovery, recipient: &Discovery, from: &Device, to: &Device, remembered| {
            let incoming = incoming_offer(sender, recipient, from, to);
            assert_eq!(incoming.remembered, remembered);
            recipient.accept(&incoming.id).expect("accept pairing");
            connected(sender, &incoming.id, to);
            connected(recipient, &incoming.id, from);
        };
    let decline = |sender: &Discovery, recipient: &Discovery, incoming: Offer| {
        recipient.decline(&incoming.id).expect("decline pairing");
        wait_for_event(sender, WAIT, "declined pairing", |event| {
            matches!(event, Event::Declined { id, .. } if id == incoming.id).then_some(())
        });
    };

    let first_listener = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap();
    let second_listener = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap();
    let first_port = first_listener.local_addr().unwrap().port();
    let second_port = second_listener.local_addr().unwrap().port();
    drop((first_listener, second_listener));

    let desktop = start_desktop();
    let phone = start_phone("phone", first_port);
    let desktop_peer = find_peer(&phone, &desktop_name);
    let phone_peer = find_peer(&desktop, &phone_name);
    assert_eq!(desktop.local_id(), desktop_peer.id);
    assert!(!desktop.is_remembered(&phone_peer.id));
    assert_eq!(
        desktop.reconnect(&phone_peer.id).unwrap_err().kind(),
        ErrorKind::PermissionDenied
    );

    let incoming = incoming_offer(&phone, &desktop, &phone_peer, &desktop_peer);
    assert!(!incoming.remembered);
    decline(&phone, &desktop, incoming);
    assert!(desktop.known_devices().is_empty());
    connect(&phone, &desktop, &phone_peer, &desktop_peer, false);
    assert_eq!(desktop.known_devices(), vec![phone_peer.clone()]);
    assert_eq!(phone.known_devices(), vec![desktop_peer.clone()]);
    drop((desktop, phone));

    let desktop = start_desktop();
    assert_eq!(desktop.known_devices(), vec![phone_peer.clone()]);
    assert!(!desktop.devices().contains(&phone_peer));
    assert!(desktop.is_remembered(&phone_peer.id));
    let _stale_endpoint = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, first_port)).unwrap();
    let phone = start_phone("phone", second_port);
    assert_eq!(find_peer(&desktop, &phone_name).id, phone_peer.id);
    assert_eq!(find_peer(&phone, &desktop_name).id, desktop_peer.id);

    let recover = || {
        let request = desktop.reconnect(&phone_peer.id).unwrap();
        wait_for_event(
            &phone,
            WAIT,
            "verified recovery offer",
            |event| match event {
                Event::Incoming(offer) if offer.id == request => {
                    assert!(offer.recovering && offer.remembered);
                    assert_eq!(offer.device.id, desktop_peer.id);
                    Some(offer)
                }
                _ => None,
            },
        )
    };
    let request = recover();
    phone.busy(&request.id).unwrap();
    wait_for_event(&desktop, WAIT, "temporarily unavailable peer", |event| {
        matches!(event, Event::Failed { id, .. } if id == request.id).then_some(())
    });
    decline(&desktop, &phone, recover());
    let request = recover();
    phone.accept(&request.id).unwrap();
    connected(&desktop, &request.id, &phone_peer);
    connected(&phone, &request.id, &desktop_peer);

    let (requester, responder, requester_peer, responder_peer) = if desktop_peer.id < phone_peer.id
    {
        (&desktop, &phone, &desktop_peer, &phone_peer)
    } else {
        (&phone, &desktop, &phone_peer, &desktop_peer)
    };
    let next = requester.reconnect(&responder_peer.id).unwrap();
    let reciprocal = responder.reconnect(&requester_peer.id);
    let mut displaced = false;
    wait_for_event(
        responder,
        WAIT,
        "incoming crossed recovery",
        |event| match event {
            Event::Failed { id, .. }
                if reciprocal.as_ref().is_ok_and(|outgoing| outgoing == &id) =>
            {
                displaced = true;
                None
            }
            Event::Incoming(offer) if offer.id == next => Some(offer),
            _ => None,
        },
    );
    assert_eq!(reciprocal.is_ok(), displaced);
    assert!(reciprocal.is_ok() || reciprocal.unwrap_err().kind() == ErrorKind::ResourceBusy);
    responder.accept(&next).unwrap();
    connected(requester, &next, responder_peer);
    connected(responder, &next, requester_peer);

    connect(&phone, &desktop, &phone_peer, &desktop_peer, true);
    connect(&desktop, &phone, &desktop_peer, &phone_peer, true);

    desktop.forget(&phone_peer.id).unwrap();
    assert!(!desktop.is_remembered(&phone_peer.id));
    assert!(!desktop.known_devices().contains(&phone_peer));
    assert_eq!(
        desktop.reconnect(&phone_peer.id).unwrap_err().kind(),
        ErrorKind::PermissionDenied
    );
    connect(&phone, &desktop, &phone_peer, &desktop_peer, false);
    assert!(desktop.is_remembered(&phone_peer.id));

    let other = start_phone("other", 0);
    let other_peer = wait_for(WAIT, "different identity with the same name", || {
        desktop
            .devices()
            .into_iter()
            .find(|peer| peer.name == phone_name && peer.id != phone_peer.id)
    });
    assert_eq!(find_peer(&other, &desktop_name).id, desktop_peer.id);
    assert_eq!(
        desktop.reconnect(&other_peer.id).unwrap_err().kind(),
        ErrorKind::PermissionDenied
    );
    let incoming = incoming_offer(&other, &desktop, &other_peer, &desktop_peer);
    assert!(!incoming.remembered);
    decline(&other, &desktop, incoming);

    let legacy_name = format!("Legacy {suffix:x}");
    let legacy = Discovery::start_with_kind(config(&legacy_name), DeviceKind::Android).unwrap();
    let legacy_peer = find_peer(&desktop, &legacy_name);
    assert_eq!(find_peer(&legacy, &desktop_name).id, desktop_peer.id);
    connect(&legacy, &desktop, &legacy_peer, &desktop_peer, false);
    let incoming = incoming_offer(&legacy, &desktop, &legacy_peer, &desktop_peer);
    assert!(!incoming.remembered);
    decline(&legacy, &desktop, incoming);
}

#[test]
#[ignore = "requires IPv4 multicast loopback on the default network interface"]
fn discovery_advertises_preferred_and_fallback_udp_ports() {
    let probe = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).expect("find a free UDP port");
    let preferred = probe.local_addr().unwrap().port();
    drop(probe);
    let stable_name = format!("Stable UDP {} {preferred}", std::process::id());
    let fallback_name = format!("Fallback UDP {} {preferred}", std::process::id());
    let observer = ServiceDaemon::new().expect("observe service advertisements");
    let events = observer.browse("_vow._udp.local.").expect("browse VOW");

    let start = |name: &str| {
        Discovery::start_with_kind_on(
            DiscoveryConfig {
                name: name.into(),
                audio_port: 49760,
                prefer_host: false,
            },
            DeviceKind::Desktop,
            preferred,
        )
        .expect("start discovery on preferred or fallback control port")
    };
    let stable = start(&stable_name);
    let fallback = start(&fallback_name);

    let mut advertised_stable = None;
    let mut advertised_fallback = None;
    let (stable_port, fallback_port) = wait_for(WAIT, "both advertised UDP ports", || {
        for event in events.try_iter() {
            if let ServiceEvent::ServiceResolved(info) = event {
                let name = info.get_property_val_str("name");
                if name == Some(stable_name.as_str()) {
                    advertised_stable = Some(info.get_port());
                } else if name == Some(fallback_name.as_str()) {
                    advertised_fallback = Some(info.get_port());
                }
            }
        }
        Some((advertised_stable?, advertised_fallback?))
    });
    assert_eq!(stable_port, preferred);
    assert_ne!(fallback_port, preferred);
    let _ = observer.shutdown();

    let stable_peer = find_peer(&fallback, &stable_name);
    let fallback_peer = find_peer(&stable, &fallback_name);
    for (sender, recipient, from, to) in [
        (&stable, &fallback, &stable_peer, &fallback_peer),
        (&fallback, &stable, &fallback_peer, &stable_peer),
    ] {
        let request = offer(sender, recipient, from, to);
        recipient.accept(&request).expect("accept the offer");
        connected(sender, &request, to);
        connected(recipient, &request, from);
    }
}

#[test]
#[ignore = "requires IPv4 multicast loopback on the default network interface"]
fn discovery_refresh_preserves_pending_offers_and_peer_removal() {
    let (desktop, android, desktop_peer, android_peer) = discovered_pair(49760, 49760);
    let request = offer(&android, &desktop, &android_peer, &desktop_peer);
    for _ in 0..5 {
        desktop.refresh().expect("refresh desktop discovery");
        android.refresh().expect("refresh Android discovery");
    }
    assert!(desktop.devices().contains(&android_peer));
    assert!(android.devices().contains(&desktop_peer));
    desktop.accept(&request).expect("accept after refresh");
    connected(&desktop, &request, &android_peer);
    connected(&android, &request, &desktop_peer);

    drop(android);
    wait_for(WAIT, "peer removal after refresh", || {
        (!desktop.devices().contains(&android_peer)).then_some(())
    });
}

#[test]
#[ignore = "requires IPv4 multicast loopback on the default network interface"]
fn discovery_skips_two_busy_ports_and_hands_off_pcm_sockets() {
    let (first, second, preferred) = (0..100)
        .find_map(|_| {
            let first = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap();
            let preferred = first.local_addr().unwrap().port();
            let next = preferred.checked_add(2)?;
            let second = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, preferred + 1)).ok()?;
            UdpSocket::bind((Ipv4Addr::UNSPECIFIED, next)).ok()?;
            Some((first, second, preferred))
        })
        .expect("find two consecutive busy ports followed by a free port");
    let (desktop, android, desktop_peer, android_peer) = discovered_pair(preferred, 49760);
    android
        .set_audio_port(preferred)
        .expect("update Android audio listen port");
    let accepted = offer(&android, &desktop, &android_peer, &desktop_peer);
    assert_eq!(
        UdpSocket::bind((Ipv4Addr::UNSPECIFIED, preferred + 2))
            .unwrap_err()
            .kind(),
        ErrorKind::AddrInUse
    );
    desktop.accept(&accepted).expect("accept incoming offer");
    assert!(
        desktop.cancel(&accepted).is_err(),
        "cancel must not roll back an offer after local acceptance"
    );
    let (desktop_config, desktop_socket) = connected(&desktop, &accepted, &android_peer);
    let (android_config, android_socket) = connected(&android, &accepted, &desktop_peer);
    assert!(matches!(android_config.mode, Mode::Host));
    assert_eq!(android_config.bind.port(), preferred + 2);
    assert!(desktop_config.bind.port() > preferred + 2);
    assert!(matches!(desktop_config.mode, Mode::Join(peer) if peer.port() == preferred + 2));

    assert_eq!(
        UdpSocket::bind(android_config.bind).unwrap_err().kind(),
        ErrorKind::AddrInUse
    );
    assert_eq!(
        UdpSocket::bind(desktop_config.bind).unwrap_err().kind(),
        ErrorKind::AddrInUse
    );
    let android_audio = Session::start_with_socket(android_config, android_socket)
        .expect("start negotiated audio host");
    let desktop_audio = Session::start_with_socket(desktop_config, desktop_socket)
        .expect("start negotiated audio joiner");
    wait_for(WAIT, "authenticated audio peers", || {
        (desktop_audio.stats().peer.is_some() && android_audio.stats().peer.is_some()).then_some(())
    });
    transfer_audio(&desktop_audio, &android_audio, 600.0);
    transfer_audio(&android_audio, &desktop_audio, 900.0);
    drop((desktop_audio, android_audio));
    drop((first, second));

    let last_port =
        UdpSocket::bind((Ipv4Addr::UNSPECIFIED, u16::MAX)).expect("reserve the highest UDP port");
    android.set_audio_port(u16::MAX).unwrap();
    let accepted = offer(&android, &desktop, &android_peer, &desktop_peer);
    desktop
        .accept(&accepted)
        .expect("accept fallback at end of range");
    let (desktop_config, desktop_socket) = connected(&desktop, &accepted, &android_peer);
    let (android_config, android_socket) = connected(&android, &accepted, &desktop_peer);
    assert!(matches!(android_config.mode, Mode::Host));
    assert_ne!(android_config.bind.port(), 0);
    assert_ne!(
        android_config.bind.port(),
        last_port.local_addr().unwrap().port()
    );
    assert_eq!(android_config.bind, android_socket.local_addr().unwrap());
    assert_eq!(desktop_config.bind, desktop_socket.local_addr().unwrap());
    assert!(
        matches!(desktop_config.mode, Mode::Join(peer) if peer.port() == android_config.bind.port())
    );
}
