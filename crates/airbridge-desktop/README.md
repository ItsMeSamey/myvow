# VoiceOver Wi-Fi for Linux

The terminal client sends or receives live audio with one peer over UDP on the same LAN. It uses a running PulseAudio server or PipeWire's PulseAudio server (`pipewire-pulse`) for audio. The Linux build links to `libpulse.so.0` and works without the PulseAudio development package, `pactl`, `parec`, or `pacat`.

```sh
cargo run --locked --release -p airbridge-desktop
cargo run --locked --release -p airbridge-desktop -- --devices
cargo run --locked --release -p airbridge-desktop -- --smoke
```

`--devices` lists capture sources and playback outputs with their Pulse names. The backend honors `PULSE_SERVER` through libpulse. `--smoke` uses two ephemeral loopback sockets and checks pairing and exact stereo PCM in both directions. It runs without an audio server or terminal, provided `libpulse.so.0` is installed.

## Connect to a peer

1. Keep **Connect** open on both devices. Nearby devices appear automatically on the same trusted IPv4 LAN when mDNS multicast and direct connections between devices are allowed.
2. Choose compatible audio directions and routes. Select a nearby device to send a request. The recipient chooses **Accept** or **Decline**. There are no addresses or keys to enter. Discovery names are not verified, so accept only requests you recognize.

**Local audio listen port** defaults to UDP 49760. Only the audio host uses its configured port. Android is preferred as the audio host in a mixed Android–Linux pair, regardless of audio direction.

| Local direction | Audio route | Peer direction |
| --- | --- | --- |
| Send (initial setting) | Capture only. A **Desktop** source is the whole mix of one output's monitor. An **Input** source can be a microphone or line input. | Receive |
| Receive | Playback only, to the selected output. | Send |
| Duplex | Capture from a selected input and play to a selected output. Both users should use headphones. This client requires local headphone confirmation and excludes monitors from the duplex picker. | Duplex |

Capture and playback streams open after the peer pairs and close when the core reports that the peer has left, on disconnect, or on an audio failure. The client pins streams to their selected Pulse devices. For a device change, disconnect, rescan, and select the desired route. A monitor includes every application routed to its output. Route those applications to a separate output when a separate mix is needed. External audio loopbacks or speaker-to-microphone sound can still cause feedback in duplex.

## Terminal controls

| Control | Action |
| --- | --- |
| Tab / Shift+Tab or ↑ / ↓ | Move focus. In a picker, ↑ / ↓ moves through choices. |
| Enter or Space | Activate a setup or session control, or choose an item in a picker. Use Enter to save text. |
| Mouse click / wheel | Activate a visible row, place the cursor in an editor, or scroll the current view. |
| Page Up / Page Down | Scroll the current view. |
| Esc | Dismiss the current panel or cancel an edit. |
| F1 / ? | Open help. F1 also works while editing. |
| D | Disconnect from the session screen. |
| Q / Ctrl+C | Quit from the main screen. Ctrl+C also works in panels. |

Narrow terminals stack labels above values and scroll focused rows into view. `NO_COLOR=1` uses the terminal palette and keeps the focus marker.

## Format and latency

- The stream uses 48,000 frames per second, with two signed 16-bit little-endian samples per frame. Each 120-frame packet carries 480 PCM bytes and represents 2.5 ms. Continuous PCM is 1.536 Mbit/s per direction before transport overhead.
- The **Receive buffer target** accepts 1–8 packets (2.5–20 ms). Its default is 2 packets (5 ms). The client also requests a 5 ms Pulse record fragment and a 5 ms playback target, with a 2.5 ms playback prebuffer and minimum request. PulseAudio, PipeWire, and hardware may negotiate other values. The client's Pulse write and capture work per iteration is bounded.
- The session screen shows the peer name, selected audio routes, audio packet counters, local capture drops in frames, and the network round trip. Receive modes also show playback underruns and queued audio in milliseconds. Local capture drops include whole frames rejected by the bounded core capture queue or skipped when a capture fragment exceeds the worker's processing budget. Missing playback samples are filled with silence. End-to-end audio latency also depends on both devices, the receive buffer target, scheduling, and the LAN. [PulseAudio stream buffering](https://www.freedesktop.org/software/pulseaudio/doxygen/streams.html)
- Android-originated audio follows Android's playback capture rules, including consent and the source app's capture policy. Protected app playback remains unavailable through the bridge. [Android playback capture rules](https://developer.android.com/media/platform/av-capture)
