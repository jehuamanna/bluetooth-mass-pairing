# BT Audio Hub

An egui desktop app for Linux (PipeWire + BlueZ) to manage several Bluetooth headsets and
speakers and play audio on all of them at once.

## Features

- **Bluetooth**: scan, pair & connect, connect/disconnect, trust, remove, battery level,
  "connect all paired" (sequential, which is more reliable on one adapter), and a warning when 4+
  audio devices share one adapter.
- **Combined output**: a virtual sink (`bt_audio_hub_combined`) that plays on every ticked output,
  with per-device volume, mute and **delay** to line up devices with different latency.
- **Auto-rejoin**: a member that disconnects is dropped and re-attached automatically when it
  reconnects (while the app is running).
- **App routing**: move each playing app to any output, or to the combined output.

## Run

```bash
cargo run --release
```

Requires `pactl` (pipewire-pulse) and `bluetoothctl` on `PATH`. `--tab combined|routing` opens
a specific tab.

## How it works

All changes go through `pactl` / `bluetoothctl` on a background thread. The combined output is a
`module-null-sink`. Each device gets its own loopback (null-sink monitor to device), hosted in a
small detached `pipewire -c` process whose config is written to `$XDG_RUNTIME_DIR/bt-audio-hub/`.

**Why separate processes:** a Bluetooth headset only plays when it drives its own PipeWire graph.
`pactl load-module module-loopback` and `pw-loopback` force both halves of a loopback into one
`node.group`, which merges every device into one graph driven by one headset, so only that headset
plays. The loopbacks here give each half its own `node.group`/`node.link-group`, so every headset
keeps its own clock and the loopback resamples between them. Each device's delay is the loopback's
`target.delay.sec`.

While the combined output is on, the app keeps it as the default output. It also moves apps back
when WirePlumber switches them to a headset that just reconnected.

Settings live in `~/.config/bt-audio-hub/config.json`. The app rebuilds its state from PipeWire,
so restarting it never duplicates loopbacks. The combined output keeps running after you close the
app; turn it off in the app to remove it.

## Syncing tips

Start every device at 80 ms. Play something with clear beats and raise the delay on whichever
device is *ahead* until they line up. Bluetooth codecs add roughly 100–250 ms, so wired or HDMI
outputs usually need a much larger delay than Bluetooth ones.
