# streamcast

Stream your screen over the LAN to browser viewers — Discord-style,
latency target < 1 s, viewers need only a browser tab. Rust + Iced GUI
(host), embedded web server, zero viewer install.

See **[PLAN.md](PLAN.md)** for architecture, roadmap (WebRTC/`str0m`
is Phase 1), and status.

## Quick start

```sh
cargo run --release            # GUI host
# or headless:
cargo run --release -- --headless --source synthetic --preset 720p30 --port 8080
cargo run --release -- --headless --source screen   --preset 1080p30 --port 8080 --pin 1234
```

Then open the printed join URL (`http://<your-lan-ip>:8080[/qr.svg]`)
in any browser on the same network.

**Sources:** `synthetic` = animated test pattern (works everywhere,
incl. headless/CI). `screen` = real display, backend chosen by
session: **Wayland** (xdg-desktop-portal ScreenCast + PipeWire — a
source-picker dialog appears on every start, as Wayland requires;
verified on Hyprland at 1920x1080 ~35 fps) or **X11** (`scrap`).
Diagnose capture with `cargo run --example screen_probe --release`
(saves a frame to `/tmp/opencode/screen-probe.png`). Use `--release`.

## Tests

```sh
cargo test                     # 50+ unit tests + WS end-to-end integration
cargo test --no-default-features   # core only (no GUI/capture deps)
```

## Current transport

MJPEG-over-WebSocket (works in every browser today, ~3–11 Mbps on
LAN). Measured pipeline (synthetic, release): encode 20 ms /
frame-age 23 ms @720p30; 52 ms / 61 ms @1080p30. The viewer uses a
latest-wins canvas decoder (no decode queue drift) and shows
encode/age stats live. If encoding can't keep up (old CPU, debug
build), resolution steps down automatically (floor 360p). **Use
`--release`** — debug builds encode ~10x slower and add seconds of
latency (the app warns about this at startup). The WebRTC signaling messages and `FrameSink`-style boundary are
already in place for the Phase-1 `str0m` SFU migration (VP8 → H.264).
