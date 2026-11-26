use std::{
    io,
    net::{SocketAddr, UdpSocket},
    thread,
    time::{Duration, Instant},
};

use airbridge_core::{Config, Mode, PairingKey, Session, CHANNELS, PACKET_FRAMES};
use zeroize::Zeroizing;

pub fn run() -> io::Result<()> {
    let bind = SocketAddr::from(([127, 0, 0, 1], 0));
    let key = PairingKey::generate()
        .map_err(|_| io::Error::other("Generating a smoke pairing key failed."))?;
    let join_key = Zeroizing::new(key.to_string())
        .parse()
        .map_err(|_| io::Error::other("Parsing the generated smoke pairing key failed."))?;
    let start = |mode, key| {
        let socket = UdpSocket::bind(bind)?;
        Session::start_with_socket(
            Config {
                bind: socket.local_addr()?,
                mode,
                key,
                jitter_packets: 1,
            },
            socket,
        )
        .map_err(|error| {
            io::Error::other(format!(
                "Starting a loopback session failed ({})",
                error.kind()
            ))
        })
    };
    let host = start(Mode::Host, key)?;
    let join = start(Mode::Join(host.local_addr()), join_key)?;
    wait_for(
        Duration::from_secs(3),
        "Pairing over UDP loopback timed out.",
        || {
            host.stats().peer == Some(join.local_addr())
                && join.stats().peer == Some(host.local_addr())
        },
    )?;
    for (sender, receiver) in [(&host, &join), (&join, &host)] {
        for packet in 1..=8 {
            let pcm: [i16; PACKET_FRAMES * CHANNELS] = std::array::from_fn(|index| {
                let frame = index as i16 / CHANNELS as i16;
                if index % CHANNELS == 0 {
                    1_000 * packet + frame
                } else {
                    -600 * packet - frame
                }
            });
            if sender.push_capture(&pcm) != pcm.len() {
                return Err(io::Error::other(
                    "The loopback sender did not accept the entire PCM packet.",
                ));
            }
            wait_for(
                Duration::from_millis(500),
                "Receiving a loopback PCM packet timed out.",
                || receiver.stats().queued_frames >= PACKET_FRAMES,
            )?;
            let mut received = [0; PACKET_FRAMES * CHANNELS];
            if receiver.pull_playback(&mut received) != pcm.len() || received != pcm {
                return Err(io::Error::other(
                    "Loopback PCM differed from the sent samples.",
                ));
            }
        }
        let stats = receiver.stats();
        if stats.received_packets != 8 || stats.lost_packets != 0 || stats.late_packets != 0 {
            return Err(io::Error::other(
                "Loopback packet counters did not match the transfer.",
            ));
        }
    }
    drop(join);
    drop(host);
    println!("VOW smoke passed. Paired over loopback and verified 16 stereo PCM packets across both directions.");
    Ok(())
}

fn wait_for(timeout: Duration, message: &str, ready: impl Fn() -> bool) -> io::Result<()> {
    let deadline = Instant::now() + timeout;
    while !ready() {
        if Instant::now() >= deadline {
            return Err(io::Error::new(io::ErrorKind::TimedOut, message));
        }
        thread::sleep(Duration::from_millis(1));
    }
    Ok(())
}
