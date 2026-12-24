//! Frame representation, the drop-oldest latency queue, and scaling math.
//! This module is the heart of the "< 1 s" guarantee: queues are tiny
//! and stale frames are discarded, never buffered up.

use std::collections::VecDeque;
use std::time::Instant;

#[derive(Debug, Clone)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    /// RGBA8, row-major, `width * height * 4` bytes.
    pub rgba: Vec<u8>,
    pub captured_at: Instant,
}

impl Frame {
    pub fn new(width: u32, height: u32, rgba: Vec<u8>, captured_at: Instant) -> Self {
        assert_eq!(
            rgba.len(),
            (width as usize) * (height as usize) * 4,
            "RGBA buffer size mismatch for {width}x{height}"
        );
        Self {
            width,
            height,
            rgba,
            captured_at,
        }
    }

    pub fn solid(width: u32, height: u32, px: [u8; 4]) -> Self {
        let mut rgba = Vec::with_capacity((width * height * 4) as usize);
        for _ in 0..(width * height) {
            rgba.extend_from_slice(&px);
        }
        Self {
            width,
            height,
            rgba,
            captured_at: Instant::now(),
        }
    }

    pub fn age(&self) -> std::time::Duration {
        self.captured_at.elapsed()
    }
}

/// Bounded FIFO that drops the OLDEST item when full (returns it so the
/// caller can count drops). Never grows beyond `capacity` — this is what
/// keeps latency bounded when a viewer or encoder stalls.
#[derive(Debug)]
pub struct LatencyQueue<T> {
    queue: VecDeque<T>,
    capacity: usize,
}

impl<T> LatencyQueue<T> {
    pub fn new(capacity: usize) -> Self {
        assert!(capacity >= 1, "latency queue capacity must be >= 1");
        Self {
            queue: VecDeque::with_capacity(capacity),
            capacity,
        }
    }
    pub fn capacity(&self) -> usize {
        self.capacity
    }
    pub fn len(&self) -> usize {
        self.queue.len()
    }
    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }
    /// Push, evicting (and returning) the oldest item if at capacity.
    pub fn push_drop_oldest(&mut self, item: T) -> Option<T> {
        let evicted = if self.queue.len() >= self.capacity {
            self.queue.pop_front()
        } else {
            None
        };
        self.queue.push_back(item);
        evicted
    }
    pub fn pop(&mut self) -> Option<T> {
        self.queue.pop_front()
    }
    pub fn clear(&mut self) {
        self.queue.clear();
    }
}

/// Largest size that fits inside `box_w`×`box_h` preserving aspect ratio,
/// rounded DOWN to even dimensions (H.264/WebRTC-encoder requirement),
/// minimum 2×2. Never upscales.
pub fn scaled_dims(src_w: u32, src_h: u32, box_w: u32, box_h: u32) -> (u32, u32) {
    if src_w == 0 || src_h == 0 || box_w == 0 || box_h == 0 {
        return (2, 2);
    }
    let scale = (box_w as f64 / src_w as f64)
        .min(box_h as f64 / src_h as f64)
        .min(1.0);
    let w = ((src_w as f64 * scale) as u32) & !1;
    let h = ((src_h as f64 * scale) as u32) & !1;
    (w.max(2), h.max(2))
}

/// Adaptive resolution: if encoding one frame takes more than twice
/// the frame interval for a sustained stretch (slow CPU, debug build,
/// 1080p60 preset...), step the encode box down (×0.75, floor 360p)
/// so latency stays bounded instead of drifting seconds behind.
/// Only ever steps down within a session (no oscillation); the GUI
/// presets remain the starting point on each Start.
pub fn adaptive_box(
    cur_w: u32,
    cur_h: u32,
    encode_ms: f64,
    interval_ms: f64,
    frames_since_change: u64,
) -> (u32, u32) {
    const COOLDOWN: u64 = 60;
    if frames_since_change < COOLDOWN || interval_ms <= 0.0 {
        return (cur_w, cur_h);
    }
    if encode_ms > interval_ms * 2.0 && cur_h > 360 {
        let new_h = ((cur_h as f64 * 0.75) as u32).max(360) & !1;
        let new_w = ((cur_w as f64 * new_h as f64 / cur_h as f64) as u32) & !1;
        return (new_w.max(2), new_h);
    }
    (cur_w, cur_h)
}

/// Rough MJPEG bitrate for a given average encoded frame size.
pub fn estimated_kbps(avg_frame_bytes: f64, fps: f64) -> u64 {
    if avg_frame_bytes <= 0.0 || fps <= 0.0 {
        return 0;
    }
    (avg_frame_bytes * fps * 8.0 / 1000.0) as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_solid_has_correct_size() {
        let f = Frame::solid(4, 3, [255, 0, 0, 255]);
        assert_eq!(f.rgba.len(), 4 * 3 * 4);
        assert_eq!(&f.rgba[0..4], &[255, 0, 0, 255]);
    }

    #[test]
    #[should_panic(expected = "RGBA buffer size mismatch")]
    fn frame_rejects_wrong_buffer_size() {
        let _ = Frame::new(2, 2, vec![0u8; 3], Instant::now());
    }

    #[test]
    fn queue_never_exceeds_capacity_and_evicts_oldest() {
        let mut q = LatencyQueue::new(2);
        assert_eq!(q.push_drop_oldest(1), None);
        assert_eq!(q.push_drop_oldest(2), None);
        assert_eq!(q.push_drop_oldest(3), Some(1)); // oldest evicted
        assert_eq!(q.len(), 2);
        assert_eq!(q.pop(), Some(2));
        assert_eq!(q.pop(), Some(3));
        assert_eq!(q.pop(), None);
        assert!(q.is_empty());
    }

    #[test]
    fn queue_capacity_one_keeps_only_latest() {
        let mut q = LatencyQueue::new(1);
        q.push_drop_oldest("stale");
        let evicted = q.push_drop_oldest("fresh");
        assert_eq!(evicted, Some("stale"));
        assert_eq!(q.pop(), Some("fresh"));
    }

    #[test]
    fn scaled_dims_preserves_aspect_and_never_upscales() {
        assert_eq!(scaled_dims(1920, 1080, 1280, 720), (1280, 720));
        assert_eq!(scaled_dims(2560, 1440, 1920, 1080), (1920, 1080));
        assert_eq!(scaled_dims(640, 480, 1920, 1080), (640, 480)); // no upscale
        assert_eq!(scaled_dims(1920, 1080, 1920, 1080), (1920, 1080));
    }

    #[test]
    fn scaled_dims_handles_portrait_and_odd_sizes() {
        // 1080x1920 into 16:9 box -> height-limited, even width.
        let (w, h) = scaled_dims(1080, 1920, 1280, 720);
        assert_eq!(h, 720);
        assert_eq!(w % 2, 0);
        assert!((404..=406).contains(&w), "w={w}");
        // Odd source dims still yield even output.
        let (w, h) = scaled_dims(1365, 767, 1920, 1080);
        assert_eq!((w % 2, h % 2), (0, 0));
    }

    #[test]
    fn scaled_dims_degenerate_inputs_do_not_panic() {
        assert_eq!(scaled_dims(0, 0, 1280, 720), (2, 2));
        assert_eq!(scaled_dims(1920, 1080, 0, 0), (2, 2));
        assert_eq!(scaled_dims(1, 1, 1280, 720), (2, 2));
    }

    #[test]
    fn adaptive_box_steps_down_when_encode_too_slow() {
        // 720p box, encode 100ms vs 33ms interval -> step down to ~540p.
        let (w, h) = adaptive_box(1280, 720, 100.0, 33.0, 120);
        assert_eq!(h, 540);
        assert_eq!(w, 960);
        // Cooldown: no change right after a step.
        assert_eq!(adaptive_box(960, 540, 500.0, 33.0, 10), (960, 540));
        // Fast encode: no change.
        assert_eq!(adaptive_box(1280, 720, 10.0, 33.0, 120), (1280, 720));
        // Just above interval but under 2x: no change.
        assert_eq!(adaptive_box(1280, 720, 65.0, 33.0, 120), (1280, 720));
        // Floor at 360p.
        let (w2, h2) = adaptive_box(640, 360, 900.0, 33.0, 120);
        assert_eq!((w2, h2), (640, 360));
        let (_, h3) = adaptive_box(854, 480, 900.0, 33.0, 120);
        assert_eq!(h3, 360);
    }

    #[test]
    fn bitrate_estimate_math() {
        assert_eq!(estimated_kbps(10_000.0, 30.0), 2400); // 10KB*30*8/1000
        assert_eq!(estimated_kbps(0.0, 30.0), 0);
        assert_eq!(estimated_kbps(5_000.0, 0.0), 0);
    }
}
