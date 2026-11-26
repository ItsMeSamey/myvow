use airbridge_core::discovery::{Device, Discovery, DiscoveryConfig, Event};
use airbridge_core::{Config, Mode, Session, CHANNELS, PACKET_FRAMES};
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
    let id = sender.offer(&to.id).expect("send connection request");
    let incoming = wait_for_event(recipient, WAIT, "incoming offer", |event| match event {
        Event::Incoming(offer) if offer.id == id => Some(offer),
        _ => None,
    });
    assert_eq!(incoming.device.id, from.id);
    assert_eq!(incoming.device.name, from.name);
    assert!(!sender
        .poll()
        .into_iter()
        .chain(recipient.poll())
        .any(|event| matches!(event, Event::Connected { .. })));
    id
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

fn transfer_pcm(sender: &Session, recipient: &Session, jitter_packets: usize, amplitude: i16) {
    const PACKET_SAMPLES: usize = PACKET_FRAMES * CHANNELS;
    let packet: [i16; PACKET_SAMPLES] = std::array::from_fn(|index| {
        if index % 2 == 0 {
            amplitude
        } else {
            -amplitude
        }
    });
    let samples = packet.repeat(jitter_packets);
    assert_eq!(sender.push_capture(&samples), samples.len());
    wait_for(WAIT, "authenticated PCM in the playback queue", || {
        (recipient.stats().queued_frames >= PACKET_FRAMES * jitter_packets).then_some(())
    });
    let mut received = vec![0; samples.len()];
    assert_eq!(recipient.pull_playback(&mut received), received.len());
    assert_eq!(received, samples);
}

fn discovered_pair(desktop_port: u16, android_port: u16) -> (Discovery, Discovery, Device, Device) {
    let suffix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let name = format!("Smoke {} {suffix:x}", std::process::id());

    let desktop = Discovery::start(DiscoveryConfig {
        name: name.clone(),
        audio_port: desktop_port,
        prefer_host: false,
    })
    .expect("start desktop discovery");
    let android = Discovery::start(DiscoveryConfig {
        name: name.clone(),
        audio_port: android_port,
        prefer_host: true,
    })
    .expect("start Android discovery");

    let android_peer = find_peer(&desktop, &name);
    let desktop_peer = find_peer(&android, &name);
    assert_ne!(android_peer.id, desktop_peer.id);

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

    let desktop_jitter = desktop_config.jitter_packets;
    let android_jitter = android_config.jitter_packets;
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
    transfer_pcm(&desktop_audio, &android_audio, android_jitter, 617);
    transfer_pcm(&android_audio, &desktop_audio, desktop_jitter, 923);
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
