# streamcast

Stream your screen over the LAN to browser viewers — Discord-style,
latency < 1 s, no viewer install. Rust + Iced GUI host with an
embedded web server.

## Quick start

```sh
cargo run --release            # GUI host
cargo run --release -- --headless --source screen --preset 720p30 --port 8080
```

Open the printed join URL (or `/qr.svg`) in any browser on the same
network. **Use `--release`** — debug builds add seconds of latency.

Sources: `screen` = real display (Wayland shows a picker dialog on
every start; X11 is direct). `synthetic` = test pattern, works
headless. Add `--pin 1234` to restrict joining to a PIN.

Viewers automatically get WebRTC (H.264 video + Opus audio), with
MJPEG fallback. Audio modes: `--audio off|system|mic|both|synthetic`
(GUI default: system+mic). The cursor can be hidden with
`--no-cursor`, and each viewer can pick its own quality in the
viewer page. Video encoding is libx264, or hardware VAAPI when
available (`--encoder auto|software|hardware`). GUI choices persist
to `config.toml`.

## Tests

```sh
cargo test --release
```

See [CHANGELOG.md](CHANGELOG.md).
