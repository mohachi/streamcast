# Changelog

All notable changes to this project are documented in this file.
Format based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- App icon (`assets/streamcast.svg`): brand-blue tile with a white
  screen/play glyph and broadcast arcs. The egui shell embeds the
  512 px PNG as its window icon; Linux installs get a hicolor set
  plus `streamcast.desktop`; Android gets an adaptive launcher icon
  (vector foreground + background color) with legacy mipmap
  fallbacks.

- CI/CD (GitHub Actions): pushes/PRs run fmt (enforced), clippy
  (warn-only), the full test suite + release build, and an Android
  job (NDK 27 + cargo-ndk → APK). Tagging `v*` publishes a GitHub
  Release with a Linux **tarball** (binary + desktop entry + icons;
  no .deb), a debug-signed APK, `SHA256SUMS`, and notes extracted
  from this changelog.

- Android fullscreen viewer: a **Fullscreen** button plays the stream
  alone in landscape with the system bars hidden; tapping the video
  toggles the overlay controls, back exits fullscreen first, and the
  activity handles rotation itself (`configChanges`) so the decoder
  and stream keep running across the flip. The viewer aspect-fits the
  decoded frame in both orientations.

- Phase 2: audio over WebRTC (Opus, 48 kHz stereo, 20 ms frames via
  libopus). Modes `--audio off|system|mic|both|synthetic` (GUI picker,
  default system+mic): system output and microphone are captured via
  `parec` (PipeWire-Pulse monitor/source), mixed with clamping, and
  fanned out per-viewer like video. Unavailable legs fall back to
  silence with a note. Viewer gets an "Enable sound" button
  (autoplay policy) and audio stats.
- Cursor toggle (`--no-cursor` / GUI button): Wayland portal switches
  `CursorMode::EMBEDDED` ↔ `HIDDEN`; the synthetic pattern draws (or
  omits) its animated cursor accordingly.
- Per-viewer quality: the viewer's quality selector sends
  `set_quality`; MJPEG viewers get a private JPEG re-encode at that
  quality from a raw-frame hub, WebRTC viewers below the threshold
  switch live to an on-demand half-resolution low tier (quarter
  bitrate) with forced keyframes.
- Hardware encode: `--encoder auto|software|hardware` — VAAPI via an
  ffmpeg `h264_vaapi` subprocess (rawvideo in, Annex-B out, AUD-split
  access units, process restart on keyframe requests). The encoder
  probes itself at startup and falls back to libx264 with a note when
  no VAAPI driver/device is present.
- Custom headless geometry: `--width/--height/--fps/--bitrate-kbps`
  override the preset (validated like builtin presets).
- Settings persistence: `config.toml` (loaded at startup, CLI flags
  override, GUI saves on Start).
- Stats: audio packet/byte counters and the active encoder backend
  in `/health`, `/stats`, the GUI, and WS stats messages; ICE
  candidates now carry their SDP mid/m-line index (audio m-line).
- Phase 3A (native app-to-app transport): LAN multicast publishing
  and discovery. The publisher's paced RTP stream (H.264 + Opus,
  encoded once) is also sprayed to a per-stream group in
  239.192.0.0/14 (TTL=1) via socket2, and advertised over mDNS-SD
  (`_streamcast._udp.local.`, TXT carries multicast ip:port and
  the browser URL) so native instances discover each other with
  no manual addresses. A receiver module joins the group,
  depacketizes (STAP-A/FU-A reassembly) into access units behind
  a `VideoDecoder` trait; `examples/mcast_probe.rs` proves the
  path end-to-end (discover → join → reassemble → decode). The
  publisher now encodes even with zero browser viewers when
  multicast is active. Follow-ups: egui grid shell (3C), Android
  (3D), Windows/macOS capture (3B), iOS (3E).
- Phase 3D (Android): native Kotlin shell over the Rust core
  (`src/core_api.rs` + JNI bridge `src/android_jni.rs`, built to
  `libstreamcast.so` with cargo-ndk). The app holds a
  `WifiManager.MulticastLock`, discovers publishers via mDNS,
  views multicast streams decoded by MediaCodec onto a
  `TextureView` (a `SurfaceView` rendered pure black on MTK/MIUI
  despite frames queuing at full rate; Opus is received but not
  yet decoded), and can publish its own screen via
  MediaProjection + MediaCodec encoder feeding access units into
  the core (multicast + mDNS advertisement; a `mediaProjection`
  foreground service satisfies the targetSdk-34 MediaProjection
  rule, and CSD SPS/PPS is prepended to every keyframe so
  late-joining receivers can decode). Both directions validated
  on a Redmi 9A (Android 11, 32-bit build — hence arm64-v8a +
  armeabi-v7a): desktop→phone viewing renders, and a phone
  publish was discovered, received and decoded by the desktop
  probe. Browser viewing of phone publishes needs the core
  HTTP/WebRTC server surface — later. Desktop build
  unchanged: libx264 moved behind its own `x264` feature and
  libopus FFI is stubbed on Android, so the core builds without
  either native library. See `android/README.md` for the build
  (JDK 21 + SDK 35 + NDK 27 + cargo-ndk).
- Phase 3C (desktop egui shell): the Iced host is replaced by an
  egui/eframe window (wgpu backend — the glow backend triggers
  Hyprland's "Application Not Responding" ping-timeout dialog
  when the window's workspace is left). The left panel shares
  this screen (preset/source/audio/encoder/cursor, browser join
  URL with a Copy button, live stats); the main area is a grid
  of LAN tiles discovered via mDNS — press Watch on any stream
  to view it right there at low latency, decoded by per-tile
  ffmpeg workers into normalized 640x360 textures. A synthesized
  "You" tile previews your own publication (same-process mDNS
  browse doesn't deliver our own advertisement, so it is built
  from the hub's multicast config). Remote audio is counted per
  tile but not played back yet. `StreamcastCore` gained
  multi-session receive (`start_receive_for` / `poll_unit_for`)
  alongside the single-session JNI API.

### Changed

- UI mockup adopted in both shells (chat-app metaphor for
  streaming only: home = nearby streams list, opening a stream =
  one viewer, sharing = pinned "You" entry). Dark palette
  (`#0E1116` background, `#171C23` surface, `#3D7BFD` accent, red
  LIVE), rounded cards, per-stream avatar colors hashed from the
  instance id.
  - egui (PC): sidebar with the Share card and nearby list, single
    viewer in the main area (the tile grid is gone), preset/source/
    audio/encoder as dropdowns, stats collapsed into the Share card.
  - Android: chat-style home with the pinned "You" card, nearby
    stream cards, broadcast FAB and a full-screen viewer overlay
    (top bar with name/LIVE, bottom "Stop watching" strip). The
    "You" card has ONE toggling button — "Go live" opens a settings
    panel (preset chips, audio/encoder rows) and becomes "Stop"
    while publishing; the two never show at once. Presets map to
    capture size, encoder fps and bitrate. Still dependency-free
    platform views styled like Material 3 (no AndroidX artifacts).

### Fixed

- Fine-tuning batch: exited streams now disappear from every shell
  and static screens no longer stream seconds behind.
  - Discovery removals never matched: mdns-sd's
    `ServiceRemoved` is `(type_domain, instance_fullname)` in
    practice, but the browse thread took the first field as the
    fullname, so `Removed("_streamcast._udp.local.")` matched no
    tile/entry and exited publishers stacked forever. The browses
    now map fullname → TXT instance id (the key shells use) and a
    150 s staleness expiry synthesizes removals for crashed
    publishers that never withdrew.
  - Graceful exits actually withdraw now: `Advertiser::unregister`
    waits for mdns-sd to finish sending goodbye records, and
    `PipelineHandle::stop_and_wait` keeps the process alive until
    the pipeline thread has done it (headless Ctrl-C and window
    close; the Stop button keeps the async detach).
  - ~2 s lag on a static screen: Wayland capture is damage-driven,
    and the VAAPI encoder holds a frame until the next one arrives
    (the AUD splitter releases an AU only when the NEXT AU's
    delimiter shows up), so each frame waited for the next screen
    change. The pipeline now waits at most one frame interval for
    a capture (`FrameSource::next_frame_timeout`) and, when H.264
    consumers exist but the screen is idle, re-encodes the last
    frame as a duplicate tick: identical P-frames are tiny, the
    encoder FIFO stays drained and the RTP clock runs at wall
    rate. Duplicates skip the MJPEG encode.
  - Android: the screen no longer sleeps while watching
    (`FLAG_KEEP_SCREEN_ON`), a stream that exits stops the viewer
    and blanks the last frame (TextureView hidden; previously the
    frozen frame stayed visible), decoded frames are drained on
    receive timeouts too (a decoded frame used to wait for the
    NEXT AU before being rendered), and the sticky publish
    notification is tappable with explicit **Open** and **Stop**
    actions (activity `singleTop` + `onNewIntent`; Stop routes to
    `stopPublish`). Republishing after a stop works again: the
    core's multicast sender is one-shot per process, so the
    allocated group:port is reused instead of re-starting it
    (previously the second share failed with "multicast already
    started").
  - egui: a watched tile that goes silent for 5 s clears back to
    "Waiting for video…" instead of freezing on its last frame.
  - The staleness expiry false-fired on LIVE streams: mdns-sd never
    re-emits `ServiceResolved` for an already-resolved service, so
    every stream "exited" exactly 150 s after discovery (viewer
    stopped, list cleared to "no streams found yet" every ~2.5
    minutes). The browse thread now re-subscribes every 60 s: a fresh
    browse re-resolves everything still alive from cache/network,
    refreshing last-seen, while genuinely dead services stay silent
    and expire.
  - Sender media clock ran FASTER than wall time (+8–19 ms/s at
    720p60, measured by the hub's media-clock watchdog), compressing
    the receiver's PTS so frames were flushed/jumped. Two distortions
    removed: non-positive capture deltas (AUs sharing one capture
    stamp) were floored to 1 ms of media time each, and a stale
    timestamp reference survived encoder recreation. Non-positive
    deltas now contribute zero media time (the next real frame closes
    the gap exactly), the reference resets when an encoder is
    recreated, and long gaps pass uncapped (capping lost media time
    permanently, growing receiver lag). Residual skew: ~+0.5 ms/s.
- Viewer page dead on arrival ("connecting…" forever on phones): a
  stray extra `}` in the Phase 2 audio-stats edit made the whole
  viewer script a SyntaxError, so it never even opened the WebSocket.
  Added a bracket-balance regression test for the embedded script and
  fixed the audio stats line (Chrome audio stats have no
  `framesDecoded`; now shows received packets).
- VAAPI encoder probe always failed (fell back to libx264 even with a
  working driver): `h264_vaapi` holds the first frame before emitting
  an access unit and the AUD splitter needs the next AU's delimiter,
  so the one-frame probe could never succeed. Probe now feeds frames
  until an AU arrives.
- ~2 s to first frame and freezing at stream start: the join IDR was
  published before ICE/DTLS bound the viewer's track, write failures
  dropped it, and the viewer starved on P-frames until the next GOP
  keyframe (Chrome PLI loop). Forwarders now retry writes briefly
  and the hub forces a fresh keyframe on `Connected`.
- False adaptive step-downs and stalls: encoder (re)creation probing
  blocked the pipeline thread and spiked the encode-time EMA (e.g.
  permanent 720p→540p after 68 ms). VAAPI creation is now probe-free
  with a no-output watchdog + software fallback; step-down cooldown
  resets on creation.
- Wasted encode budget: JPEG was encoded every frame even with zero
  MJPEG viewers. The pipeline now encodes JPEG only while a viewer
  is on the MJPEG path (frame age at 720p30: 38 ms → 12 ms).
- RTP timestamps now use actual capture cadence instead of the fixed
  preset interval, keeping browser jitter buffers honest.
- Sender stuck at ~17 fps on 1080p60 (blurry step-down box, choppy
  clock): the per-frame CPU resize (1920×1080→1440×810 measured at
  ~50 ms) capped the pipeline, while the adaptive step-down signal
  (timed after the resize, and excluding the now-asynchronous VAAPI
  handoff) read 0.5 ms and never stepped down further. The pipeline
  now times from before any resize, skips the CPU resize entirely on
  the VAAPI path (GPU `scale_vaapi` from the full capture frame),
  and lazy-resizes only for MJPEG/software paths. VAAPI rate control
  is pinned to CBR with `maxrate = bitrate` (measured output locks
  to target, e.g. 2.50 Mbps @720p30, 8.0 Mbps @1080p60).
- Growing behind-live lag after any stall (phone clock test drifts
  further every hiccup): Chrome sheds buffered lag only slowly (or
  never without jitter-buffer-target support), so stalls accumulated.
  The viewer now watches instantaneous jitter-buffer delay and
  renegotiates a fresh session at the live edge when >300 ms behind
  for two consecutive seconds. VAAPI stdin also moved behind a
  writer thread so ffmpeg hiccups can never block the pipeline.
- Phone browsers showed no picture until tapping "Enable sound":
  unmuted autoplay is blocked there, leaving the video paused (and
  accruing behind-live lag) until a user gesture. The viewer now
  starts muted (autoplay allowed, frames flow immediately) and the
  button unmutes on tap; it also caps the receiver jitter buffer
  where supported and its stats line now shows live bitrate and
  jitter-buffer delay instead of a cumulative average.
- Growing lag / clock drift on the phone viewer (≈ +1.5 ms/s on
  Ethernet with audio on *or* off): encoder output arrives in
  bursts (VAAPI/ffmpeg batching, bursty capture delivery), which
  biases Chrome's clock-skew estimator into steadily increasing
  behind-live lag. The hub now paces departures once per tier on
  the *absolute* capture clock — each packet is released at
  `captured_at + lead`, where the lead adapts to the measured
  capture→publish delay (EWMA + 30 ms, clamped 50–150 ms); overdue
  packets go immediately. (A chained per-viewer pacer was tried
  first and measured to be worse: it integrates arrival jitter
  into a random-walking departure phase and froze Chrome's
  decoder after ~15 s at 1080p60.) Pacing activity is logged at
  debug (`hub pacer ...`), and `STREAMCAST_NO_PACER=1` disables it
  for A/B tests. Relatedly, each AU's RTP duration is now derived
  from successive AU capture timestamps instead of reusing the
  current frame's delta for every AU in a VAAPI batch, which
  systematically over-advanced media time (~0.2 ms/frame).
- Audio pacing drift: the audio thread reset its 20 ms schedule
  (`next = now`) whenever it fell behind, permanently shifting
  publish cadence vs the fixed 960-sample RTP increments. It now
  keeps the schedule and lets buffered blocks catch up (resync
  only after a >1 s stall).
- Wayland capture copy: the BGRA→RGBA swizzle is now single-pass
  (memcpy fast path for no-swap formats, u32 SWAR byte-swap
  otherwise; 1920×1080 BGRA ≈2.6 ms → ≈1.9 ms/frame) and
  `captured_at` is stamped at buffer dequeue *before* the copy
  instead of after. The PipeWire callback also now counts
  produced vs overwritten-unconsumed frames and logs production
  rate/avg swizzle time at debug (`pipewire production: ...`),
  which distinguishes a portal-side delivery cap from
  consumption-side limits (the ~26 fps seen on Hyprland/xdph is
  still under investigation; synthetic-source runs sustain the
  full preset rate).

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
