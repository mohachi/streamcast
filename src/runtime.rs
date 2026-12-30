//! Pipeline wiring shared by headless mode and the Iced GUI:
//! capture thread → latency queue → resize/JPEG (MJPEG) + H.264
//! (WebRTC, software or VAAPI) → broadcast hubs → Axum server.
//! A sibling audio thread (Phase 2) captures PCM, Opus-encodes it
//! and publishes RTP packets to the WebRTC hub. Dropping
//! `PipelineHandle` (or the GUI subscription) stops every thread
//! promptly via the shared stop flag.

use crate::config::{AudioMode, EncoderKind, Preset, SourceKind};
use crate::encode::{jpeg_encode, resize_to_fit};
use crate::pipeline::{adaptive_box, scaled_dims, Frame, LatencyQueue};
use crate::server::AppState;
use crate::source::{frame_interval, make_source};
use crate::stats::Stats;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Per-session pipeline options (Phase 2). Defaults are the
/// no-audio, cursor-on, encoder-auto configuration used by tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PipelineOpts {
    pub show_cursor: bool,
    pub audio: AudioMode,
    pub encoder: EncoderKind,
}

impl Default for PipelineOpts {
    fn default() -> Self {
        Self {
            show_cursor: true,
            audio: AudioMode::Off,
            encoder: EncoderKind::Auto,
        }
    }
}

impl PipelineOpts {
    /// Low-tier (per-viewer quality) geometry for a frame: half the
    /// current encode box. Returns (box_w, box_h) for `resize_to_fit`.
    fn low_box(box_w: u32, box_h: u32) -> (u32, u32) {
        ((box_w / 2).max(2), (box_h / 2).max(2))
    }
    fn low_bitrate_kbps(preset_bitrate: u32) -> u32 {
        (preset_bitrate / 4).max(100)
    }
}

/// One-entry cache of the last CPU-resized frame, keyed by the
/// source frame's capture stamp + source dims + target box.
/// Duplicate ticks re-encode the same source frame every tick
/// (RTP cadence on a static screen); without this cache each tick
/// paid a full resize of identical pixels (~24ms of the ~48ms
/// resize average measured on the Windows test laptop). A hit
/// returns the cached `Arc` (still re-encoded per tick — only the
/// resize is skipped). Any fresh capture, box step-down, or
/// low-tier box change misses and recomputes.
struct ResizeCache {
    stamp: Option<Instant>,
    src_w: u32,
    src_h: u32,
    box_w: u32,
    box_h: u32,
    frame: Option<Arc<Frame>>,
}

impl ResizeCache {
    fn new() -> Self {
        Self {
            stamp: None,
            src_w: 0,
            src_h: 0,
            box_w: 0,
            box_h: 0,
            frame: None,
        }
    }

    /// Resized frame for `frame` at this box, from cache when the
    /// (stamp, src dims, box) key matches. `stamp` is the source
    /// frame's own capture time — for duplicate ticks the caller
    /// passes the original frame's stamp (the tick's stamp is
    /// rewritten to "now" when the duplicate is synthesized).
    fn get(&mut self, frame: &Frame, stamp: Instant, box_w: u32, box_h: u32) -> Arc<Frame> {
        if self.stamp == Some(stamp)
            && self.src_w == frame.width
            && self.src_h == frame.height
            && self.box_w == box_w
            && self.box_h == box_h
        {
            if let Some(f) = &self.frame {
                return Arc::clone(f);
            }
        }
        let f = Arc::new(resize_to_fit(frame, box_w, box_h));
        *self = Self {
            stamp: Some(stamp),
            src_w: frame.width,
            src_h: frame.height,
            box_w,
            box_h,
            frame: Some(Arc::clone(&f)),
        };
        f
    }
}

/// RTP duration for the next access unit on the sender timeline.
///
/// The media clock receivers see must advance at wall-clock rate:
/// durations are the capture-time spacing between published AUs, which
/// telescopes to real elapsed time. Two distortions used to break that:
/// - a non-positive delta (two AUs sharing a capture stamp, e.g. the
///   encoder emitting a burst for one queued input) was floored to
///   1 ms, so media time ran FASTER than wall time (measured +8 ms/s at
///   720p60 via the hub's media-clock watchdog: compressed receiver PTS
///   → frames flushed/jumped);
/// - a stale reference across encoder recreation produced one huge
///   delta (the caller resets the reference when it recreates).
///
/// Non-positive deltas now contribute ZERO media time and keep the
/// last positive reference, so the next real frame closes the gap
/// exactly. Large gaps are passed through uncapped: capping them would
/// permanently lose media time (the clock then runs slow vs wall and
/// the receiver's buffer grows into lag).
fn rtp_duration(prev: &mut Option<Instant>, ts: Instant, fallback: Duration) -> Duration {
    let Some(p) = *prev else {
        *prev = Some(ts);
        return fallback;
    };
    let d = ts.saturating_duration_since(p);
    if d.is_zero() {
        return Duration::ZERO;
    }
    *prev = Some(ts);
    d
}

/// Owns the stop flag for the capture/encode thread. Drop = stop.
///
/// Deliberately does NOT join the thread on drop: drop happens on the
/// GUI executor/UI thread when the subscription is cancelled or the
/// window closes, and joining there freezes the app if the pipeline
/// thread is momentarily busy (portal dialog, frame wait). The thread
/// observes the stop flag within ~500 ms (150 ms for the PipeWire
/// loop) and exits on its own; dropping the JoinHandle detaches it.
pub struct PipelineHandle {
    stop: Arc<AtomicBool>,
    _join: Option<std::thread::JoinHandle<()>>,
    pub fallback_note: Option<String>,
}

impl PipelineHandle {
    /// Stop and wait (bounded) for the pipeline thread to finish.
    /// For process-exit paths only: the thread's mDNS goodbye must
    /// be flushed before the process dies, otherwise peers keep the
    /// stale advertisement until TTL. Never call mid-session from a
    /// UI thread (portal teardown can take ~1 s).
    pub fn stop_and_wait(mut self, timeout: Duration) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(join) = self._join.take() {
            let deadline = Instant::now() + timeout;
            while !join.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            if join.is_finished() {
                let _ = join.join();
            }
            // Timeout: dropping the handle detaches; the thread still
            // observes the stop flag on its own.
        }
    }
}

impl Drop for PipelineHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // `_join` drops here, detaching the thread (no join = no freeze).
    }
}

/// Spawn the capture+encode thread publishing into `state`'s hub.
pub fn spawn_pipeline(
    state: AppState,
    preset: Preset,
    source_kind: SourceKind,
    opts: PipelineOpts,
) -> PipelineHandle {
    let stop = Arc::new(AtomicBool::new(false));
    let stop_thread = Arc::clone(&stop);
    let stats = Arc::clone(&state.stats);

    // The source is created INSIDE the pipeline thread: capture backends
    // may hold thread-affine handles (X11) that are not `Send`.
    let (note_tx, note_rx) = std::sync::mpsc::channel::<Option<String>>();
    stats.mark_started(preset.width, preset.height, preset.fps);

    let join = std::thread::Builder::new()
        .name("pipeline".into())
        .spawn(move || {
            let (mut source, fallback_note) = make_source(
                source_kind,
                preset.width,
                preset.height,
                Arc::clone(&stop_thread),
                opts.show_cursor,
            );
            let _usage = crate::resource_log::ResourceEvent::new(format!(
                "streaming {} {}",
                source.label(),
                preset.name
            ));
            tracing::info!("pipeline started: source={} preset={}", source.label(), preset.name);

            // --- Phase 3A: LAN multicast publish + mDNS advertisement ---
            // Starts the hub's multicast tap (same paced RTP bus as
            // WebRTC) and advertises group:port + browser URL so
            // native instances can discover and join. Failures are
            // non-fatal: WebRTC/browser viewing keeps working.
            #[cfg(all(feature = "webrtc", feature = "multicast"))]
            let mut advertiser: Option<crate::discovery::Advertiser> = None;
            #[cfg(all(feature = "webrtc", feature = "multicast"))]
            if let Some(hub) = &state.webrtc {
                let cfg = crate::multicast::MulticastConfig::alloc_random();
                let iface: std::net::Ipv4Addr = match crate::net::detect_lan_ip() {
                    std::net::IpAddr::V4(v4) => v4,
                    std::net::IpAddr::V6(_) => std::net::Ipv4Addr::UNSPECIFIED,
                };
                match hub.start_multicast(cfg, iface) {
                    Ok(()) => match crate::discovery::Advertiser::advertise(
                        &crate::discovery::advertised_name(),
                        cfg.group,
                        cfg.port,
                        Some(state.join_url.as_str()),
                        iface,
                    ) {
                        Ok(adv) => advertiser = Some(adv),
                        Err(e) => tracing::warn!(
                            "mDNS advertisement failed (multicast still publishing): {e}"
                        ),
                    },
                    Err(e) => {
                        tracing::warn!("multicast start failed (WebRTC unaffected): {e}")
                    }
                }
            }

            // --- Phase 2 audio thread (system/mic -> Opus -> hub) ---
            // Created here so its fallback note can join the GUI note.
            let mut audio_note: Option<String> = None;
            #[cfg(feature = "webrtc")]
            {
                let hub_audio = state
                    .webrtc
                    .as_ref()
                    .map(|h| h.is_audio_enabled())
                    .unwrap_or(false);
                if opts.audio.enabled() && hub_audio {
                    let (audio_src, note) =
                        crate::audio::make_audio_source(opts.audio, Arc::clone(&stop_thread));
                    audio_note = note;
                    if let Some(mut audio_src) = audio_src {
                        let hub = Arc::clone(state.webrtc.as_ref().unwrap());
                        let stop_audio = Arc::clone(&stop_thread);
                        let stats_audio = Arc::clone(&stats);
                        stats_audio.set_audio_enabled(true);
                        std::thread::Builder::new()
                            .name("audio-pipeline".into())
                            .spawn(move || {
                                let mut enc =
                                    match crate::audio::OpusEncoder::new() {
                                        Ok(e) => e,
                                        Err(e) => {
                                            tracing::warn!("opus encoder init failed: {e}");
                                            return;
                                        }
                                    };
                                tracing::info!("audio pipeline started: mode={}", opts.audio.label());
                                let frame_dur = Duration::from_millis(crate::audio::FRAME_MS);
                                let mut next = Instant::now();
                                while !stop_audio.load(Ordering::Relaxed) {
                                    match audio_src.next_block() {
                                        Some(pcm) => {
                                            // No viewers (and no multicast
                                            // listeners): skip the encode
                                            // (packets would have nowhere
                                            // to go), keep the pacing.
                                            #[cfg(feature = "multicast")]
                                            let no_viewers = hub.viewer_count() == 0
                                                && !hub.multicast_active();
                                            #[cfg(not(feature = "multicast"))]
                                            let no_viewers = hub.viewer_count() == 0;
                                            if no_viewers {
                                                next += frame_dur;
                                                let now = Instant::now();
                                                if next > now {
                                                    std::thread::sleep(next - now);
                                                } else if now.duration_since(next) > Duration::from_secs(1) {
                                                    // Pathological stall only (suspend):
                                                    // resync rather than burst >1s of
                                                    // stale blocks. Normal slips keep
                                                    // the schedule so buffered blocks
                                                    // catch up and cadence re-locks;
                                                    // resetting on every slip (the old
                                                    // `next = now`) permanently shifted
                                                    // publish cadence vs sample cadence.
                                                    next = now;
                                                }
                                                continue;
                                            }
                                            match enc.encode(&pcm) {
                                                Ok(pkt) => {
                                                    hub.publish_audio_packet(&pkt, Instant::now());
                                                }
                                                Err(e) => tracing::debug!("opus encode failed: {e}"),
                                            }
                                            // Pace to 20 ms frames. Real
                                            // (parec) blocks already arrive
                                            // in realtime; the tone source
                                            // is instant and relies on this.
                                            // Keep the schedule on slip (see
                                            // the no-viewers branch): buffered
                                            // blocks catch up in a burst and
                                            // cadence re-locks, instead of the
                                            // old reset permanently shifting
                                            // publish times vs the 960-sample
                                            // RTP increments. Only a >1s stall
                                            // (e.g. suspend) resyncs.
                                            next += frame_dur;
                                            let now = Instant::now();
                                            if next > now {
                                                std::thread::sleep(next - now);
                                            } else if now.duration_since(next) > Duration::from_secs(1) {
                                                next = now;
                                            }
                                        }
                                        None => std::thread::sleep(Duration::from_millis(10)),
                                    }
                                }
                                tracing::info!("audio pipeline thread stopped");
                            })
                            .expect("spawn audio thread");
                    }
                } else if opts.audio.enabled() {
                    audio_note = Some(format!(
                        "audio mode '{}' requested but WebRTC hub has no audio track (WebRTC disabled?) — video-only",
                        opts.audio.label()
                    ));
                }
            }
            #[cfg(not(feature = "webrtc"))]
            if opts.audio.enabled() {
                audio_note = Some(
                    "audio requested but this build has no WebRTC feature — video-only".into(),
                );
            }

            let combined_note = match (fallback_note, audio_note) {
                (Some(a), Some(b)) => Some(format!("{a}; {b}")),
                (Some(a), None) => Some(a),
                (None, Some(b)) => Some(b),
                (None, None) => None,
            };
            let _ = note_tx.send(combined_note);

            let mut queue: LatencyQueue<Frame> = LatencyQueue::new(2);
            let interval = frame_interval(preset.fps);
            let interval_ms = interval.as_secs_f64() * 1000.0;
            let mut failures: u32 = 0;
            // Adaptive encode box: starts at the preset, steps down if
            // encoding cannot keep up with the frame interval.
            let (mut box_w, mut box_h) = (preset.width, preset.height);
            let mut since_step: u64 = 0;
            let mut frame_no: u64 = 0;
            let mut prev_cap: Option<Instant> = None;
            // Per-stage cost accumulators for the sampled debug log
            // (averaged over the last 60 frames at emit time).
            let mut capture_total = Duration::ZERO;
            let mut resize_total = Duration::ZERO;
            let mut resize_dup_total = Duration::ZERO;
            let mut jpeg_total = Duration::ZERO;
            let mut h264_total = Duration::ZERO;
            let mut encode_total = Duration::ZERO;
            let mut queue_total = Duration::ZERO;
            let mut sample_frames: u64 = 0;
            let mut fresh_count: u64 = 0;
            let mut dup_count: u64 = 0;
            // Pipeline-thread CPU attribution across sample windows.
            let mut prev_thread_cpu = crate::resource_log::thread_cpu_secs();
            let mut prev_sample_at = Instant::now();
            let mut prev_dropped: u64 = 0;
            // Periodic (30 s) process-wide resource snapshot.
            let mut last_resource_at = Instant::now();
            let mut last_resource_cpu = crate::resource_log::current_counters().0;
            // Per-AU encoder timestamps of the last published AU per
            // tier: an AU's RTP duration is the spacing between
            // successive AUs' capture times. (The old code reused the
            // current frame's delta for every AU in a batch, which
            // systematically over-advanced media time when VAAPI
            // returned bursts — measured as the pacer schedule
            // drifting ~0.2ms/frame ahead of wall time.)
            let mut prev_au_ts: Option<Instant> = None;
            let mut prev_low_au_ts: Option<Instant> = None;
            // Latest real captured frame, kept for duplicate ticks
            // (see the loop below).
            let mut last_frame: Option<Frame> = None;
            // Resized-frame caches (hi/low tier): duplicate ticks
            // reuse the identical resize instead of recomputing it.
            let mut resize_cache_hi = ResizeCache::new();
            let mut resize_cache_low = ResizeCache::new();
            #[cfg(feature = "webrtc")]
            let mut h264_enc: Option<crate::h264::VideoEncoder> = None;
            #[cfg(feature = "webrtc")]
            let mut h264_low_enc: Option<crate::h264::VideoEncoder> = None;
            // VAAPI probe failures are cached: probing takes up to 2 s
            // (ffmpeg startup), and adaptive step-downs recreate
            // encoders — without this cache a driver-less machine
            // would stall for 2 s on every resize.
            #[cfg(feature = "webrtc")]
            let mut hw_unavailable = false;

            while !stop_thread.load(Ordering::Relaxed) {
                let cycle_start = Instant::now();
                // Constant-rate output: wait at most one frame
                // interval for a fresh capture. Screen capture is
                // damage-driven (a static screen produces ~1 fps
                // or nothing), but the VAAPI encoder holds a frame
                // before emitting it and the AUD splitter only
                // releases an AU once the NEXT AU arrives — so on
                // a static screen each frame sat until the next
                // screen change (~2 s behind with a 1 Hz clock).
                // When no fresh frame arrives and H.264 consumers
                // exist, re-encode the last frame as a duplicate
                // tick: identical P-frames are tiny, the encoder
                // FIFO stays drained, and the RTP clock advances
                // at wall rate. (Measured: egui repainting on the
                // captured workspace masked this completely.)
                let mut is_duplicate = false;
                let capture_start = Instant::now();
                let fetched = source.next_frame_timeout(interval);
                match fetched {
                    Some(frame) => {
                        capture_total += capture_start.elapsed();
                        failures = 0;
                        stats.inc_captured();
                        last_frame = Some(frame.clone());
                        if queue.push_drop_oldest(frame).is_some() {
                            stats.inc_dropped(1);
                        }
                    }
                    None => {
                        #[cfg(all(feature = "webrtc", feature = "multicast"))]
                        let dup_wanted = state.webrtc.as_ref().is_some_and(|h| {
                            h.viewer_count() > 0 || h.multicast_active()
                        });
                        #[cfg(all(feature = "webrtc", not(feature = "multicast")))]
                        let dup_wanted =
                            state.webrtc.as_ref().map_or(false, |h| h.viewer_count() > 0);
                        #[cfg(not(feature = "webrtc"))]
                        let dup_wanted = false;
                        if dup_wanted {
                            if let Some(last) = &last_frame {
                                let mut dup = last.clone();
                                dup.captured_at = Instant::now();
                                is_duplicate = true;
                                if queue.push_drop_oldest(dup).is_some() {
                                    stats.inc_dropped(1);
                                }
                            }
                        } else if last_frame.is_none() {
                            failures += 1;
                            if failures > 60 {
                                tracing::warn!(
                                    "capture failing repeatedly ({}x); pausing 500ms",
                                    failures
                                );
                                std::thread::sleep(Duration::from_millis(500));
                                failures = 0;
                            } else {
                                std::thread::sleep(Duration::from_millis(10));
                            }
                            continue;
                        }
                        // last_frame.is_some() but no H.264 consumer:
                        // an idle static screen, not a failure — fall
                        // through and wait again next tick.
                    }
                }
                if let Some(frame) = queue.pop() {
                            queue_total += frame.captured_at.elapsed();
                            let (tw, th) = scaled_dims(frame.width, frame.height, box_w, box_h);
                            stats.width.store(tw, Ordering::Relaxed);
                            stats.height.store(th, Ordering::Relaxed);
                            // Timing starts BEFORE any resize: the
                            // adaptive step-down signal must include
                            // resize cost (at 1080p it alone was ~50ms —
                            // the old post-resize timing read 0.5ms and
                            // the pipeline sat stuck at 17fps).
                            let enc_start = Instant::now();
                            // Honest RTP spacing: actual capture cadence,
                            // not the preset interval (the rtc packetizer
                            // only increments by the duration we pass, so
                            // a fixed interval mis-times bursty captures
                            // and inflates the browser jitter buffer).
                            let rtp_dur = match prev_cap {
                                Some(p) => frame
                                    .captured_at
                                    .duration_since(p)
                                    .clamp(Duration::from_millis(1), Duration::from_millis(250)),
                                None => interval,
                            };
                            prev_cap = Some(frame.captured_at);
                            // JPEG only when someone consumes MJPEG. With
                            // every viewer on WebRTC the encode-once JPEG
                            // was pure waste (and polluted the adaptive
                            // step-down signal).
                            // Duplicates exist only to keep the H.264
                            // path flowing; re-encoding JPEG for them
                            // would be pure waste.
                            // Cache key for resized frames: duplicate
                            // ticks carry a rewritten "now" stamp, so
                            // key them by the original capture's stamp.
                            let eff_stamp = if is_duplicate {
                                last_frame
                                    .as_ref()
                                    .map_or(frame.captured_at, |f| f.captured_at)
                            } else {
                                frame.captured_at
                            };
                            let need_jpeg = !is_duplicate && state.mjpeg_viewer_count() > 0;
                            // CPU resize is now lazy: only MJPEG and the
                            // software encoder need it. VAAPI scales on
                            // GPU from the full capture frame.
                            let mut resized: Option<Arc<Frame>> = None;
                            let jpeg_ok = if need_jpeg {
                                let resize_start = Instant::now();
                                let r = resize_cache_hi.get(&frame, eff_stamp, box_w, box_h);
                                let took = resize_start.elapsed();
                                resize_total += took;
                                if is_duplicate {
                                    resize_dup_total += took;
                                }
                                resized = Some(Arc::clone(&r));
                                let jpeg_start = Instant::now();
                                let encoded = jpeg_encode(&r, preset.jpeg_quality);
                                jpeg_total += jpeg_start.elapsed();
                                match encoded {
                                    Ok(bytes) => {
                                        let len = bytes.len();
                                        state.publish(bytes);
                                        // Raw resized frame for per-viewer
                                        // MJPEG re-encodes at custom quality.
                                        state.publish_frame(Arc::clone(&r));
                                        stats.record_encoded(len);
                                        true
                                    }
                                    Err(e) => {
                                        tracing::warn!("encode failed: {e}");
                                        stats.inc_dropped(1);
                                        false
                                    }
                                }
                            } else {
                                true
                            };
                            if jpeg_ok {
                                    // WebRTC path: H.264-encode the same
                                    // resized frame only while a WebRTC
                                    // viewer is connected (zero cost idle).
                                    #[cfg(feature = "webrtc")]
                                    if let Some(hub) = &state.webrtc {
                                        #[cfg(feature = "multicast")]
                                        let want_encode = hub.viewer_count() > 0
                                            || hub.multicast_active();
                                        #[cfg(not(feature = "multicast"))]
                                        let want_encode = hub.viewer_count() > 0;
                                        if want_encode {
                                            let force = hub.take_keyframe_request();
                                            if h264_enc.as_ref().is_none_or(|e| {
                                                e.width() != tw
                                                    || e.height() != th
                                                    // Software encoders are fed the
                                                    // resized (tw x th) frame, so their
                                                    // in_* dims are the output dims by
                                                    // construction; only VAAPI consumes
                                                    // the full capture frame and needs
                                                    // its input dims checked.
                                                    || (e.is_vaapi()
                                                        && (e.in_width() != frame.width
                                                            || e.in_height() != frame.height))
                                            }) {
                                                let kind = if hw_unavailable {
                                                    EncoderKind::Software
                                                } else {
                                                    opts.encoder
                                                };
                                                let (enc, note) = crate::h264::make_video_encoder(
                                                    kind, frame.width, frame.height, tw, th, preset.fps,
                                                    preset.bitrate_kbps,
                                                    false, // deferred probe: pipeline must not stall on (re)creation
                                                );
                                                if let Some(n) = note {
                                                    tracing::warn!("{n}");
                                                    if matches!(
                                                        enc.as_ref().map(|e| e.backend_label()),
                                                        Some("libx264")
                                                    ) && kind != EncoderKind::Software
                                                    {
                                                        hw_unavailable = true;
                                                    }
                                                }
                                                if let Some(e) = &enc {
                                                    stats.set_encoder_label(e.backend_label());
                                                    tracing::info!(
                                                        "h264 encoder ready: {} {}x{} @{}kbps threads={}",
                                                        e.backend_label(), tw, th,
                                                        preset.bitrate_kbps,
                                                        e.threads_label()
                                                    );
                                                }
                                                h264_enc = enc;
                                                // Fresh encoder: its capture
                                                // stamps are unrelated to the
                                                // old one's (see rtp_duration).
                                                prev_au_ts = None;
                                                // Creation stalls (spawn/probe
                                                // leftovers) must not count
                                                // toward adaptive step-down.
                                                since_step = 0;
                                            }
                                            if let Some(enc) = h264_enc.as_mut() {
                                                // VAAPI: full frame, GPU-scaled
                                                // in ffmpeg. Software: CPU-resized.
                                                let src_rgba: &[u8] = if enc.is_vaapi() {
                                                    &frame.rgba
                                                } else {
                                                    if resized.is_none() {
                                                        let resize_start = Instant::now();
                                                        resized = Some(resize_cache_hi.get(
                                                            &frame, eff_stamp, box_w, box_h,
                                                        ));
                                                        let took = resize_start.elapsed();
                                                        resize_total += took;
                                                        if is_duplicate {
                                                            resize_dup_total += took;
                                                        }
                                                    }
                                                    &resized.as_ref().unwrap().rgba
                                                };
                                                let h264_start = Instant::now();
                                                let encoded = enc.encode(
                                                    src_rgba,
                                                    force,
                                                    frame.captured_at,
                                                );
                                                h264_total += h264_start.elapsed();
                                                match encoded {
                                                    Ok(aus) => {
                                                        if !need_jpeg {
                                                            let total: usize =
                                                                aus.iter().map(|(_, a)| a.len()).sum();
                                                            if total > 0 {
                                                                stats.record_encoded(total);
                                                            }
                                                        }
                                                        for (ts, au) in aus {
                                                            let au_dur = rtp_duration(&mut prev_au_ts, ts, rtp_dur);
                                                            hub.publish_access_unit(&au, ts, au_dur);
                                                        }
                                                    }
                                                    Err(e) => {
                                                        tracing::debug!("h264 encode failed: {e}");
                                                        h264_enc = None; // recreate (w/ fallback) next frame
                                                    }
                                                }
                                            }
                                        }
                                        // Low tier, encoded only while a
                                        // viewer actually requested it.
                                        if hub.low_viewer_count() > 0 {
                                            let (lw, lh) = scaled_dims(
                                                frame.width, frame.height,
                                                PipelineOpts::low_box(box_w, box_h).0,
                                                PipelineOpts::low_box(box_w, box_h).1,
                                            );
                                            let force = hub.take_low_keyframe_request();
                                            if h264_low_enc.as_ref().is_none_or(|e| {
                                                e.width() != lw
                                                    || e.height() != lh
                                                    || (e.is_vaapi()
                                                        && (e.in_width() != frame.width
                                                            || e.in_height() != frame.height))
                                            }) {
                                                let kind = if hw_unavailable {
                                                    EncoderKind::Software
                                                } else {
                                                    opts.encoder
                                                };
                                                let (enc, note) = crate::h264::make_video_encoder(
                                                    kind, frame.width, frame.height, lw, lh, preset.fps,
                                                    PipelineOpts::low_bitrate_kbps(
                                                        preset.bitrate_kbps,
                                                    ),
                                                    false,
                                                );
                                                if let Some(n) = note {
                                                    tracing::warn!("low tier: {n}");
                                                    hw_unavailable = true;
                                                }
                                                h264_low_enc = enc;
                                                prev_low_au_ts = None;
                                            }
                                            if let Some(enc) = h264_low_enc.as_mut() {
                                                let low_resized: Option<Arc<Frame>> =
                                                    if enc.is_vaapi() {
                                                        None // GPU scales from full frame
                                                    } else {
                                                        let (lbw, lbh) =
                                                            PipelineOpts::low_box(box_w, box_h);
                                                        let resize_start = Instant::now();
                                                        let f = resize_cache_low.get(
                                                            &frame, eff_stamp, lbw, lbh,
                                                        );
                                                        let took = resize_start.elapsed();
                                                        resize_total += took;
                                                        if is_duplicate {
                                                            resize_dup_total += took;
                                                        }
                                                        Some(f)
                                                    };
                                                let src_rgba: &[u8] = match &low_resized {
                                                    Some(f) => &f.rgba,
                                                    None => &frame.rgba,
                                                };
                                                let h264_start = Instant::now();
                                                let encoded = enc.encode(
                                                    src_rgba,
                                                    force,
                                                    frame.captured_at,
                                                );
                                                h264_total += h264_start.elapsed();
                                                match encoded {
                                                    Ok(aus) => {
                                                        for (ts, au) in aus {
                                                            let au_dur = rtp_duration(
                                                                &mut prev_low_au_ts,
                                                                ts,
                                                                rtp_dur,
                                                            );
                                                            hub.publish_low_access_unit(
                                                                &au, ts, au_dur,
                                                            );
                                                        }
                                                    }
                                                    Err(e) => {
                                                        tracing::debug!("low h264 encode failed: {e}");
                                                        h264_low_enc = None;
                                                    }
                                                }
                                            }
                                        }
                                    }
                                    let encode_elapsed = enc_start.elapsed();
                                    stats.record_latency(encode_elapsed, frame.captured_at.elapsed());
                                    encode_total += encode_elapsed;
                                    if is_duplicate {
                                        dup_count += 1;
                                    } else {
                                        fresh_count += 1;
                                    }
                                    sample_frames += 1;
                                    frame_no += 1;
                                    if frame_no.is_multiple_of(60) {
                                        // Stage averages over the last 60
                                        // frames: capture_ms = source
                                        // acquisition (+BGRA swizzle),
                                        // resize/jpeg/h264 = CPU stages,
                                        // encode_ms = resize..publish total
                                        // (the adaptive step-down signal).
                                        // pipe_cpu% = this thread's own CPU
                                        // over the window (excludes x264
                                        // workers); resize_dup_ms / fresh /
                                        // dup price duplicate ticks on a
                                        // static screen separately.
                                        let n = sample_frames.max(1) as f64;
                                        let avg = |d: Duration| d.as_secs_f64() * 1000.0 / n;
                                        let snap = stats.snapshot();
                                        let dropped_delta =
                                            snap.frames_dropped.saturating_sub(prev_dropped);
                                        prev_dropped = snap.frames_dropped;
                                        #[cfg(feature = "webrtc")]
                                        let (hub_viewers, low_viewers) =
                                            state.webrtc.as_ref().map_or((0, 0), |h| {
                                                (h.viewer_count(), h.low_viewer_count())
                                            });
                                        #[cfg(not(feature = "webrtc"))]
                                        let (hub_viewers, low_viewers) = (0, 0);
                                        #[cfg(all(feature = "webrtc", feature = "multicast"))]
                                        let mcast_active = state
                                            .webrtc
                                            .as_ref()
                                            .is_some_and(|h| h.multicast_active());
                                        #[cfg(not(all(feature = "webrtc", feature = "multicast")))]
                                        let mcast_active = false;
                                        let now_thread_cpu =
                                            crate::resource_log::thread_cpu_secs();
                                        let pipe_wall = prev_sample_at.elapsed().as_secs_f64();
                                        let pipe_cpu = match (prev_thread_cpu, now_thread_cpu) {
                                            (Some(a), Some(b)) if pipe_wall > 0.0 && b >= a => {
                                                Some((b - a) / pipe_wall * 100.0)
                                            }
                                            _ => None,
                                        };
                                        prev_thread_cpu = now_thread_cpu;
                                        prev_sample_at = Instant::now();
                                        let pipe_cpu_s = match pipe_cpu {
                                            Some(v) => format!("{v:.1}"),
                                            None => "n/a".to_string(),
                                        };
                                        tracing::debug!(
                                            "frame {frame_no}: src={}x{} box={}x{} fresh={} dup={} pipe_cpu%={} queue_ms={:.1} capture_ms={:.1} resize_ms={:.1} resize_dup_ms={:.1} jpeg_ms={:.1} h264_ms={:.1} encode_ms={:.1} frame_age_ms={:.1} fps={:.1} bitrate_kbps={} dropped={} viewers hub={} low={} mjpeg={} mcast={}",
                                            frame.width,
                                            frame.height,
                                            box_w,
                                            box_h,
                                            fresh_count,
                                            dup_count,
                                            pipe_cpu_s,
                                            avg(queue_total),
                                            avg(capture_total),
                                            avg(resize_total),
                                            avg(resize_dup_total),
                                            avg(jpeg_total),
                                            avg(h264_total),
                                            avg(encode_total),
                                            frame.captured_at.elapsed().as_secs_f64() * 1000.0,
                                            snap.fps,
                                            snap.bitrate_kbps,
                                            dropped_delta,
                                            hub_viewers,
                                            low_viewers,
                                            state.mjpeg_viewer_count(),
                                            mcast_active,
                                        );
                                        capture_total = Duration::ZERO;
                                        resize_total = Duration::ZERO;
                                        resize_dup_total = Duration::ZERO;
                                        jpeg_total = Duration::ZERO;
                                        h264_total = Duration::ZERO;
                                        encode_total = Duration::ZERO;
                                        queue_total = Duration::ZERO;
                                        sample_frames = 0;
                                        fresh_count = 0;
                                        dup_count = 0;
                                    }
                                    // Periodic process-wide snapshot
                                    // (30 s): correlates CPU/memory
                                    // with step-downs and viewer joins
                                    // inside long sessions.
                                    if last_resource_at.elapsed() >= Duration::from_secs(30) {
                                        let (cpu_s, mem_b) =
                                            crate::resource_log::current_counters();
                                        let wall = last_resource_at.elapsed().as_secs_f64();
                                        let pct = match (last_resource_cpu, cpu_s) {
                                            (Some(a), Some(b)) if wall > 0.0 && b >= a => {
                                                Some((b - a) / wall * 100.0)
                                            }
                                            _ => None,
                                        };
                                        #[cfg(feature = "webrtc")]
                                        let (r_hub, r_low) =
                                            state.webrtc.as_ref().map_or((0, 0), |h| {
                                                (h.viewer_count(), h.low_viewer_count())
                                            });
                                        #[cfg(not(feature = "webrtc"))]
                                        let (r_hub, r_low) = (0, 0);
                                        #[cfg(all(feature = "webrtc", feature = "multicast"))]
                                        let r_mcast = state
                                            .webrtc
                                            .as_ref()
                                            .is_some_and(|h| h.multicast_active());
                                        #[cfg(not(all(feature = "webrtc", feature = "multicast")))]
                                        let r_mcast = false;
                                        tracing::debug!(
                                            "resource: cpu_1core%={} memMB={} uptime={}s box={}x{} viewers hub={} low={} mjpeg={} mcast={}",
                                            pct.map(|v| format!("{v:.1}"))
                                                .unwrap_or_else(|| "n/a".to_string()),
                                            mem_b.map(|b| format!("{:.1}", b as f64 / 1e6))
                                                .unwrap_or_else(|| "n/a".to_string()),
                                            stats.uptime().as_secs(),
                                            box_w,
                                            box_h,
                                            r_hub,
                                            r_low,
                                            state.mjpeg_viewer_count(),
                                            r_mcast,
                                        );
                                        last_resource_cpu = cpu_s;
                                        last_resource_at = Instant::now();
                                    }
                                    // Adaptive resolution: sustained slow
                                    // encodes shrink the box (floor 360p)
                                    // instead of drifting seconds behind.
                                    since_step += 1;
                                    let ema = stats.latency().encode_ms;
                                    let (nw, nh) = adaptive_box(box_w, box_h, ema, interval_ms, since_step);
                                    if (nw, nh) != (box_w, box_h) {
                                        tracing::warn!(
                                            "encode too slow ({ema:.0}ms > 2x interval): stepping down {box_w}x{box_h} -> {nw}x{nh}"
                                        );
                                        box_w = nw;
                                        box_h = nh;
                                        since_step = 0;
                                    }
                            }
                }
                // Pace to the preset fps; if we are behind, do NOT sleep —
                // the latency queue already discarded stale work.
                let elapsed = cycle_start.elapsed();
                if elapsed < interval {
                    std::thread::sleep(interval - elapsed);
                }
            }
            #[cfg(all(feature = "webrtc", feature = "multicast"))]
            if let Some(adv) = advertiser {
                adv.unregister();
            }
            stats.mark_stopped();
            tracing::info!("pipeline thread stopped (source={})", source.label());
        })
        .expect("spawn pipeline thread");

    // Best-effort: learn about a source fallback (e.g. no display) so the
    // GUI/headless log can tell the user what they are looking at.
    let fallback_note = note_rx.recv_timeout(Duration::from_secs(2)).ok().flatten();
    if let Some(n) = &fallback_note {
        tracing::warn!("{n}");
    }

    PipelineHandle {
        stop,
        _join: Some(join),
        fallback_note,
    }
}

/// Headless runner: pipeline + HTTP/WS server until Ctrl-C.
pub async fn run_headless(
    bind: String,
    port: u16,
    preset: Preset,
    source_kind: SourceKind,
    pin: Option<String>,
    opts: PipelineOpts,
) -> anyhow::Result<()> {
    let stats = Arc::new(Stats::default());
    let ip = crate::net::detect_lan_ip();
    let mut url = crate::net::join_url(ip, port);
    if let Some(p) = &pin {
        url = format!("{url}/?pin={p}");
    }
    let state = AppState::new(Arc::clone(&stats), preset, pin, url.clone());
    #[cfg(feature = "webrtc")]
    let state = state.with_webrtc(
        crate::webrtc_hub::WebrtcHub::new(
            tokio::runtime::Handle::current(),
            Arc::clone(&stats),
            opts.audio.enabled(),
        )
        .map_err(|e| tracing::warn!("webrtc disabled: {e}"))
        .ok(),
    );
    let pipeline = spawn_pipeline(state.clone(), preset, source_kind, opts);

    let listener = tokio::net::TcpListener::bind((bind.as_str(), port)).await?;
    let local = listener.local_addr()?;
    tracing::info!(
        "streamcast live at {url}  (bind {local}, preset {}, source {})",
        preset.name,
        source_kind.label()
    );
    tracing::info!("Ctrl-C to stop.");

    axum::serve(listener, crate::server::build_router(state))
        .with_graceful_shutdown(async {
            tokio::signal::ctrl_c().await.ok();
        })
        .await?;
    // Let the pipeline thread withdraw its mDNS advertisement
    // before exiting (otherwise peers keep a dead entry until TTL).
    pipeline.stop_and_wait(Duration::from_secs(2));
    Ok(())
}

// Small helper: blocking recv with timeout on a broadcast receiver,
// used only by tests (std thread has no tokio runtime context handy).
#[cfg(test)]
trait BlockingRecvTimeout {
    fn blocking_recv_timeout(&mut self, timeout: Duration) -> Result<Arc<Vec<u8>>, String>;
}

#[cfg(test)]
impl BlockingRecvTimeout for tokio::sync::broadcast::Receiver<Arc<Vec<u8>>> {
    fn blocking_recv_timeout(&mut self, timeout: Duration) -> Result<Arc<Vec<u8>>, String> {
        let deadline = Instant::now() + timeout;
        loop {
            match self.try_recv() {
                Ok(v) => return Ok(v),
                Err(tokio::sync::broadcast::error::TryRecvError::Empty) => {
                    if Instant::now() >= deadline {
                        return Err("timeout".into());
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(tokio::sync::broadcast::error::TryRecvError::Lagged(n)) => {
                    return Err(format!("lagged by {n}"));
                }
                Err(tokio::sync::broadcast::error::TryRecvError::Closed) => {
                    return Err("closed".into());
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::PRESETS;
    use std::time::Duration as StdDuration;

    #[test]
    fn resize_cache_hits_on_same_stamp_and_box() {
        let f = Frame::solid(1920, 1080, [10, 20, 30, 255]);
        let stamp = Instant::now();
        let mut cache = ResizeCache::new();
        let a = cache.get(&f, stamp, 960, 540);
        assert_eq!((a.width, a.height), (960, 540));
        // Duplicate tick: same source stamp + box -> same Arc, no recompute.
        let b = cache.get(&f, stamp, 960, 540);
        assert!(Arc::ptr_eq(&a, &b), "duplicate tick must hit the cache");
        // Fresh capture (new stamp) recomputes.
        let c = cache.get(&f, stamp + Duration::from_millis(33), 960, 540);
        assert!(!Arc::ptr_eq(&a, &c), "fresh frame must recompute");
        // Box step-down recomputes even at the same stamp.
        let d = cache.get(&f, stamp + Duration::from_millis(33), 640, 360);
        assert_eq!((d.width, d.height), (640, 360));
        assert!(!Arc::ptr_eq(&c, &d));
    }

    #[test]
    fn rtp_duration_telescopes_to_wall_clock() {
        let t0 = Instant::now();
        let mut prev = None;
        // First AU uses the fallback.
        assert_eq!(
            rtp_duration(&mut prev, t0, StdDuration::from_millis(33)),
            StdDuration::from_millis(33)
        );
        // Normal spacing passes through.
        assert_eq!(
            rtp_duration(
                &mut prev,
                t0 + StdDuration::from_millis(40),
                StdDuration::from_millis(33)
            ),
            StdDuration::from_millis(40)
        );
        // Same stamp again: zero media time, reference unchanged.
        assert_eq!(
            rtp_duration(
                &mut prev,
                t0 + StdDuration::from_millis(40),
                StdDuration::from_millis(33)
            ),
            StdDuration::ZERO
        );
        // Non-monotonic stamp: zero, never backwards media time.
        assert_eq!(
            rtp_duration(
                &mut prev,
                t0 + StdDuration::from_millis(20),
                StdDuration::from_millis(33)
            ),
            StdDuration::ZERO
        );
        // Next real frame closes the gap exactly: 40+0+0+60 = 100.
        assert_eq!(
            rtp_duration(
                &mut prev,
                t0 + StdDuration::from_millis(100),
                StdDuration::from_millis(33)
            ),
            StdDuration::from_millis(60)
        );
        // Long gaps pass uncapped (capping would lose media time).
        assert_eq!(
            rtp_duration(
                &mut prev,
                t0 + StdDuration::from_secs(5),
                StdDuration::from_millis(33)
            ),
            StdDuration::from_millis(4900)
        );
    }

    #[test]
    fn pipeline_publishes_synthetic_frames_and_stops_cleanly() {
        let stats = Arc::new(Stats::new());
        let state = AppState::new(
            Arc::clone(&stats),
            PRESETS[3],
            None,
            "http://127.0.0.1:0".into(),
        );
        let mut rx = state.tx.subscribe();
        // JPEG encoding is skipped unless an MJPEG viewer is counted
        // (the server does this per socket; the test subscribes raw).
        state.inc_mjpeg_viewers();
        let handle = spawn_pipeline(
            state,
            PRESETS[3],
            SourceKind::Synthetic,
            PipelineOpts::default(),
        );
        assert!(handle.fallback_note.is_none());

        // 720p30 synthetic: a frame should arrive well within 2 s.
        match rx.blocking_recv_timeout(StdDuration::from_secs(2)) {
            Ok(bytes) => {
                assert_eq!(&bytes[0..2], &[0xFF, 0xD8], "published frame must be JPEG");
                assert!(
                    bytes.len() > 1000,
                    "pattern frame suspiciously small: {}B",
                    bytes.len()
                );
            }
            Err(e) => panic!("no frame from pipeline within 2s: {e}"),
        }
        // frames_encoded ticks on the pipeline thread and can lag the
        // first received frame; poll briefly instead of asserting raw.
        let enc_deadline = Instant::now() + StdDuration::from_secs(5);
        while stats.snapshot().frames_encoded < 1 {
            assert!(
                Instant::now() < enc_deadline,
                "frames_encoded did not advance within 5s"
            );
            std::thread::sleep(StdDuration::from_millis(10));
        }
        drop(handle); // detach: must return immediately, thread stops async
        let deadline = Instant::now() + StdDuration::from_secs(3);
        while stats.snapshot().running {
            assert!(
                Instant::now() < deadline,
                "pipeline thread did not stop within 3s of drop"
            );
            std::thread::sleep(StdDuration::from_millis(20));
        }
    }
}
