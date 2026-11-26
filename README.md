# VoiceOver Wi-Fi

Live audio between a Linux desktop and an Android phone on the same Wi-Fi network. The desktop uses a mouse- and keyboard-driven terminal interface. The Android app uses the SmallThingz Kotlin UI library. The Rust transport is shared.

## Connect two devices

1. Open VoiceOver Wi-Fi on both devices and keep the **Connect** screens open. Both devices need a trusted local network with IPv4 reachability and mDNS multicast. Guest networks with client isolation can block discovery or the connection.
2. Set the audio direction. For desktop **Send**, enable Android **Play peer audio**. For desktop **Receive**, enable Android **Send local audio**. For desktop **Duplex**, enable both Android switches, use headphones on both devices, and confirm headphones on desktop.
3. To send the desktop output mix, select **Desktop** and the monitor for the output your app uses. For microphone or line input, choose **Input**. On Android, **Microphone** requires microphone permission. **Device playback** also requires Android’s playback-capture consent.
4. Select a device from the automatically discovered nearby list. The recipient chooses **Accept** or **Decline**. There are no addresses or keys to enter. Discovery names are not verified, so accept only requests you recognize.

The local audio port defaults to UDP 49760. Only the device selected to host the audio transport uses its configured port. Android is preferred as the audio host in an Android–Linux pair, regardless of which device sends audio or starts the request.

Android playback capture is subject to Android’s app capture policies, including on rooted devices. Apps that opt out of capture stay excluded. [Android playback capture](https://developer.android.com/media/platform/av-capture)

Use Tab and Shift-Tab to move through the terminal interface, Enter to activate, and ? for keyboard help. **Waiting for audio** means the peer has paired and no audio packets have arrived for that connection. Check that the peer is set to send. The connection displays the network round trip, current playback queue in milliseconds, and packet counters.

## Run the desktop app

The desktop build targets Linux with PulseAudio or PipeWire’s PulseAudio server, including capture from sink monitors. The desktop app requires `libpulse.so.0`.

Build from source with Rust 1.95 or later and the PulseAudio client library for your distribution.

```sh
cargo build --locked --release -p airbridge-desktop
cargo run --locked --release -p airbridge-desktop
cargo run --locked --release -p airbridge-desktop -- --smoke
cargo run --locked --release -p airbridge-desktop -- --devices
```

## Install or build Android

Build the debug APK for Android 10 or later. The APK includes ARM64 and x86-64. Build commands and the pinned SmallThingz Kotlin UI revision are in [android/README.md](android/README.md).

## Latency

- Each audio datagram carries **2.5 ms** of uncompressed 48 kHz, 16-bit stereo PCM. That avoids codec lookahead and frame accumulation beyond one packet. Budget about **1.72 Mbit/s** in each sending direction for UDP payload.
- UDP has no retransmission delay. The Rust receiver uses a bounded reorder buffer, ramps missing packets to silence, and bounds playback backlog when clocks drift. Audio callbacks exchange samples with the socket workers through bounded, nonblocking queues.
- Android playback and microphone capture request AAudio low-latency mode. Android app audio uses Android’s playback capture API. The desktop requests short PulseAudio buffers. Audio routing, driver buffer floors, Wi-Fi contention, and Bluetooth can change actual delay.
- The apps handle session keys automatically. Audio datagrams are encrypted and authenticated with XChaCha20-Poly1305.

`cargo test --locked --release -p airbridge-core -- --nocapture` checks the transport, including exact PCM delivery. Its loopback timing measures enqueue to read on one machine and excludes audio hardware and Wi-Fi. On a system with multicast loopback, `cargo test --locked --release -p airbridge-core --test discovery -- --ignored` checks the nearby discovery and approval flow. For end-to-end latency, measure from a known sound at the sender to the corresponding sound at the receiver.

Device verification requires an Android 10 or later phone and a Linux desktop on the same reachable Wi-Fi network. Test desktop output to phone playback and Android microphone to desktop playback using an audible test signal. Android device-playback testing requires microphone permission and the system playback-capture consent prompt. Use a source that allows capture, then confirm that an opted-out source stays silent. Measure send-to-play latency on each route with the devices' audio outputs and Wi-Fi in use.
