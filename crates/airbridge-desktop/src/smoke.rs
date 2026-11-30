use std::{
    io,
    net::{SocketAddr, UdpSocket},
    thread,
    time::{Duration, Instant},
};

use airbridge_core::{Config, Mode, PairingKey, Session, CHANNELS, SAMPLE_RATE};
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
        let frames = SAMPLE_RATE as usize / 100;
        let tone = |index: usize, hz: f64| {
            std::f64::consts::TAU * hz * index as f64 / f64::from(SAMPLE_RATE)
        };
        let frequencies = [600.0, 1200.0];
        let pcm: Vec<_> = (0..frames)
            .flat_map(|i| frequencies.map(|hz| (tone(i, hz).sin() * 12000.0) as i16))
            .collect();
        for count in 1..=2 {
            if sender.push_capture(&pcm) != pcm.len() {
                return Err(io::Error::other("Loopback capture queue was full."));
            }
            wait_for(
                Duration::from_secs(1),
                "Receiving loopback LC3 timed out.",
                || receiver.stats().received_packets >= count,
            )?;
        }
        wait_for(
            Duration::from_secs(1),
            "Decoding loopback LC3 timed out.",
            || receiver.stats().queued_frames >= 2 * frames,
        )?;
        let mut received = vec![0; pcm.len() * 2];
        if receiver.pull_playback(&mut received) != received.len() {
            return Err(io::Error::other("Decoded loopback audio was incomplete."));
        }
        for channel in 0..CHANNELS {
            let power = |hz| {
                let (mut re, mut im) = (0.0, 0.0);
                for (i, frame) in received[pcm.len()..]
                    .as_chunks::<CHANNELS>()
                    .0
                    .iter()
                    .enumerate()
                {
                    let phase = tone(i, hz);
                    re += f64::from(frame[channel]) * phase.cos();
                    im += f64::from(frame[channel]) * phase.sin();
                }
                re * re + im * im
            };
            let expected = power(frequencies[channel]);
            if expected < 1e9 || expected < 4.0 * power(frequencies[1 - channel]) {
                return Err(io::Error::other(
                    "Decoded stereo channel lost its test tone.",
                ));
            }
        }
    }
    drop(join);
    drop(host);
    println!("VOW smoke passed. Paired over loopback and verified stereo LC3 audio across both directions.");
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
