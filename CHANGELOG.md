# Changelog

All notable changes to this project are documented in this file.
Format based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.1.0] - 2026-12-19

Initial release: LAN screen sharing from a Rust/Iced host app to
browser viewers, targeting < 1 s glass-to-glass latency.

### Added

- Iced GUI host: start/stop streaming, presets (1080p60/30, 720p60/30),
  source picker, join URL with copy button and QR code (`/qr.svg`),
  live stats (viewers, fps, bitrate, encode time, frame age), optional
  join PIN (`--pin`).
- Capture sources:
  - Wayland via xdg-desktop-portal ScreenCast + PipeWire (Hyprland,
    GNOME, KDE, sway); picker dialog on every start, as Wayland requires.
  - X11 via `scrap`.
  - Synthetic animated test pattern (headless/CI-friendly).
  - Backend auto-selected from the session type.
- Browser viewer (single embedded file, no build step): WebRTC
  `<video>` with stats overlay, fullscreen, auto-reconnect; MJPEG
  `<canvas>` fallback with latest-frame-wins decoding.
- Transports:
  - WebRTC/H.264 primary — libx264 (ultrafast + zerolatency),
    webrtc-rs, encode-once RTP fan-out to per-viewer tracks
    (per-viewer SSRC/payload-type rewrite).
  - MJPEG-over-WebSocket fallback (automatic when WebRTC fails).
- Headless mode (`--headless --source … --preset … --port … --pin …`).
- Latency protections: drop-oldest bounded queues at every hop,
  adaptive resolution step-down under sustained encode overload
  (floor 360p), prominent warning on debug builds (use `--release`).
- Diagnostics: `/health` and `/stats` JSON endpoints;
  `cargo run --example screen_probe` capture probe.
- Tests: ~70 unit and integration tests, including a WebRTC loopback
  test where a real client peer connection receives RTP through the
  WebSocket signaling.

### Fixed

- Wayland stop → start left a zombie portal session (no picker dialog
  and black frames on restart): shared process-wide portal runtime
  with explicit session close on teardown and setup-error paths.
- App freeze when closing after stopping: pipeline stop no longer
  joins threads on the UI thread; PipeWire loop quits via an in-loop
  timer; portal setup is cancellable while its dialog is open.
- Multi-second browser latency from the MJPEG `<img>` decode queue:
  replaced with a latest-wins canvas decoder.
