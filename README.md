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

## Install

```bash
./install.sh
```

This builds the app and installs it for your user only, with no root needed:

- the binary at `~/.local/bin/bt-audio-hub`
- a desktop entry, so **BT Audio Hub** shows in your app launcher with a
  "Play on all connected headsets" action
- an icon

Remove it with `./install.sh --uninstall`. That also stops the combined output if it's running.

Requires Rust to build, plus `pactl` (pipewire-pulse), `bluetoothctl`, `pipewire` and `setsid` at
runtime. On Arch: `sudo pacman -S pipewire pipewire-pulse libpulse bluez bluez-utils`.

## Run

Launch **BT Audio Hub** from your launcher, or:

```bash
bt-audio-hub                # open the app
bt-audio-hub --play-all     # also start playing on every connected headset right away
bt-audio-hub --tab combined # open on a specific tab (devices | combined | routing)
```

`--play-all` works well bound to a key.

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

## More than ~3 headsets: add a second adapter

One Bluetooth adapter shares its radio time between every headset on it. With 4–5 headsets,
especially with LDAC, packets arrive late and you hear cut-outs. Plug in a USB Bluetooth adapter
and use **Move to hciN** on the heaviest headsets. The app unpairs the headset from its current
adapter, you put the headset in pairing mode, and the app pairs and connects it through the new
adapter. The top bar shows how many audio headsets each adapter carries.

## Syncing tips

Start every device at 80 ms. Play something with clear beats and raise the delay on whichever
device is *ahead* until they line up. Bluetooth codecs add roughly 100–250 ms, so wired or HDMI
outputs usually need a much larger delay than Bluetooth ones.
