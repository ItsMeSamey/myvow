# VoiceOver Wi-Fi for Linux

The terminal client sends or receives live audio with one peer over UDP on the same LAN. It uses a running PulseAudio server or PipeWire's PulseAudio server (`pipewire-pulse`) for audio. The Linux build links to `libpulse.so.0` and works without the PulseAudio development package, `pactl`, `parec`, or `pacat`.

```sh
cargo run --locked --release -p airbridge-desktop
cargo run --locked --release -p airbridge-desktop -- --devices
cargo run --locked --release -p airbridge-desktop -- --smoke
```

`--devices` lists capture sources and playback outputs with their Pulse names. The backend honors `PULSE_SERVER` through libpulse. `--smoke` uses two ephemeral loopback sockets and checks pairing and exact stereo PCM in both directions. It runs without an audio server or terminal, provided `libpulse.so.0` is installed.

## Connect to a peer

Select a peer under **Nearby devices** on the same IPv4 LAN, then activate **Connect** under **Connection**. The recipient can **Accept** or **Decline** under **Connection**. Accept requests from devices you recognize. The audio host prefers UDP 49760 and automatically uses an available port when needed. Android is preferred as the audio host in a mixed Android–Linux pair.

Choose **Audio direction** before or during a connection. **Send** opens capture only, **Receive** opens playback only, and **Paused** closes both local streams. A **Desktop** capture source sends the whole mix of the selected output. **Duplex** requires a local input source and headphone confirmation. Use headphones on both devices to avoid feedback.

A live route change closes the previous Pulse streams before opening the requested streams on their selected devices. This can cause a brief local interruption. The UDP session stays connected through reroutes, pauses, and sound-device failures. A peer can pause sending without triggering a disconnect. The receive buffer target is set when the UDP session starts.

## Terminal controls

| Control | Action |
| --- | --- |
| Tab / Shift+Tab or ↑ / ↓ | Move focus or navigate a picker. |
| Enter or Space | Activate the focused control or select an item. |
| Mouse click / wheel | Activate a row or scroll. |
| Page Up / Page Down | Scroll the current view. |
| F1 / ? | Open help. |
| Esc | Close a picker or cancel a pending request. |
| D | Disconnect. |
| Q / Ctrl+C | Quit. |

Narrow terminals stack labels above values and scroll focused rows into view. `NO_COLOR=1` uses the terminal palette and keeps the focus marker.

## Format and latency

- The stream uses 48,000 frames per second, with two signed 16-bit little-endian samples per frame. Each 120-frame packet carries 480 PCM bytes and represents 2.5 ms. Continuous PCM is 1.536 Mbit/s per direction before transport overhead.
- The **Receive buffer target** accepts 1–8 packets (2.5–20 ms). Its default is 2 packets (5 ms). The client also requests a 5 ms Pulse record fragment and a 5 ms playback target, with a 2.5 ms playback prebuffer and minimum request. PulseAudio, PipeWire, and hardware may negotiate other values. The client's Pulse write and capture work per iteration is bounded.
- The session screen shows the peer name, selected audio routes, audio packet counters, local capture drops in frames, and the network round trip. Receive modes also show playback underruns and queued audio in milliseconds. Local capture drops include whole frames rejected by the bounded core capture queue or skipped when a capture fragment exceeds the worker's processing budget. Missing playback samples are filled with silence. End-to-end audio latency also depends on both devices, the receive buffer target, scheduling, and the LAN. [PulseAudio stream buffering](https://www.freedesktop.org/software/pulseaudio/doxygen/streams.html)
- Android-originated audio follows Android's playback capture rules, including consent and the source app's capture policy. Protected app playback remains unavailable through the bridge. [Android playback capture rules](https://developer.android.com/media/platform/av-capture)
