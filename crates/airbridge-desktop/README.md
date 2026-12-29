# myvow audio service

The Qt desktop app controls this private user service over the Unix socket at
`$XDG_RUNTIME_DIR/vow/control.sock`. The service owns discovery, pairing, audio
routes and media integration. Closing the window leaves the connection running.
Use the service shipped with the Arch package to start it at login.

## Stream mixer

The mixer lists uncorked playback streams on every PulseAudio output, including
native PipeWire streams exposed by pipewire-pulse. It skips myvow’s own audio.
MPRIS transport controls are independent, so a program without a media player
interface can still have a volume slider. A connected peer can see application
names, available media or window titles, levels and mute states for up to 128
streams. It can adjust streams that the server marks as writable.

myvow saves successful slider changes to
`$XDG_CONFIG_HOME/vow/pairing/stream-volumes.json` (normally under
`~/.config`). It prefers application IDs and falls back to executable, client or
node names, stream restore IDs and finally stream titles when necessary. Multiple
streams sharing an identity and media role get separate slots in opening order.
If identical streams reopen in a different order, their saved levels follow the
slots. A live stream keeps its slot when paused or moved to another output.

## Local diagnostics

The systemd user journal records connection interruptions, recovery, audio
worker failures and playback or capture gaps. To inspect recent samples, run

```sh
journalctl --user --since '1 hour ago' -g 'VOWAudio'
```

Gap rows include the Unix time in milliseconds, packet counters, queue depth,
round-trip time and frame totals. Continuous disturbances produce at most one
`audio_gap` row per second. Counters are cumulative for the current session or
audio worker. A late or lost packet can be repaired before playback, so an
event alone does not establish an audible dropout. The new rows contain no
audio, peer addresses or track names. Journal retention follows the host's
systemd configuration.

## Developer checks

Run from the repository root with a working Rust toolchain and libpulse.
PipeWire integrations also use the PipeWire headers during compilation.

```sh
cargo test --locked --release -p airbridge-desktop
cargo run --locked --release -p airbridge-desktop --bin myvow -- --smoke
cargo run --locked --release -p airbridge-desktop --bin myvow -- --devices
```

The installed `myvow` executable also dispatches the GUI (default and `--login`).
The GUI module is a package-owned Qt shared library, loaded only for those GUI
requests. Headless daemon, media session and bounded artwork helpers are
re-executions of the same native binary and do not load Qt.

The smoke test exercises stereo LC3 over loopback without using audio hardware.
The device probe lists available PulseAudio inputs and outputs. For a local
development instance, stop the packaged service first and use the same build
command with `--daemon`.
