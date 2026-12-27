# gliff-embed

Headless Gliff client bridge for terminal and workspace hosts such as [herdr-app](https://github.com/herdrdev/herdr-app) (`native_surface(name)` over Linux/WGPU).

## Features

- Connects to `gliff-server --stdio` over SSH (`gliff-transport`) without GTK4.
- Decodes H.264 frames to packed BGRA8 via CPU (`gliff-sw`).
- Streams decoded frames over `HSF1` to `<app_home>/native-surface.sock` (`88`-byte header + BGRA8 pixels -> 8-byte `seq` ack).
- Receives debounced resize, pointer motion/buttons/axis, and raw Linux evdev keycodes over `HSI1` (NDJSON).
- Syncs local Wayland clipboard (`ext-data-control-v1`) bidirectionally via `hypr-input::Clipboard` unless `--no-clipboard` is passed.

## Build

```sh
cargo build --release -p gliff-embed
```

## Usage

```sh
./target/release/gliff-embed \
  --socket "$HERDR_APP_HOME/native-surface.sock" \
  --surface gliff-poc \
  --headless \
  dorneles@omarchy-hp
```
