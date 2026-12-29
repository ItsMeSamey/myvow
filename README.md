# myvow

**0.1.0 · Alpha** — Android and desktop releases may change the wire protocol and saved settings without backward compatibility guarantees. Update both devices together.

Stream audio between a Linux desktop and Android over the same Wi-Fi network. The Qt 6 Widgets client controls a per-user audio service. Closing the window keeps the session running.

## Arch Linux

From the repository root run the following commands as your desktop user.

```sh
makepkg -si
systemctl --user enable --now myvow.service
```

Open **myvow** in your application launcher. The package installs the executable in /usr/bin, two systemd user units, and a launcher with a scalable icon. If upgrading from the old manual installation, disable and stop vow.service before starting myvow.service. Both use the same socket and pairing store.

For standalone Qt builds and palette fixtures, supply the exact public UI archive
and raw staging helper named by `ui.lock` and `ui.stage.lock`:

```sh
shared_ui=$(python3 -I -B scripts/stage_ui_bootstrap.py \
  --archive /path/to/smallthingz-ui-COMMIT.tar.gz \
  --helper /path/to/smallthingz-stage-HELPER_SHA.py \
  --cache "$PWD/build/ui-cache" --policy archive-manifest-v1 \
  --namespace myvow-ui-palette-v1)
qmake6 qt/myvow.pro "VOW_UI_ROOT=$shared_ui"
```

Standalone C++ palette fixtures use `-I"$shared_ui/qt/include"`. Arch builds
automatically acquire and verify both dependencies and the exact two-file
selection. The shared staging bootstrap is Apache-2.0 (see
`scripts/LICENSE-ui-Apache-2.0.txt`). The Android pin is independent.

## Startup

Open **Settings** with Ctrl+, on Linux. The audio service can start in the background at login. Enable **Open the window at login** to start the Qt interface too. These switches manage the user units `myvow.service` and `myvow-window.service`. Changes apply at the next login and leave current playback alone.

On Android, **Permissions & startup → Start discovery at boot** is off by default. When enabled, discovery starts after the first unlock. Open the app to resume audio or approve capture.

The desktop launcher uses `qt/myvow.svg`. Android UI and launcher resources live in `SmallThingz/kotlin-ui` under `applications/vow`.

## Connect two devices

1. Open VOW on Android and myvow on Linux. Select your phone under **Devices** and choose **Connect**. Approve the first request on the other device.
2. Under **Audio**, choose which device sends audio and which plays it. Use headphones for duplex. The automatic desktop source follows your output. Choose a specific monitor or input to change it.
3. Under **Encoding**, choose the stream and codec. Adaptive mode adjusts to the network. A manual rate holds the requested primary target through loss and recovery. Opus packet sizes can vary. Repair packets and headers increase network usage.

VoiceOver Wi-Fi discovers peers through mDNS. Both devices send outbound UDP probes on the local network so stateful firewalls can admit replies. Connection setup and audio use UDP. The default is adaptive LC3. Opus, FLAC and LDAC require confirmation from the peer. An older peer can continue receiving LC3. The network must allow multicast discovery and direct traffic between devices.

### Audio formats

| Format | Primary payload | Use |
| --- | --- | --- |
| LC3 | Adaptive or 32–160 kb/s | Everyday listening |
| Opus | Adaptive or 32, 64, 96, 128, 160, 192, 256, 320 or 512 kb/s | Lossy music and speech with selectable content hints |
| FLAC | Variable, up to 1,536 kb/s | Lossless transport of the captured 16-bit stereo samples |
| LDAC HQ | 990 kb/s | High-quality lossy 48 kHz stereo |

FLAC sends an independent frame every 10 ms and stores incompressible blocks as raw samples. LDAC sends groups of three or four frames. Large blocks span two authenticated packets. Losing either packet loses the block. High-rate Opus above 160 kb/s, FLAC and LDAC do not use the separate repeat channel. Try LC3 or lower-rate Opus if the network drops packets. Previously saved PCM16 and μ-law selections migrate to FLAC.


### Multiple players and volume

The desktop sidebar lists the phone’s shared media sessions and routes playback controls to each player independently. On Android, allow notification access to share players. To hear the phone on Linux, select **Device playback** on the phone, enable sending and approve Android’s capture prompt.

Open **Mixer** on Linux or the connected device’s audio settings on Android. The connected peer can see stream names and titles and change individual levels. Desktop changes affect the corresponding application’s system playback stream. Android gain changes affect the audio shared to the peer. Playback boost applies to the entire incoming mix.

Android can identify apps through accessible media sessions. During playback capture myvow requests separate recorders for up to six different app UIDs and saves each gain by package name. Apps sharing a UID share a gain. The remaining eligible audio uses **Other apps**. When Android permits only one recorder, **Device playback** controls the whole captured mix. Whether apps can play together depends on [Android audio focus](https://developer.android.com/media/optimize/audio-focus) and the apps themselves.

Android playback capture is subject to Android’s app capture policies, including on rooted devices. Apps that opt out of capture stay excluded. [Android playback capture](https://developer.android.com/media/platform/av-capture)

## Install or build Android

Build the debug APK for Android 10 or later. The APK includes ARM64 and x86-64. Build commands and the pinned SmallThingz Kotlin UI revision are in [android/README.md](android/README.md).

## Audio diagnostics

Debug builds enable additional diagnostics automatically. Desktop drop and recovery events carry Unix timestamps in the user journal. Android keeps a rotating private log in `no_backup/vow-diagnostics` with voice and connection events. Neither client uploads these logs.


The desktop service records a `VOWArtwork` entry when counts change for confirmed local players in a connected session. The counts distinguish missing and remote-only covers, rejected sources, usable local and embedded sources, decode results, and artwork submitted to the local transport. Submission measures the sender stage. These entries contain no track, player, URL, path, or image data. View them with `journalctl --user -u myvow.service -g VOWArtwork`.

The audio service records `VOWAudio` entries when the link changes, packet errors reach 5%, the audio path reports a fault, or playback recovers. Records contain relative session time, receive and peer-reported send errors, RTT, queue depth, underruns, dropped frames, and the outgoing codec and its target bitrate. Error rates use parts per thousand, so `50` means 5%. A value of `-1` marks a measurement that is unavailable. Logs contain no audio samples or peer identifiers.

```sh
journalctl --user -u myvow.service -g VOWAudio
adb logcat -s VOWAudio:I
```

## Latency

- Both apps capture and render 48 kHz PCM. With LC3 selected, each primary packet carries 10 ms of new audio. Adaptive mode adjusts the primary payload budget. On a consistently healthy link the stereo bitrate can reach 160 kb/s. On a constrained link VOW can mix to mono. Network headers add to these rates. [Bluetooth SIG LC3 specification](https://www.bluetooth.com/specifications/specs/low-complexity-communication-codec-1-0-1/)
- A later packet can also carry a complete copy of earlier audio. When bandwidth permits, VOW can repeat a packet about 3 ms after sending it. During heavy loss it can send another copy at about 5 ms if recent throughput supports it. New audio takes priority. The receiver uses a timely copy to recover a missing frame and uses codec concealment if no usable copy arrives by playback time.
- A bounded jitter buffer and small playback speed adjustments handle uneven arrivals and clock drift. Heartbeats keep the link active during silence.
- Android playback and microphone capture request AAudio low-latency mode. Android app audio uses Android’s playback capture API. Desktop audio uses short client buffers and restricts device-wide latency requests to the VOW virtual output. Home shows the measured one-way delay from audio capture to output presentation for each active direction. When the audio and clock timestamps only bound the delay, Home shows a range. The reading is unavailable until the route has fresh timing evidence.
- The apps handle session keys automatically. Audio datagrams are encrypted and authenticated with XChaCha20-Poly1305.

`cargo test --locked --release -p airbridge-core -- --nocapture` checks the transport, including bidirectional stereo LC3. Its loopback timing measures enqueue to read on one machine and excludes audio hardware and Wi-Fi. On a system with multicast loopback, `cargo test --locked --release -p airbridge-core --test discovery -- --ignored` checks the nearby discovery and approval flow. For end-to-end latency, measure from a known sound at the sender to the corresponding sound at the receiver.

Device verification requires an Android 10 or later phone and a Linux desktop on the same reachable Wi-Fi network. Test desktop output to phone playback and Android microphone to desktop playback using an audible test signal. Android device-playback testing requires microphone permission and the system playback-capture consent prompt. Use a source that allows capture, then confirm that an opted-out source stays silent. Measure send-to-play latency on each route with the devices' audio outputs and Wi-Fi in use.

## License

Original MyVow code and artwork are licensed under the [MIT License](LICENSE).
Bundled third-party code retains its original licenses and attribution; see
[codec notices](crates/airbridge-core/vendor/notices),
[desktop notices](crates/airbridge-desktop/notices), and the Apache-2.0 license
for the shared UI staging bootstrap in `scripts/LICENSE-ui-Apache-2.0.txt`.

## Private local packages

For personal use only, keep the private package output separate from
distributable builds. Set an explicit durable notice store outside package
and temporary build directories:

```sh
MY_LOCAL_PACKAGE=1 MY_LOCAL_NOTICE_DIR=/absolute/durable/notice-store \
  PKGDEST=/absolute/private-package-output makepkg --force
```

The private profile omits the owner's original MIT license copy from the
installed package. With an explicit notice store, exact dependency notice
bytes are kept as content-addressed gzip objects and indexed JSON records
under that store, instead of being copied into each private package. With
no store configured, required dependency notices remain in the package.
Python is required for the external-record option. Do not redistribute
private-profile packages. Ordinary builds retain all license files and
notices; source licenses and original attribution are unchanged.
