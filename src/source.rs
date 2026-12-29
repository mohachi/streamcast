//! Frame sources. `SyntheticSource` renders an animated test pattern —
//! it works with no display server (headless, Wayland, CI) and doubles
//! as the latency-test target (moving box + second hand). The real
//! screen comes from `scrap` (X11/XWayland) behind the `capture-xcap` feature.

use crate::config::SourceKind;
use crate::pipeline::Frame;
use std::time::{Duration, Instant};

/// NOTE: deliberately not `Send` — some capture backends hold
/// thread-affine handles (X11 connections). Sources are created and
/// used inside the pipeline thread (see `runtime::spawn_pipeline`).
pub trait FrameSource {
    fn next_frame(&mut self) -> Option<Frame>;
    /// Wait at most `timeout` for a frame. Sources that block
    /// (Wayland/PipeWire) override this so the pipeline can tick
    /// at the preset frame rate and duplicate the last frame on
    /// timeout — a damage-driven capture otherwise only produces
    /// frames on screen changes, and downstream encoders hold
    /// each frame until the next one arrives (seconds of lag on
    /// a static screen). Immediate sources keep the default.
    fn next_frame_timeout(&mut self, _timeout: Duration) -> Option<Frame> {
        self.next_frame()
    }
    fn label(&self) -> &'static str;
}

/// One pixel of the synthetic pattern at time `t_ms` (pure, testable).
/// Gradient background + a white box sweeping horizontally + a blinking
/// border that toggles every 500 ms (handy for eyeball latency checks).
pub fn pattern_rgba(x: u32, y: u32, w: u32, h: u32, t_ms: u64) -> [u8; 4] {
    let fx = if w <= 1 {
        0.0
    } else {
        x as f64 / (w - 1) as f64
    };
    let fy = if h <= 1 {
        0.0
    } else {
        y as f64 / (h - 1) as f64
    };
    // Diagonal gradient drifting with time.
    let phase = ((t_ms / 1000) % 256) as u32;
    let mut r = (fx * 200.0) as u32;
    let mut g = (fy * 200.0) as u32;
    let mut b = 80 + phase / 4;
    r = (r + ((x + y) / 16) % 40).min(255);
    g = (g + ((x / 32) % 30)).min(255);
    b = b.min(255);

    // Sweeping box: 10% wide, 25% tall, period 4 s across the width.
    let period_ms = 4000u64;
    let frac = (t_ms % period_ms) as f64 / period_ms as f64;
    let box_w = (w as f64 * 0.10) as u32;
    let box_x = (frac * (w.saturating_sub(box_w)) as f64) as u32;
    let box_y = h / 2;
    let box_h = h / 4;
    if x >= box_x && x < box_x + box_w && y >= box_y && y < box_y + box_h {
        return [255, 255, 255, 255];
    }

    // Blinking frame (toggles at 2 Hz).
    let border = 6u32.min(w / 2).min(h / 2);
    if (t_ms / 500).is_multiple_of(2)
        && (x < border
            || y < border
            || x >= w.saturating_sub(border)
            || y >= h.saturating_sub(border))
    {
        return [255, 0, 0, 255];
    }

    [r as u8, g as u8, b as u8, 255]
}

pub struct SyntheticSource {
    width: u32,
    height: u32,
    started: Instant,
    show_cursor: bool,
}

/// Cursor tip position for the synthetic overlay at time `t_ms`
/// (Lissajous path, pure). Shared by drawing and tests.
pub fn cursor_pos(w: u32, h: u32, t_ms: u64) -> (i32, i32) {
    let t = t_ms as f64 / 1000.0;
    let cx = w as f64 / 2.0 + (w as f64 / 4.0) * (t * 0.9).sin();
    let cy = h as f64 / 2.0 + (h as f64 / 4.0) * (t * 1.3).cos();
    (cx.round() as i32, cy.round() as i32)
}

/// Draw a simple arrow cursor (white fill, black outline) into an
/// RGBA buffer with its tip at `cursor_pos`. Pure; clipped at edges.
pub fn draw_cursor(rgba: &mut [u8], w: u32, h: u32, t_ms: u64) {
    let (cx, cy) = cursor_pos(w, h, t_ms);
    // Arrow silhouette rows: (dx_range, len) — tip at top-left.
    let rows: [(i32, i32); 8] = [
        (0, 2),
        (0, 4),
        (0, 6),
        (0, 8),
        (0, 6),
        (4, 6),
        (6, 8),
        (8, 10),
    ];
    let set = |rgba: &mut [u8], x: i32, y: i32, px: [u8; 4]| {
        if x >= 0 && y >= 0 && (x as u32) < w && (y as u32) < h {
            let i = ((y as u32 * w + x as u32) * 4) as usize;
            rgba[i..i + 4].copy_from_slice(&px);
        }
    };
    // Outline pass (slightly larger), then white fill.
    for (dy, len) in rows.iter().enumerate() {
        let (dx0, dx1) = (len.0 - 1, len.1);
        for dx in dx0..=dx1 + 1 {
            set(rgba, cx + dx, cy + dy as i32, [0, 0, 0, 255]);
            set(rgba, cx + dx, cy + dy as i32 + 1, [0, 0, 0, 255]);
        }
    }
    for (dy, len) in rows.iter().enumerate() {
        for dx in len.0..=len.1 {
            set(rgba, cx + dx, cy + dy as i32, [255, 255, 255, 255]);
        }
    }
}

impl SyntheticSource {
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            started: Instant::now(),
            show_cursor: true,
        }
    }

    pub fn with_cursor(mut self, show_cursor: bool) -> Self {
        self.show_cursor = show_cursor;
        self
    }
    /// Render the pattern for an absolute elapsed time (pure).
    pub fn frame_at(&self, t_ms: u64) -> Frame {
        let started = Instant::now();
        let mut rgba = vec![0u8; (self.width * self.height * 4) as usize];
        for y in 0..self.height {
            for x in 0..self.width {
                let px = pattern_rgba(x, y, self.width, self.height, t_ms);
                let i = ((y * self.width + x) * 4) as usize;
                rgba[i..i + 4].copy_from_slice(&px);
            }
        }
        if self.show_cursor {
            draw_cursor(&mut rgba, self.width, self.height, t_ms);
        }
        Frame {
            width: self.width,
            height: self.height,
            rgba,
            captured_at: started,
        }
    }
}

impl FrameSource for SyntheticSource {
    fn next_frame(&mut self) -> Option<Frame> {
        let t = self.started.elapsed().as_millis() as u64;
        Some(self.frame_at(t))
    }
    fn label(&self) -> &'static str {
        "synthetic"
    }
}

/// Convert scrap's BGRA pixels to our RGBA layout (pure, tested).
pub fn bgra_to_rgba(bgra: &[u8]) -> Vec<u8> {
    // One memcpy + in-place channel swap beats four pushes per
    // pixel at 1080p30 (measured in the capture_ms stage sample).
    let full = bgra.len() / 4 * 4;
    let mut out = bgra[..full].to_vec();
    for px in out.as_chunks_mut::<4>().0 {
        px.swap(0, 2);
    }
    out
}

/// Real screen capture via `scrap` (X11; under Wayland this sees the
/// XWayland root window — native Wayland capture is Phase 3 via the
/// xdg-desktop-portal). Enabled with feature `capture-xcap`.
#[cfg(feature = "capture-xcap")]
pub struct ScreenSource {
    capturer: scrap::Capturer,
}

#[cfg(feature = "capture-xcap")]
impl ScreenSource {
    pub fn new() -> Result<Self, String> {
        let display = scrap::Display::primary().map_err(|e| format!("no primary display: {e}"))?;
        let capturer = scrap::Capturer::new(display).map_err(|e| format!("capturer init: {e}"))?;
        Ok(Self { capturer })
    }
}

#[cfg(feature = "capture-xcap")]
impl FrameSource for ScreenSource {
    fn next_frame(&mut self) -> Option<Frame> {
        let (w, h) = (self.capturer.width() as u32, self.capturer.height() as u32);
        match self.capturer.frame() {
            Ok(frame) => {
                let rgba = bgra_to_rgba(&frame);
                if rgba.len() != (w * h * 4) as usize {
                    return None;
                }
                Some(Frame {
                    width: w,
                    height: h,
                    rgba,
                    captured_at: Instant::now(),
                })
            }
            Err(e) if e.to_string().to_lowercase().contains("would block") => None,
            Err(_) => None,
        }
    }
    fn label(&self) -> &'static str {
        "scrap-screen"
    }
}

/// Build the requested source at a fallback size (used when the real
/// screen is unavailable, e.g. Wayland without portal support, or the
/// `capture-xcap` feature is compiled out). Returns the boxed source
/// plus a human-readable note when a fallback happened.
pub fn make_source(
    kind: SourceKind,
    fallback_w: u32,
    fallback_h: u32,
    _cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    show_cursor: bool,
) -> (Box<dyn FrameSource>, Option<String>) {
    match kind {
        SourceKind::Synthetic => (
            Box::new(SyntheticSource::new(fallback_w, fallback_h).with_cursor(show_cursor)),
            None,
        ),
        SourceKind::Screen => {
            // Real screen, best backend for the session type:
            //  1. Wayland: portal ScreenCast + PipeWire (the only way to
            //     see native Wayland windows; X11 sees only XWayland root).
            //  2. X11: scrap.
            //  3. Synthetic pattern (always works) with an explanatory note.
            let mut problems: Vec<String> = Vec::new();
            #[cfg(all(feature = "capture-wayland", target_os = "linux"))]
            let in_wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();
            #[allow(unused_mut, unused_assignments, unused_variables)]
            let mut wayland_failed = false;

            #[cfg(all(feature = "capture-wayland", target_os = "linux"))]
            if in_wayland {
                match crate::wayland::WaylandSource::new(_cancel, show_cursor) {
                    Ok(s) => return (Box::new(s), None),
                    Err(e) => {
                        tracing::warn!("Wayland capture unavailable: {e}");
                        problems.push(format!("wayland capture: {e}"));
                        wayland_failed = true;
                    }
                }
            }

            // Under Wayland, X11 capture only sees the (black) XWayland
            // root — skip it when the portal path was tried and failed
            // (e.g. user cancelled the picker), synthetic is clearer.
            #[cfg(feature = "capture-xcap")]
            if !wayland_failed {
                match ScreenSource::new() {
                    Ok(s) => {
                        let note = if problems.is_empty() {
                            None
                        } else {
                            Some(format!(
                                "{} — falling back to X11 capture (may be black under Wayland)",
                                problems.join("; ")
                            ))
                        };
                        return (Box::new(s), note);
                    }
                    Err(e) => {
                        tracing::warn!("X11 screen capture unavailable: {e}");
                        problems.push(format!("x11 capture: {e}"));
                    }
                }
            }

            #[cfg(not(any(
                all(feature = "capture-wayland", target_os = "linux"),
                feature = "capture-xcap"
            )))]
            problems.push("built without any real capture backend".into());

            let reason = if problems.is_empty() {
                "no capture backend available".to_string()
            } else {
                problems.join("; ")
            };
            tracing::warn!("real screen capture unavailable ({reason}); using synthetic pattern");
            (
                Box::new(SyntheticSource::new(fallback_w, fallback_h).with_cursor(show_cursor)),
                Some(format!(
                    "screen capture unavailable ({reason}) — showing synthetic test pattern"
                )),
            )
        }
    }
}

pub fn frame_interval(fps: u32) -> Duration {
    if fps == 0 {
        Duration::from_millis(33)
    } else {
        Duration::from_secs_f64(1.0 / fps as f64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pattern_gradient_base_varies_with_position() {
        // Interior points at t=500ms (blink phase off), away from the sweep box.
        let a = pattern_rgba(40, 40, 320, 240, 500);
        let b = pattern_rgba(280, 200, 320, 240, 500);
        assert_ne!(a, b);
        assert_eq!(a[3], 255); // opaque alpha always
        assert_eq!(b[3], 255);
    }

    #[test]
    fn pattern_sweeping_box_moves_over_time() {
        let w = 200u32;
        let h = 100u32;
        // At t=0 box starts at left edge mid-height; at t=2000 it's mid-screen.
        let p0 = pattern_rgba(5, h / 2 + 2, w, h, 0);
        let p_mid = pattern_rgba(5, h / 2 + 2, w, h, 2000);
        assert_eq!(
            p0,
            [255, 255, 255, 255],
            "box should cover left edge at t=0"
        );
        assert_ne!(
            p_mid,
            [255, 255, 255, 255],
            "box should have moved away by t=2s"
        );
    }

    #[test]
    fn pattern_blink_border_toggles() {
        let on = pattern_rgba(1, 1, 320, 240, 0);
        let off = pattern_rgba(1, 1, 320, 240, 500);
        assert_eq!(on, [255, 0, 0, 255]);
        assert_ne!(off, [255, 0, 0, 255]);
    }

    #[test]
    fn synthetic_frames_have_requested_dims_and_change() {
        let mut s = SyntheticSource::new(160, 90);
        let f1 = s.next_frame().unwrap();
        assert_eq!((f1.width, f1.height), (160, 90));
        assert_eq!(f1.rgba.len(), 160 * 90 * 4);
        let a = s.frame_at(0);
        let b = s.frame_at(2_000);
        assert_ne!(a.rgba, b.rgba, "pattern must animate");
        assert_eq!(s.label(), "synthetic");
    }

    #[test]
    fn make_source_synthetic_is_immediate() {
        let (mut src, note) = make_source(
            SourceKind::Synthetic,
            64,
            48,
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            true,
        );
        assert!(note.is_none());
        let f = src.next_frame().unwrap();
        assert_eq!((f.width, f.height), (64, 48));
    }

    #[cfg(not(feature = "capture-xcap"))]
    #[test]
    fn make_source_screen_falls_back_without_feature() {
        let (mut src, note) = make_source(
            SourceKind::Screen,
            64,
            48,
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            true,
        );
        assert!(note.is_some());
        assert!(src.next_frame().is_some());
    }

    #[test]
    fn synthetic_cursor_toggle_changes_frame() {
        let with = SyntheticSource::new(320, 240).with_cursor(true);
        let without = SyntheticSource::new(320, 240).with_cursor(false);
        let a = with.frame_at(1000);
        let b = without.frame_at(1000);
        assert_ne!(a.rgba, b.rgba, "cursor overlay must alter the frame");
        // The tip pixel is the white cursor fill.
        let (cx, cy) = cursor_pos(320, 240, 1000);
        let i = ((cy as u32 * 320 + cx as u32) * 4) as usize;
        assert_eq!(
            &a.rgba[i..i + 4],
            &[255, 255, 255, 255],
            "cursor tip at ({cx},{cy})"
        );
        // Toggling off in make_source reaches the synthetic fallback too.
        let (mut src, _) = make_source(
            SourceKind::Synthetic,
            64,
            48,
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            false,
        );
        let f = src.next_frame().unwrap();
        let i2 = {
            let (x, y) = cursor_pos(64, 48, 0);
            ((y.max(0) as u32 * 64 + x.max(0) as u32) * 4) as usize
        };
        // Just ensure it runs / dims right; exact pixel depends on t.
        assert_eq!((f.width, f.height), (64, 48));
        let _ = i2;
    }

    #[test]
    fn bgra_to_rgba_swaps_red_and_blue() {
        // BGRA pixel (B=10,G=20,R=30,A=255) -> RGBA (30,20,10,255)
        assert_eq!(bgra_to_rgba(&[10, 20, 30, 255]), vec![30, 20, 10, 255]);
        assert_eq!(bgra_to_rgba(&[]), Vec::<u8>::new());
        assert_eq!(bgra_to_rgba(&[1, 2, 3]), Vec::<u8>::new()); // partial pixel dropped
        assert_eq!(bgra_to_rgba(&[1, 2, 3, 4, 5, 6, 7, 8]).len(), 8);
    }

    #[test]
    fn frame_interval_math() {
        let i60 = frame_interval(60);
        assert!(
            i60 > Duration::from_micros(16600) && i60 < Duration::from_micros(16700),
            "{i60:?}"
        );
        assert_eq!(frame_interval(0), Duration::from_millis(33));
        let i30 = frame_interval(30);
        assert!(
            i30 > Duration::from_millis(33) && i30 < Duration::from_millis(34),
            "{i30:?}"
        );
    }
}
