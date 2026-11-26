# VOW Voiceover Wi-Fi for Linux

The VOW terminal client sends or receives live audio with one peer over UDP on the same LAN. It uses a running PulseAudio server or PipeWire's PulseAudio server (`pipewire-pulse`) for audio. The Linux build links to `libpulse.so.0` and works without the PulseAudio development package, `pactl`, `parec`, or `pacat`.

```sh
cargo run -p airbridge-desktop
cargo run -p airbridge-desktop -- --devices
cargo run -p airbridge-desktop -- --smoke
```

`--devices` lists capture sources and playback outputs with their Pulse names. The backend honors `PULSE_SERVER` through libpulse. `--smoke` uses two ephemeral loopback sockets and checks pairing and exact stereo PCM in both directions. It runs without an audio server or terminal, provided `libpulse.so.0` is installed.

## Pair a peer

1. In **Host**, choose an audio direction and start hosting. The host binds to UDP `0.0.0.0:49760` by default. Change **Local bind address** to listen on a particular local address or to use another port. Port `0` requests an ephemeral port.
2. On the host, share a **Host address** reachable by the peer. Use **Reveal pairing key** or **F2** to read the fresh 64-character key and share it privately. The key hides after 30 seconds, on dismissal, or when a supporting terminal reports focus loss. Terminal recording can retain anything shown during the reveal.
3. On the other device choose **Join**, enter the host IP and port, and paste the key into the masked editor. Use `[IPv6]:port` for an IPv6 address. The joiner defaults to a wildcard bind in the host's address family with an ephemeral port. Pair **Send ↔ Receive** or **Duplex ↔ Duplex**.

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
| F2 | Reveal the active host key. |
| D | Disconnect from the session screen. |
| Q / Ctrl+C | Quit from the main screen. Ctrl+C also works in panels. |

Narrow terminals stack labels above values and scroll focused rows into view. `NO_COLOR=1` uses the terminal palette and keeps the focus marker. Terminals that support bracketed paste can paste a key in one action.

## Format and latency

- The stream uses 48,000 frames per second, with two signed 16-bit little-endian samples per frame. Each 120-frame packet carries 480 PCM bytes and represents 2.5 ms. Continuous PCM is 1.536 Mbit/s per direction before transport overhead.
- The **Receive buffer target** accepts 1–8 packets (2.5–20 ms). Its default is 2 packets (5 ms). The client also requests a 5 ms Pulse record fragment and a 5 ms playback target, with a 2.5 ms playback prebuffer and minimum request. PulseAudio, PipeWire, and hardware may negotiate other values. The client's Pulse write and capture work per iteration is bounded.
- The session screen shows peer and bind addresses, selected audio routes, audio packet counters, local capture drops in frames, and the network round trip. Receive modes also show playback underruns and queued audio in milliseconds. Local capture drops include whole frames rejected by the bounded core capture queue or skipped when a capture fragment exceeds the worker's processing budget. Missing playback samples are filled with silence. End-to-end audio latency also depends on both devices, the receive buffer target, scheduling, and the LAN. [PulseAudio stream buffering](https://www.freedesktop.org/software/pulseaudio/doxygen/streams.html)
- Use a unicast address and a reachable UDP port. The TUI lists local candidate addresses for a wildcard bind, and the peer needs an address reachable on its own network. The client has no relay or automatic peer discovery.
- Android-originated audio follows Android's playback capture rules, including consent and the source app's capture policy. Protected app playback remains unavailable through the bridge. [Android playback capture rules](https://developer.android.com/media/platform/av-capture)
