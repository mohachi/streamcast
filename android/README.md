# streamcast Android shell (Phase 3D)

Kotlin shell over the Rust core (`src/android_jni.rs` +
`src/core_api.rs`, compiled to `libstreamcast.so`). The shell:

- **Views** other LAN instances: mDNS discovery (Rust core) →
  tap a stream → multicast receive (Rust core) → MediaCodec
  decode to a `SurfaceView`; Opus audio is received and counted
  but not yet decoded (MVP).
- **Publishes** this device's screen: MediaProjection →
  MediaCodec H.264 encoder → access units fed into the Rust
  core, which packetizes once and fans out to the LAN multicast
  group (TTL=1) and — if a browser viewer connects — WebRTC.
  The publisher advertises over mDNS. Audio publish later.
- Holds a `WifiManager.MulticastLock` while running (required
  for multicast reception on most Android builds).

## Build

Prereqs: JDK 21, Android SDK platform 35 + build-tools 35 +
NDK 27 (`sdkmanager`), `cargo-ndk`, rustup target
`aarch64-linux-android`.

```sh
# 1. Rust core → jniLibs/arm64-v8a/libstreamcast.so
cargo ndk -t arm64-v8a -o android/app/src/main/jniLibs build \
    --release --no-default-features --features android

# 2. APK (JDK 21 for Gradle/AGP)
export JAVA_HOME=$HOME/.jdks/temurin21   # or your JDK 21 path
echo "sdk.dir=$HOME/Android/Sdk" > android/local.properties
cd android && ./gradlew assembleDebug
# → app/build/outputs/apk/debug/app-debug.apk
```

Install on a device with `adb install -r app-debug.apk` (USB
debugging on the phone), or copy the APK over. On the phone:
open the app, grant the screen-capture consent when sharing,
and tap a discovered stream to watch. A desktop instance must
be publishing (Ethernet recommended — WiFi APs often throttle
multicast) for phone discovery/viewing to find it.
