//! Pipeline wiring shared by headless mode and the Iced GUI:
//! capture thread → latency queue → resize/JPEG → broadcast hub →
//! Axum server. Dropping `PipelineHandle` (or the GUI subscription)
//! stops the capture thread promptly.

use crate::config::{Preset, SourceKind};
use crate::encode::{jpeg_encode, resize_to_fit};
use crate::pipeline::{adaptive_box, scaled_dims, Frame, LatencyQueue};
use crate::server::AppState;
use crate::source::{frame_interval, make_source};
use crate::stats::Stats;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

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
            let (mut source, fallback_note) =
                make_source(source_kind, preset.width, preset.height, Arc::clone(&stop_thread));
            let _ = note_tx.send(fallback_note);
            tracing::info!("pipeline started: source={} preset={}", source.label(), preset.name);
            let mut queue: LatencyQueue<Frame> = LatencyQueue::new(2);
            let interval = frame_interval(preset.fps);
            let interval_ms = interval.as_secs_f64() * 1000.0;
            let mut failures: u32 = 0;
            // Adaptive encode box: starts at the preset, steps down if
            // encoding cannot keep up with the frame interval.
            let (mut box_w, mut box_h) = (preset.width, preset.height);
            let mut since_step: u64 = 0;
            #[cfg(feature = "webrtc")]
            let mut h264_enc: Option<crate::h264::H264Encoder> = None;

            while !stop_thread.load(Ordering::Relaxed) {
                let cycle_start = Instant::now();
                match source.next_frame() {
                    Some(frame) => {
                        failures = 0;
                        stats.inc_captured();
                        if queue.push_drop_oldest(frame).is_some() {
                            stats.inc_dropped(1);
                        }
                        if let Some(frame) = queue.pop() {
                            let (tw, th) = scaled_dims(frame.width, frame.height, box_w, box_h);
                            stats.width.store(tw, Ordering::Relaxed);
                            stats.height.store(th, Ordering::Relaxed);
                            let resized = resize_to_fit(&frame, box_w, box_h);
                            let enc_start = Instant::now();
                            match jpeg_encode(&resized, preset.jpeg_quality) {
                                Ok(bytes) => {
                                    let len = bytes.len();
                                    state.publish(bytes);
                                    stats.record_encoded(len);
                                    // WebRTC path: H.264-encode the same
                                    // resized frame only while a WebRTC
                                    // viewer is connected (zero cost idle).
                                    #[cfg(feature = "webrtc")]
                                    if let Some(hub) = &state.webrtc {
                                        if hub.viewer_count() > 0 {
                                            let force = hub.take_keyframe_request();
                                            if h264_enc
                                                .as_ref()
                                                .map_or(true, |e| e.width != tw || e.height != th)
                                            {
                                                h264_enc = crate::h264::H264Encoder::new(
                                                    tw, th, preset.fps, preset.bitrate_kbps,
                                                )
                                                .map(Some)
                                                .unwrap_or_else(|e| {
                                                    tracing::warn!("h264 encoder init failed: {e}");
                                                    None
                                                });
                                            }
                                            if let Some(enc) = h264_enc.as_mut() {
                                                match enc.encode_frame(&resized.rgba, force) {
                                                    Ok(au) if !au.is_empty() => {
                                                        hub.publish_access_unit(
                                                            &au,
                                                            frame.captured_at,
                                                            interval,
                                                        );
                                                    }
                                                    Ok(_) => {}
                                                    Err(e) => {
                                                        tracing::debug!("h264 encode failed: {e}")
                                                    }
                                                }
                                            }
                                        }
                                    }
                                    stats.record_latency(enc_start.elapsed(), frame.captured_at.elapsed());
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
                                Err(e) => {
                                    tracing::warn!("encode failed: {e}");
                                    stats.inc_dropped(1);
                                }
                            }
                        }
                    }
                    None => {
                        failures += 1;
                        if failures > 60 {
                            tracing::warn!("capture failing repeatedly ({}x); pausing 500ms", failures);
                            std::thread::sleep(Duration::from_millis(500));
                            failures = 0;
                        } else {
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        continue;
                    }
                }
                // Pace to the preset fps; if we are behind, do NOT sleep —
                // the latency queue already discarded stale work.
                let elapsed = cycle_start.elapsed();
                if elapsed < interval {
                    std::thread::sleep(interval - elapsed);
                }
            }
            stats.mark_stopped();
            tracing::info!("pipeline thread stopped (source={})", source.label());
        })
        .expect("spawn pipeline thread");

    // Best-effort: learn about a source fallback (e.g. no display) so the
    // GUI/headless log can tell the user what they are looking at.
    let fallback_note = note_rx
        .recv_timeout(Duration::from_secs(2))
        .ok()
        .flatten();
    if let Some(n) = &fallback_note {
        tracing::warn!("{n}");
    }

    PipelineHandle { stop, _join: Some(join), fallback_note }
}

/// Headless runner: pipeline + HTTP/WS server until Ctrl-C.
pub async fn run_headless(
    bind: String,
    port: u16,
    preset: Preset,
    source_kind: SourceKind,
    pin: Option<String>,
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
        crate::webrtc_hub::WebrtcHub::new(tokio::runtime::Handle::current(), Arc::clone(&stats))
            .map_err(|e| tracing::warn!("webrtc disabled: {e}"))
            .ok(),
    );
    let _pipeline = spawn_pipeline(state.clone(), preset, source_kind);

    let listener = tokio::net::TcpListener::bind((bind.as_str(), port)).await?;
    let local = listener.local_addr()?;
    println!("streamcast live at {url}  (bind {local}, preset {}, source {})", preset.name, source_kind.label());
    println!("Ctrl-C to stop.");

    axum::serve(listener, crate::server::build_router(state))
        .with_graceful_shutdown(async {
            tokio::signal::ctrl_c().await.ok();
        })
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::PRESETS;
    use std::time::Duration as StdDuration;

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
        let handle = spawn_pipeline(state, PRESETS[3], SourceKind::Synthetic);
        assert!(handle.fallback_note.is_none());

        // 720p30 synthetic: a frame should arrive well within 2 s.
        match rx.blocking_recv_timeout(StdDuration::from_secs(2)) {
            Ok(bytes) => {
                assert_eq!(&bytes[0..2], &[0xFF, 0xD8], "published frame must be JPEG");
                assert!(bytes.len() > 1000, "pattern frame suspiciously small: {}B", bytes.len());
            }
            Err(e) => panic!("no frame from pipeline within 2s: {e}"),
        }
        assert!(stats.snapshot().frames_encoded >= 1);
        drop(handle); // detach: must return immediately, thread stops async
        let deadline = Instant::now() + StdDuration::from_secs(3);
        while stats.snapshot().running {
            assert!(Instant::now() < deadline, "pipeline thread did not stop within 3s of drop");
            std::thread::sleep(StdDuration::from_millis(20));
        }
    }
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
