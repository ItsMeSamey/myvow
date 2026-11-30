# VoiceOver Wi-Fi for Linux

The terminal client sends or receives live audio with one peer over UDP on the same LAN. It uses a running PulseAudio server or PipeWire's PulseAudio server (`pipewire-pulse`) for audio. The Linux build links to `libpulse.so.0` and works without the PulseAudio development package, `pactl`, `parec`, or `pacat`.

```sh
cargo run --locked --release -p airbridge-desktop
cargo run --locked --release -p airbridge-desktop -- --devices
cargo run --locked --release -p airbridge-desktop -- --smoke
```

`--devices` lists capture sources and playback outputs with their Pulse names. The backend honors `PULSE_SERVER` through libpulse. `--smoke` uses two ephemeral loopback sockets and checks pairing and decoded stereo LC3 tones in both directions. It runs without an audio server or terminal, provided `libpulse.so.0` is installed.

## Run the user service

Install the executable to a stable path before registering the service. Run these commands from the repository root.

```sh
cargo install --locked --path crates/airbridge-desktop
airbridge-desktop --install-service
airbridge-desktop
```

The systemd unit retains the executable path it was installed with. For an existing unit, `systemctl --user cat vow.service` shows the path. Upgrade the executable at that same location, then restart the user service when playback is idle.

Opening the terminal interface installs and starts `vow.service` with systemd for your user. The service owns discovery, connections, and audio. Closing the terminal leaves it running. **Start** and **Stop** control the current service. **Enable** and **Disable** control startup at login. Equivalent commands include `systemctl --user start vow.service` and `systemctl --user enable vow.service`. Settings shows the daemon status and both controls. The desktop notification also provides both controls.

## Connect to a peer

Open the terminal client to start listening, then activate **Connect** beside a peer in the nearby devices list on the same IPv4 LAN. The recipient can **Accept** or **Decline** the first connection. Paired devices reconnect using their remembered identities. The active device card on Home shows one-way audio latency, recent packet errors, and available player controls. Open **Connections** to see or forget saved devices. **Disconnect** also cancels recovery. **Refresh** rescans immediately and discovery also rescans every 30 seconds.

Use **Send** and **Receive** on the selected device card. VOW saves each device's settings independently. Turning both off closes both local audio streams. In duplex, VOW captures from its isolated monitor by default. Selecting a microphone for duplex requires headphone confirmation.

Source and output both default to **Auto**. Send can capture from a desktop output monitor, and playback follows the system output. Choose Source in the peer’s Home card while sending. Choose the output in Settings. VOW remembers that choice across service restarts. If the chosen output disconnects, playback waits for it to return. Select **Auto** to follow the system output again. The daemon registers a playback device named **VOW**. Route a media app to that device from your desktop audio settings. Send with **Source** set to **Auto** follows active audio routed to VOW. You can also select the VOW monitor explicitly. Connection setup and playback use UDP. Both peers send probes from the sockets that will carry their requests and audio, so stateful firewalls can admit replies.

A live route change or sound-device failure can briefly interrupt the affected audio direction. Capture and playback reopen independently when the sound server remains available. The UDP session stays connected through reroutes, pauses, and sound-device failures. A peer can pause sending without triggering a disconnect.

## Terminal controls

| Control | Action |
| --- | --- |
| Tab / Shift+Tab or ↑ / ↓ | Move focus or navigate a picker. |
| ← / → | Move between Connections and Settings when the top bar is focused. |
| Enter or Space | Activate the focused control or select an item. |
| Mouse hover / click / wheel | Select, activate, or scroll. |
| Drag the playhead | Preview a seek and apply it on release when the player supports seeking. |
| Enter, arrow keys, Enter on a playhead | Open, adjust, and commit a keyboard seek. Esc cancels. |
| Page Up / Page Down | Scroll the current view. |
| F1 / ? | Open help. |
| Esc | Close a picker or cancel a pending request. |
| D | Disconnect. |
| Q / Ctrl+C | Quit. |

Narrow terminals stack labels above values and scroll focused rows into view. The interface uses a neutral gray palette and highlights the selected control in white.

## Format and latency

- The desktop captures and renders 48 kHz PCM. Each primary packet carries 10 ms of new LC3 audio, normally in stereo. VOW can switch to mono when the bitrate budget is tight and can send copies of earlier audio to recover missing frames.
- Playback starts with a 20 ms reserve of decoded audio. The receiver adjusts network hold for late packets and playback rate for device-clock drift. PulseAudio, PipeWire, and hardware may negotiate different client buffer sizes. VOW limits device-wide latency changes to its virtual playback output.
- The active peer card shows one-way audio latency from capture to output presentation for each active direction. A range reflects the bounds of the available timing measurements. Audio packet errors use the latest 250 ms sample. The error rate includes late and missing packets and is unavailable when no audio is measured. During duplex audio, VOW shows the higher rate of the two measured directions. [PulseAudio stream buffering](https://www.freedesktop.org/software/pulseaudio/doxygen/streams.html)
- Android-originated audio follows Android's playback capture rules, including consent and the source app's capture policy. Protected app playback remains unavailable through the bridge. [Android playback capture rules](https://developer.android.com/media/platform/av-capture)
