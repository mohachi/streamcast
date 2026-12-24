//! Runtime counters shared by the pipeline thread, the web server and
//! the GUI. All atomics — safe to read from any thread, no locks on the
//! hot path except the short FPS-meter ring.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Sliding-window FPS meter. Timestamps are injectable (`record_at` /
/// `fps_at`) so the math is testable without sleeping.
#[derive(Debug, Default)]
pub struct FpsMeter {
    times: VecDeque<Instant>,
    window: Duration,
    max_samples: usize,
}

impl FpsMeter {
    pub fn new(window: Duration, max_samples: usize) -> Self {
        Self {
            times: VecDeque::new(),
            window,
            max_samples,
        }
    }
    pub fn record_at(&mut self, t: Instant) {
        self.times.push_back(t);
        while self.times.len() > self.max_samples {
            self.times.pop_front();
        }
        self.prune(t);
    }
    pub fn record(&mut self) {
        self.record_at(Instant::now());
    }
    fn prune(&mut self, now: Instant) {
        while let Some(&front) = self.times.front() {
            if now.duration_since(front) > self.window {
                self.times.pop_front();
            } else {
                break;
            }
        }
    }
    pub fn fps_at(&mut self, now: Instant) -> f64 {
        self.prune(now);
        let n = self.times.len();
        if n < 2 {
            return 0.0;
        }
        let span = now.duration_since(*self.times.front().unwrap());
        let secs = span.as_secs_f64();
        if secs <= 0.0 {
            return 0.0;
        }
        // (n-1) intervals over the observed span, extrapolated to window rate.
        (n as f64 - 1.0) / secs
    }
    pub fn fps(&mut self) -> f64 {
        self.fps_at(Instant::now())
    }
    pub fn len(&self) -> usize {
        self.times.len()
    }
    pub fn is_empty(&self) -> bool {
        self.times.is_empty()
    }
}

/// EMA of encode duration and frame age (capture→published).
/// This is the number that tells you *why* latency is what it is:
/// if encode_ms ≈ frame_age_ms ≈ 300, the encoder is the bottleneck.
#[derive(Debug, Clone, Copy)]
pub struct LatencyEma {
    pub encode_ms: f64,
    pub age_ms: f64,
    pub samples: u64,
}

impl Default for LatencyEma {
    fn default() -> Self {
        Self {
            encode_ms: 0.0,
            age_ms: 0.0,
            samples: 0,
        }
    }
}

impl LatencyEma {
    pub fn record(&mut self, encode: Duration, age: Duration) {
        let (e, a) = (encode.as_secs_f64() * 1000.0, age.as_secs_f64() * 1000.0);
        if self.samples == 0 {
            self.encode_ms = e;
            self.age_ms = a;
        } else {
            let alpha = 0.2;
            self.encode_ms += alpha * (e - self.encode_ms);
            self.age_ms += alpha * (a - self.age_ms);
        }
        self.samples += 1;
    }
}

#[derive(Debug)]
pub struct Stats {
    pub running: AtomicBool,
    pub frames_captured: AtomicU64,
    pub frames_encoded: AtomicU64,
    pub frames_dropped: AtomicU64,
    pub bytes_encoded: AtomicU64,
    pub viewers: AtomicUsize,
    pub webrtc_viewers: AtomicUsize,
    pub audio_packets: AtomicU64,
    pub audio_bytes: AtomicU64,
    pub audio_enabled: AtomicBool,
    encoder_label: Mutex<String>,
    pub width: AtomicU32,
    pub height: AtomicU32,
    pub target_fps: AtomicU32,
    meter: Mutex<FpsMeter>,
    latency: Mutex<LatencyEma>,
    started_at: Mutex<Option<Instant>>,
}

impl Default for Stats {
    fn default() -> Self {
        Self::new()
    }
}

impl Stats {
    pub fn new() -> Self {
        Self {
            running: AtomicBool::new(false),
            frames_captured: AtomicU64::new(0),
            frames_encoded: AtomicU64::new(0),
            frames_dropped: AtomicU64::new(0),
            bytes_encoded: AtomicU64::new(0),
            viewers: AtomicUsize::new(0),
            webrtc_viewers: AtomicUsize::new(0),
            audio_packets: AtomicU64::new(0),
            audio_bytes: AtomicU64::new(0),
            audio_enabled: AtomicBool::new(false),
            encoder_label: Mutex::new(String::new()),
            width: AtomicU32::new(0),
            height: AtomicU32::new(0),
            target_fps: AtomicU32::new(0),
            meter: Mutex::new(FpsMeter::new(Duration::from_secs(2), 600)),
            latency: Mutex::new(LatencyEma::default()),
            started_at: Mutex::new(None),
        }
    }

    pub fn mark_started(&self, width: u32, height: u32, fps: u32) {
        self.running.store(true, Ordering::Relaxed);
        self.width.store(width, Ordering::Relaxed);
        self.height.store(height, Ordering::Relaxed);
        self.target_fps.store(fps, Ordering::Relaxed);
        *self.started_at.lock().unwrap() = Some(Instant::now());
    }
    pub fn mark_stopped(&self) {
        self.running.store(false, Ordering::Relaxed);
        self.viewers.store(0, Ordering::Relaxed);
        self.webrtc_viewers.store(0, Ordering::Relaxed);
        self.audio_enabled.store(false, Ordering::Relaxed);
    }
    pub fn inc_captured(&self) {
        self.frames_captured.fetch_add(1, Ordering::Relaxed);
    }
    pub fn inc_dropped(&self, n: u64) {
        self.frames_dropped.fetch_add(n, Ordering::Relaxed);
    }
    pub fn record_encoded(&self, bytes: usize) {
        self.frames_encoded.fetch_add(1, Ordering::Relaxed);
        self.bytes_encoded
            .fetch_add(bytes as u64, Ordering::Relaxed);
        self.meter.lock().unwrap().record();
    }
    pub fn record_latency(&self, encode: Duration, frame_age: Duration) {
        self.latency.lock().unwrap().record(encode, frame_age);
    }
    pub fn latency(&self) -> LatencyEma {
        *self.latency.lock().unwrap()
    }
    pub fn viewer_connected(&self) -> usize {
        self.viewers.fetch_add(1, Ordering::Relaxed) + 1
    }
    pub fn webrtc_viewer_connected(&self) -> usize {
        self.webrtc_viewers.fetch_add(1, Ordering::Relaxed) + 1
    }
    pub fn webrtc_viewer_disconnected(&self) {
        loop {
            let cur = self.webrtc_viewers.load(Ordering::Relaxed);
            if cur == 0 {
                break;
            }
            if self
                .webrtc_viewers
                .compare_exchange_weak(cur, cur - 1, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
            {
                break;
            }
        }
    }
    pub fn record_audio_packet(&self, bytes: usize) {
        self.audio_packets.fetch_add(1, Ordering::Relaxed);
        self.audio_bytes.fetch_add(bytes as u64, Ordering::Relaxed);
    }
    pub fn set_audio_enabled(&self, on: bool) {
        self.audio_enabled.store(on, Ordering::Relaxed);
    }
    pub fn set_encoder_label(&self, label: &str) {
        *self.encoder_label.lock().unwrap() = label.to_string();
    }
    pub fn encoder_label(&self) -> String {
        self.encoder_label.lock().unwrap().clone()
    }
    pub fn viewer_disconnected(&self) {
        // fetch_sub wraps at 0 if unbalanced; guard with a load check loop.
        loop {
            let cur = self.viewers.load(Ordering::Relaxed);
            if cur == 0 {
                break;
            }
            if self
                .viewers
                .compare_exchange_weak(cur, cur - 1, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
            {
                break;
            }
        }
    }

    pub fn uptime(&self) -> Duration {
        self.started_at
            .lock()
            .unwrap()
            .map(|t| t.elapsed())
            .unwrap_or_default()
    }
    pub fn fps(&self) -> f64 {
        self.meter.lock().unwrap().fps()
    }
    /// Average encoded frame size -> bitrate estimate (MJPEG today).
    pub fn bitrate_kbps(&self) -> u64 {
        let frames = self.frames_encoded.load(Ordering::Relaxed);
        if frames == 0 {
            return 0;
        }
        let avg = self.bytes_encoded.load(Ordering::Relaxed) as f64 / frames as f64;
        crate::pipeline::estimated_kbps(avg, self.fps())
    }

    pub fn snapshot(&self) -> StatsSnapshot {
        StatsSnapshot {
            running: self.running.load(Ordering::Relaxed),
            viewers: self.viewers.load(Ordering::Relaxed),
            webrtc_viewers: self.webrtc_viewers.load(Ordering::Relaxed),
            audio_packets: self.audio_packets.load(Ordering::Relaxed),
            audio_bytes: self.audio_bytes.load(Ordering::Relaxed),
            audio_enabled: self.audio_enabled.load(Ordering::Relaxed),
            encoder_label: self.encoder_label(),
            width: self.width.load(Ordering::Relaxed),
            height: self.height.load(Ordering::Relaxed),
            target_fps: self.target_fps.load(Ordering::Relaxed),
            fps: self.fps(),
            bitrate_kbps: self.bitrate_kbps(),
            frames_captured: self.frames_captured.load(Ordering::Relaxed),
            frames_encoded: self.frames_encoded.load(Ordering::Relaxed),
            frames_dropped: self.frames_dropped.load(Ordering::Relaxed),
            uptime_secs: self.uptime().as_secs(),
            encode_ms: self.latency().encode_ms,
            frame_age_ms: self.latency().age_ms,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct StatsSnapshot {
    pub running: bool,
    pub viewers: usize,
    pub webrtc_viewers: usize,
    pub audio_packets: u64,
    pub audio_bytes: u64,
    pub audio_enabled: bool,
    pub encoder_label: String,
    pub width: u32,
    pub height: u32,
    pub target_fps: u32,
    pub fps: f64,
    pub bitrate_kbps: u64,
    pub frames_captured: u64,
    pub frames_encoded: u64,
    pub frames_dropped: u64,
    pub uptime_secs: u64,
    pub encode_ms: f64,
    pub frame_age_ms: f64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fps_meter_zero_and_one_sample_is_zero() {
        let mut m = FpsMeter::new(Duration::from_secs(1), 100);
        let t0 = Instant::now();
        assert_eq!(m.fps_at(t0), 0.0);
        m.record_at(t0);
        assert_eq!(m.fps_at(t0), 0.0);
    }

    #[test]
    fn fps_meter_measures_rate_over_window() {
        let mut m = FpsMeter::new(Duration::from_secs(2), 1000);
        let t0 = Instant::now();
        // 31 frames at 30fps spacing -> ~30 fps measured at t0+1s.
        for i in 0..31 {
            m.record_at(t0 + Duration::from_millis(i * 33));
        }
        let end = t0 + Duration::from_millis(30 * 33);
        let fps = m.fps_at(end);
        assert!((fps - 30.0).abs() < 1.5, "fps={fps}");
    }

    #[test]
    fn fps_meter_prunes_old_samples() {
        let mut m = FpsMeter::new(Duration::from_millis(100), 1000);
        let t0 = Instant::now();
        m.record_at(t0);
        m.record_at(t0 + Duration::from_millis(10));
        // Long after the window: everything pruned.
        assert_eq!(m.fps_at(t0 + Duration::from_secs(5)), 0.0);
        assert_eq!(m.len(), 0);
    }

    #[test]
    fn fps_meter_caps_samples() {
        let mut m = FpsMeter::new(Duration::from_secs(60), 10);
        let t0 = Instant::now();
        for i in 0..50u64 {
            m.record_at(t0 + Duration::from_millis(i));
        }
        assert!(m.len() <= 10);
    }

    #[test]
    fn stats_counters_and_viewers() {
        let s = Stats::new();
        s.mark_started(1280, 720, 30);
        s.inc_captured();
        s.record_encoded(12_345);
        s.inc_dropped(2);
        assert_eq!(s.viewer_connected(), 1);
        assert_eq!(s.viewer_connected(), 2);
        s.viewer_disconnected();
        let snap = s.snapshot();
        assert!(snap.running);
        assert_eq!(snap.viewers, 1);
        assert_eq!(snap.frames_captured, 1);
        assert_eq!(snap.frames_encoded, 1);
        assert_eq!(snap.frames_dropped, 2);
        assert_eq!((snap.width, snap.height, snap.target_fps), (1280, 720, 30));
        s.viewer_disconnected();
        s.viewer_disconnected(); // unbalanced disconnect must not wrap
        assert_eq!(s.snapshot().viewers, 0);
        s.mark_stopped();
        assert!(!s.snapshot().running);
    }

    #[test]
    fn latency_ema_tracks_samples() {
        let mut ema = LatencyEma::default();
        assert_eq!(ema.encode_ms, 0.0);
        ema.record(Duration::from_millis(100), Duration::from_millis(120));
        assert_eq!(ema.encode_ms, 100.0);
        assert_eq!(ema.age_ms, 120.0);
        // Converges toward new samples without jumping instantly.
        for _ in 0..30 {
            ema.record(Duration::from_millis(20), Duration::from_millis(25));
        }
        assert!(
            ema.encode_ms < 30.0 && ema.encode_ms > 19.0,
            "{}",
            ema.encode_ms
        );
        assert_eq!(ema.samples, 31);
    }

    #[test]
    fn bitrate_zero_before_any_frame() {
        let s = Stats::new();
        assert_eq!(s.bitrate_kbps(), 0);
    }
}
