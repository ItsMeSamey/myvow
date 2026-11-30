# VoiceOver Wi-Fi

Live audio between a Linux desktop and an Android phone on the same Wi-Fi network. The desktop uses a mouse- and keyboard-driven terminal interface. The Android app uses the SmallThingz Kotlin UI library. The Rust transport is shared.

Version **0.1.0** is an alpha release.

## Connect two devices

1. Open VoiceOver Wi-Fi on both devices. On Linux, the terminal interface starts a systemd user service that stays running after you close the terminal. On Android, opening the app starts discovery. A selected connection and its recovery can continue through the foreground audio service when you switch apps. Both devices need a trusted local network with IPv4 reachability and mDNS multicast. Guest networks with client isolation can block discovery or the connection.
2. Select the linked-chain icon beside a peer in the nearby devices list. For the first connection, the recipient chooses **Accept** or **Decline**. Once paired, the devices remember each other. The heading shows the peer count. Use **Refresh** to rescan immediately, or wait for the next 30-second scan.
3. Use Audio controls on the left side of the device’s joined buttons to set Send and Receive. When Send is enabled, choose **Source** and **Outgoing codec**. Each device remembers its outgoing codec, target bitrate and channel preference for that peer. Opus also has a content setting for music, voice or automatic detection. Starting Send enables playback on the peer. Starting Receive asks the peer to approve capture on its device. Use headphones when sending from a microphone while playing peer audio.
4. On Linux, leave the peer’s Source on **Auto** to send applications playing on the default output. To send selected applications, route them to **VOW** in system audio settings. Use the peer’s Source selector for other inputs. On Android, **Microphone** requires microphone permission. **Device playback** also requires Android’s playback-capture consent.
5. The active device card on Home shows measured audio latency, recent audio packet errors, and available player controls. While receiving audio, open Android’s media controls or your Linux desktop’s media controls or notifications to see the source and, when available, the track title, cover art, and playback controls. **Connections** lists remembered devices and lets you forget them. **Disconnect** stops the session and its recovery. VOW otherwise tries to restore the authenticated peer after a network interruption or address change.

VoiceOver Wi-Fi discovers peers through mDNS. Both devices send outbound UDP probes on the local network so stateful firewalls can admit replies. Connection setup and audio use UDP. LC3 is the default codec. Selecting Opus uses LC3 until the peer confirms Opus support. The network must allow multicast discovery and direct traffic between devices.

Android playback capture is subject to Android’s app capture policies, including on rooted devices. Apps that opt out of capture stay excluded. [Android playback capture](https://developer.android.com/media/platform/av-capture)

Hover over terminal buttons or use Tab and Shift-Tab to select them. Click or press Enter to activate a button. Press ? for keyboard help. **Waiting for audio** means the peer is connected and has yet to send audio. You can pause audio and leave the connection open.

Set `VOW_REDUCED_MOTION=1` when starting the desktop app to turn off screen transitions and use a static scan indicator.

## Run the desktop app

The desktop build targets Linux with PulseAudio or PipeWire’s PulseAudio server, including capture from sink monitors. The desktop app requires `libpulse.so.0`. Desktop media controls and playback notifications for received audio use the session D-Bus. The executable includes its D-Bus client library. Run `airbridge-desktop --dbus-license` to view its licenses and source information.

Linux reads cover art from the local player's MPRIS metadata. It supports user-owned regular files and small embedded JPEG, PNG, or WebP images. VOW can share JPEG and PNG covers without system image loaders. WebP covers use the native GdkPixbuf runtime and its installed WebP loader. This software is based in part on the work of the Independent JPEG Group. Run `airbridge-desktop --artwork-license` for the bundled image library notices. When a cover is missing, unsupported, or available only through a network URL, VOW still shares the player title and controls.

When sharing audio from a Linux speaker or headphone output while receiving peer audio, VOW captures each local application playing on that output. Incoming peer audio plays on the configured playback device and stays out of the outgoing mix. Applications keep their original output and volume.

Build from source with Rust 1.95 or later, CMake, a C compiler, and the PulseAudio client library for your distribution. Install the PipeWire and SPA development headers before building to enable native routing notifications. Cargo discovers them through pkg-config. Builds without the headers check program routes through the PulseAudio API.

```sh
cargo build --locked --release -p airbridge-desktop
cargo run --locked --release -p airbridge-desktop
cargo run --locked --release -p airbridge-desktop -- --smoke
cargo run --locked --release -p airbridge-desktop -- --devices
```

## Install or build Android

Build the debug APK for Android 10 or later. The APK includes ARM64 and x86-64. Build commands and the pinned SmallThingz Kotlin UI revision are in [android/README.md](android/README.md).

## Audio diagnostics

The desktop service records a `VOWArtwork` entry when counts change for confirmed local players in a connected session. The counts distinguish missing and remote-only covers, rejected sources, usable local and embedded sources, decode results, and artwork submitted to the local transport. Submission measures the sender stage. These entries contain no track, player, URL, path, or image data. View them with `journalctl --user -u vow.service -g VOWArtwork`.

The audio service records `VOWAudio` entries when the link changes, packet errors reach 5%, the audio path reports a fault, or playback recovers. Records contain relative session time, receive and peer-reported send errors, RTT, queue depth, underruns, dropped frames, and the outgoing codec and its target bitrate. Error rates use parts per thousand, so `50` means 5%. A value of `-1` marks a measurement that is unavailable. Logs contain no audio samples or peer identifiers.

```sh
journalctl --user -u vow.service -g VOWAudio
adb logcat -s VOWAudio:I
```

## Latency

- Both apps capture and render 48 kHz PCM. With the default LC3 settings, each primary packet carries 10 ms of new audio. VOW starts with a 64 kb/s audio budget, including 56 kb/s for stereo LC3. On a consistently healthy link the stereo bitrate can reach 160 kb/s. On a constrained link VOW can mix to mono. Network headers add to these rates. [Bluetooth SIG LC3 specification](https://www.bluetooth.com/specifications/specs/low-complexity-communication-codec-1-0-1/)
- A later packet can also carry a complete copy of earlier audio. When bandwidth permits, VOW can repeat a packet about 3 ms after sending it. During heavy loss it can send another copy at about 5 ms if recent throughput supports it. New audio takes priority. The receiver uses a timely copy to recover a missing frame and uses codec concealment if no usable copy arrives by playback time.
- A bounded jitter buffer and small playback speed adjustments handle uneven arrivals and clock drift. Heartbeats keep the link active during silence.
- Android playback and microphone capture request AAudio low-latency mode. Android app audio uses Android’s playback capture API. Desktop audio uses short client buffers and restricts device-wide latency requests to the VOW virtual output. Home shows the measured one-way delay from audio capture to output presentation for each active direction. When the audio and clock timestamps only bound the delay, Home shows a range. The reading is unavailable until the route has fresh timing evidence.
- The apps handle session keys automatically. Audio datagrams are encrypted and authenticated with XChaCha20-Poly1305.

`cargo test --locked --release -p airbridge-core -- --nocapture` checks the transport, including bidirectional stereo LC3. Its loopback timing measures enqueue to read on one machine and excludes audio hardware and Wi-Fi. On a system with multicast loopback, `cargo test --locked --release -p airbridge-core --test discovery -- --ignored` checks the nearby discovery and approval flow. For end-to-end latency, measure from a known sound at the sender to the corresponding sound at the receiver.

Device verification requires an Android 10 or later phone and a Linux desktop on the same reachable Wi-Fi network. Test desktop output to phone playback and Android microphone to desktop playback using an audible test signal. Android device-playback testing requires microphone permission and the system playback-capture consent prompt. Use a source that allows capture, then confirm that an opted-out source stays silent. Measure send-to-play latency on each route with the devices' audio outputs and Wi-Fi in use.
