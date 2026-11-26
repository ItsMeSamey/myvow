# VOW — Voiceover Wi-Fi

Live audio between a Linux desktop and an Android phone on the same Wi-Fi network. The desktop uses a mouse- and keyboard-driven terminal interface. The Android app uses the SmallThingz Kotlin UI library. The Rust transport is shared.

## Connect two devices

1. Open VOW on both devices and choose **Host** on either one. The default listening port is UDP 49760.
2. Choose the audio direction on both devices. For desktop **Send**, turn on Android **Play peer audio**. For desktop **Receive**, turn on Android **Send local audio**. For desktop **Duplex**, enable both Android switches and confirm headphones on desktop.
3. To send the desktop output mix, select **Desktop** and the monitor for the output your app is playing through. Choose **Input** for a microphone or line input. To send Android audio, choose **Microphone** or **Device playback** and approve Android’s permission prompt.
4. Start hosting. Use **Reveal pairing key** on desktop or **Copy key** on Android. On the other device, choose **Join**, enter the host’s LAN IPv4 address with its port and the pairing key, and connect.

Android playback capture is subject to Android’s app capture policies, including on rooted devices. Apps that opt out of capture stay excluded. [Android playback capture](https://developer.android.com/media/platform/av-capture)

Use Tab and Shift-Tab to move through the terminal interface, Enter to activate, and ? for keyboard help. **Waiting for audio** means the peer has paired and no audio packets have arrived for that connection. Check that the peer is set to send. The connection displays the network round trip, current playback queue in milliseconds, and packet counters.

## Run the desktop app

The desktop build targets Linux with PulseAudio or PipeWire’s PulseAudio server, including capture from sink monitors. The packaged x86-64 binary requires glibc 2.39 or newer and `libpulse.so.0`. Build from source on older distributions.

```sh
chmod +x artifacts/vow-linux-x86_64
./artifacts/vow-linux-x86_64
```

Build from source with Rust 1.95 or later and the PulseAudio client library for your distribution.

```sh
cargo build --locked --release -p airbridge-desktop
cargo run --locked --release -p airbridge-desktop
cargo run --locked --release -p airbridge-desktop -- --smoke
cargo run --locked --release -p airbridge-desktop -- --devices
```

## Install or build Android

Install `artifacts/vow-android-debug.apk` on Android 10 or later. The APK includes ARM64 and x86-64. Source build requirements, including the exact SmallThingz Kotlin UI revision, are in [android/README.md](android/README.md).

## Latency

- Each audio datagram carries **2.5 ms** of uncompressed 48 kHz, 16-bit stereo PCM. That avoids codec lookahead and frame accumulation beyond one packet. Budget about **1.72 Mbit/s** in each sending direction for UDP payload.
- UDP has no retransmission delay. The Rust receiver uses a bounded reorder buffer, ramps missing packets to silence, and bounds playback backlog when clocks drift. Audio callbacks exchange samples with the socket workers through bounded, nonblocking queues.
- Android playback and microphone capture request AAudio low-latency mode. Android app audio uses Android’s playback capture API. The desktop requests short PulseAudio buffers. Audio routing, driver buffer floors, Wi-Fi contention, and Bluetooth can change actual delay.
- Pairing authenticates both endpoints using a locally generated 256-bit key. Audio datagrams are encrypted and authenticated with XChaCha20-Poly1305. Transfer the displayed key through a trusted channel.

`cargo test --locked --release -p airbridge-core -- --nocapture` checks authenticated pairing and exact PCM in both directions. Its loopback timing measures enqueue to read on one machine and excludes audio hardware and Wi-Fi. For end-to-end latency, measure from a known sound at the sender to the corresponding sound at the receiver.

Device verification requires an Android 10 or later phone and a Linux desktop on the same reachable Wi-Fi network. Test desktop output to phone playback and Android microphone to desktop playback using an audible test signal. Android device-playback testing requires microphone permission and the system playback-capture consent prompt. Use a source that allows capture, then confirm that an opted-out source stays silent. Measure send-to-play latency on each route with the devices' audio outputs and Wi-Fi in use.
