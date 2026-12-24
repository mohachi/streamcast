<p align="center">
  <img src="assets/streamcast.svg" width="96" alt="streamcast icon">
</p>

# streamcast

**Stream your screen over your local network — to any browser, or to
other streamcast apps — with no installs for viewers, no cloud, and
no internet needed.** Think Discord screen sharing, but on your own
LAN: typical latency is well under a second.

- The **host** runs the streamcast desktop app (Linux) or the
  streamcast Android app.
- **Viewers** just open a URL in a browser (phone, tablet, TV,
  laptop — nothing to install), or watch from the streamcast app on
  another PC / Android device, where nearby streams appear
  automatically.

> **Status:** pre-release (`1.0.0-alpha` series). The Linux host
> (Wayland + X11) and the Android app are working; Windows/macOS
> screen capture is planned but not implemented yet.

## Install

### Prebuilt downloads

Grab the latest build from
[**Releases**](https://github.com/mohachi/streamcast/releases):

- **Linux:** download `streamcast-<version>-linux-x86_64.tar.gz`,
  extract it, and run the `streamcast` binary inside:

  ```sh
  tar xzf streamcast-*-linux-x86_64.tar.gz
  cd streamcast-*-linux-x86_64
  ./streamcast            # GUI host
  ```

  The tarball also contains a `.desktop` entry and icons if you want
  a launcher/menu entry (`share/applications/`, `share/icons/`).

- **Android:** download `streamcast-<version>.apk` and sideload it
  (allow installs from your browser/files app if Android asks).
  Pre-release APKs are debug-signed for testing — if an update
  refuses to install, uninstall the old app first, then install the
  new one.

### Build from source

Needs Rust (stable) and the system libraries below (Debian/Ubuntu
package names shown; use your distro's equivalents):

```sh
sudo apt install libx264-dev libpipewire-0.3-dev libdbus-1-dev \
  libx11-dev libxcb1-dev libxcb-shm0-dev libxcb-randr0-dev \
  libxkbcommon-dev libwayland-dev libopus-dev libclang-dev ffmpeg
git clone https://github.com/mohachi/streamcast.git
cd streamcast
cargo build --release
./target/release/streamcast
```

**Always use `--release` builds for live streaming** — debug builds
are ~10× slower to encode and add seconds of latency.

Runtime extras: `ffmpeg` must be on your `PATH` for hardware (VAAPI)
encoding, and `parec` (PulseAudio/PipeWire-Pulse tools) for
system/microphone audio capture.

## Quick start (GUI)

1. Launch `streamcast` — a window opens showing your own **“You”**
   card and any streams already being shared nearby.
2. On the “You” card, tap **Go live** and pick your settings:
   **Preset** (resolution quality), **Source**, **Audio**,
   **Encoder**, and whether to show the cursor.
3. The app prints a join URL and shows the same address with a
   **Copy** button (and a QR code at `/qr.svg` on the web page).
   Send it to whoever should watch, or just open it yourself.
4. Viewers open the link on any device on the same network —
   **no account, no install**. Tap **Enable sound** in the viewer
   page if you want audio (browsers require a tap before playing
   sound).

Optional but recommended: set a **PIN** when going live so only
people with the PIN can join.

## Ways to watch

| Viewer | How | Audio |
|---|---|---|
| **Browser** (any device) | Open the join URL; quality picker + fullscreen in the page | ✅ WebRTC audio (tap *Enable sound*) |
| **Desktop app** (Linux) | Streams on the LAN appear in the sidebar automatically — press **Watch** | Video only for now¹ |
| **Android app** | Nearby streams appear in the list — tap one; **Fullscreen** plays it alone in landscape | Video only for now¹ |

¹ Audio playback in the native apps is not implemented yet — the apps
receive and count the audio packets but don't play them. Browser
viewers get the full picture (video + sound). The Android app can
also **publish its own screen** (Android asks for screen-capture
consent): other streamcasts discover it automatically.

All viewers and the host must be on the same LAN (same Wi-Fi or
wired network). Nothing goes over the internet.

## Going live: presets and settings

Capture presets (target bitrates are for the WebRTC stream):

| Preset | Resolution | FPS | Bitrate |
|---|---|---|---|
| `1080p60` | 1920×1080 | 60 | 8000 kbps |
| `1080p30` | 1920×1080 | 30 | 4500 kbps |
| `720p60` | 1280×720 | 60 | 4000 kbps |
| `720p30` | 1280×720 | 30 | 2500 kbps |

`720p60` is the sweet spot for most Wi-Fi networks and phones;
reach for `1080p60` on wired/gigabit LANs with capable decoders.

- **Source:** `screen` = your real display (Wayland shows the
  system screen-picker dialog each time you go live; X11 captures
  directly). `synthetic` = animated test pattern — handy for
  checking the pipeline without sharing your screen, and it works
  on headless machines.
- **Audio:** `off` · `system` (your computer's sound output) ·
  `mic` (microphone) · `both` (system + mic, the default) ·
  `synthetic` (test tone). If a chosen source isn't available,
  that leg silently becomes silence and the app says so.
- **Encoder:** `auto` (default) uses hardware VAAPI encoding when
  available and falls back to software libx264; `software` /
  `hardware` force one or the other.
- **Cursor:** shown by default; hide it with the GUI toggle or
  `--no-cursor`.
- **Viewer quality:** each viewer can lower their own stream
  quality from the viewer page without affecting anyone else.

GUI choices are saved to `config.toml` when you go live and
restored next launch (command-line flags override the file).

## Headless / server use

No display? Run it as a plain streaming server:

```sh
# Example: share the real screen at 720p30 on port 8080, PIN 1234
./streamcast --headless --source screen --preset 720p30 --port 8080 --pin 1234

# Example: test pattern with custom geometry (useful for testing)
./streamcast --headless --source synthetic --width 960 --height 540 --fps 30 --bitrate-kbps 1500
```

| Flag | Meaning |
|---|---|
| `--headless` | No GUI; server + capture pipeline only |
| `--source screen\|synthetic` | Real display or test pattern |
| `--preset 1080p60\|1080p30\|720p60\|720p30` | Capture preset (table above) |
| `--port <n>` | Viewer web-server port (default `8080`) |
| `--bind <addr>` | Bind address (default `0.0.0.0`) |
| `--pin <code>` | Require `?pin=<code>` in the join URL |
| `--audio off\|system\|mic\|both\|synthetic` | Audio mode (default `both`) |
| `--encoder auto\|software\|hardware` | Video encoder |
| `--no-cursor` | Hide the mouse cursor in the capture |
| `--width/--height/--fps/--bitrate-kbps` | Custom geometry overrides (headless only; applied on top of the preset) |

Settings load from `config.toml` if present; CLI flags override
individual fields.

## Troubleshooting

- **Nobody can join / streams don't appear:** host and viewers must
  be on the same LAN. Native-app discovery uses mDNS + multicast,
  which many Wi-Fi access points throttle or block — a wired host
  (Ethernet) makes a big difference, and browser links always work
  as the manual fallback.
- **Laggy or blocky picture:** drop one preset step (e.g.
  `1080p60` → `720p60`), prefer 5 GHz Wi-Fi or Ethernet, and make
  sure you're running a `--release` build.
- **Phone viewer stutters at 1080p60:** that's usually the phone's
  decoder, not the network — use `720p60` for phones.
- **No sound in the browser:** tap **Enable sound** in the viewer
  page (browser autoplay rules), and check the host's audio mode
  isn't `off`.
- **Wayland keeps asking to pick a screen:** that's the desktop
  portal dialog — required by Wayland every time a capture starts.
  Pick the screen/window you want to share.
- **Testing without sharing your screen:** use `--source synthetic`
  (headless-safe test pattern).

## Limitations

- Host screen capture currently supports **Linux** (Wayland via the
  xdg-desktop-portal, and X11). Windows/macOS hosts are planned.
- Native-app viewers (desktop/Android) are **video-only** for now;
  use a browser when you need the audio yet.
- Everything is LAN-only by design: no accounts, no cloud relay, no
  internet access required (or used).

## For developers

```sh
cargo test --release        # unit + integration tests
cargo fmt --check           # formatting is enforced in CI
cargo clippy --all-targets --release
```

Android app build (JDK 21 + SDK 35 + NDK 27 + `cargo-ndk`): see
[android/README.md](android/README.md). Project history and release
notes: [CHANGELOG.md](CHANGELOG.md).

## License

[MIT](LICENSE)
