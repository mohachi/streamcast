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
incl. headless/Wayland/CI). `screen` = real display via X11/XWayland
(`scrap`, feature `capture-xcap`; native Wayland capture is a later
phase). Release builds stream 720p30 at ~30 fps; use `--release`.

## Tests

```sh
cargo test                     # 50+ unit tests + WS end-to-end integration
cargo test --no-default-features   # core only (no GUI/capture deps)
```

## Current transport

MJPEG-over-WebSocket (works in every browser today, ~3–11 Mbps on
LAN). The WebRTC signaling messages and `FrameSink`-style boundary are
already in place for the Phase-1 `str0m` SFU migration (VP8 → H.264).
