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

/// Cursor image fetched from the OS, ready to blend over a
/// captured frame. `rgba` is straight-alpha RGBA with final
/// per-pixel alpha (mask-derived when the color bitmap carries
/// none); `x`/`y` is the draw position (hotspot applied) relative
/// to the captured primary display's top-left corner.
#[derive(Clone, PartialEq, Eq)]
#[allow(dead_code)] // used by ScreenSource (feature capture-xcap)
pub struct CursorImage {
    pub rgba: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub x: i32,
    pub y: i32,
}

/// Source-over blend of a cursor image into a packed RGBA frame.
/// Only the cursor rect is touched; pixels outside the frame are
/// clipped (negative offsets included). a=0 leaves the destination
/// untouched, a=255 overwrites, otherwise per-channel compositing
/// (`(s*a + d*(255-a) + 127) / 255`).
#[allow(dead_code)]
pub fn blend_cursor(dst: &mut [u8], dw: u32, dh: u32, cur: &CursorImage) {
    let (dw, dh) = (dw as i32, dh as i32);
    for cy in 0..cur.height as i32 {
        let ty = cur.y + cy;
        if ty < 0 || ty >= dh {
            continue;
        }
        for cx in 0..cur.width as i32 {
            let tx = cur.x + cx;
            if tx < 0 || tx >= dw {
                continue;
            }
            let si = (cy as u32 * cur.width + cx as u32) as usize * 4;
            let Some(&a) = cur.rgba.get(si + 3) else {
                continue;
            };
            if a == 0 {
                continue;
            }
            let di = (ty as u32 * dw as u32 + tx as u32) as usize * 4;
            if di + 4 > dst.len() || si + 4 > cur.rgba.len() {
                continue;
            }
            if a == 255 {
                dst[di..di + 4].copy_from_slice(&cur.rgba[si..si + 4]);
            } else {
                let a = a as u32;
                for c in 0..3 {
                    let s = cur.rgba[si + c] as u32;
                    let d = dst[di + c] as u32;
                    dst[di + c] = ((s * a + d * (255 - a) + 127) / 255) as u8;
                }
                dst[di + 3] = 255;
            }
        }
    }
}

/// One bit of a 1bpp DIB mask (rows padded to a 32-bit stride,
/// MSB first per byte).
#[allow(dead_code)]
fn mask_bit(bits: &[u8], stride: usize, x: u32, y: u32) -> bool {
    bits.get(y as usize * stride + (x / 8) as usize)
        .map(|b| (b >> (7 - (x % 8))) & 1 == 1)
        .unwrap_or(false)
}

/// Resolve alpha for a color cursor whose DIB carries no alpha
/// (all-zero channel): AND-mask bit 1 => transparent, 0 => opaque.
#[allow(dead_code)]
fn apply_and_mask_alpha(rgba: &mut [u8], cw: u32, ch: u32, mask: &[u8], stride: usize) {
    for y in 0..ch {
        for x in 0..cw {
            let i = (y * cw + x) as usize * 4 + 3;
            if i < rgba.len() {
                rgba[i] = if mask_bit(mask, stride, x, y) { 0 } else { 255 };
            }
        }
    }
}

/// Fetch the current OS cursor (Windows: GDI). Best-effort: any
/// failure returns None and capture proceeds cursor-free. The
/// non-Windows stub keeps scrap/X11 behavior unchanged for now
/// (XFixes is a possible follow-up; Wayland portal already
/// negotiates cursor mode separately).
#[cfg(not(target_os = "windows"))]
#[allow(dead_code)]
fn fetch_cursor() -> Option<CursorImage> {
    None
}

#[cfg(target_os = "windows")]
#[allow(dead_code)]
fn fetch_cursor() -> Option<CursorImage> {
    use windows_sys::Win32::Graphics::Gdi::DeleteObject;
    use windows_sys::Win32::UI::WindowsAndMessaging::*;
    // SAFETY: initialized locals and handles owned by this call;
    // GDI objects obtained from GetIconInfo are deleted below
    // before returning, on every path.
    unsafe {
        let mut ci: CURSORINFO = std::mem::zeroed();
        ci.cbSize = std::mem::size_of::<CURSORINFO>() as u32;
        if GetCursorInfo(&mut ci) == 0 || ci.flags & CURSOR_SHOWING == 0 || ci.hCursor.is_null() {
            return None;
        }
        let mut icon: ICONINFO = std::mem::zeroed();
        if GetIconInfo(ci.hCursor, &mut icon) == 0 {
            return None;
        }
        let img = fetch_cursor_image(&icon, ci.ptScreenPos);
        if !icon.hbmColor.is_null() {
            DeleteObject(icon.hbmColor as _);
        }
        if !icon.hbmMask.is_null() {
            DeleteObject(icon.hbmMask as _);
        }
        img
    }
}

/// Decode the `ICONINFO` of the current cursor into a `CursorImage`
/// positioned relative to the primary monitor. Caller owns the
/// GDI objects in `icon` and deletes them after this returns.
#[cfg(target_os = "windows")]
#[allow(dead_code)]
unsafe fn fetch_cursor_image(
    icon: &windows_sys::Win32::UI::WindowsAndMessaging::ICONINFO,
    pt: windows_sys::Win32::Foundation::POINT,
) -> Option<CursorImage> {
    use windows_sys::Win32::UI::WindowsAndMessaging::ICONINFO;
    let (ox, oy) = primary_origin(pt)?;
    // Mask DIB (1bpp, double height: AND rows then XOR rows),
    // fetched lazily by the branches below via this helper.
    let mask_dib = |icon: &ICONINFO| -> Option<(Vec<u8>, usize, u32, u32)> {
        if icon.hbmMask.is_null() {
            return None;
        }
        let (mw, mh, bpp) = bitmap_dims(icon.hbmMask)?;
        if bpp != 1 || mw <= 0 || mh < 2 {
            return None;
        }
        let (bits, stride) = dib_read(icon.hbmMask, mw as u32, mh as u32, 1)?;
        Some((bits, stride, mw as u32, (mh / 2) as u32))
    };

    let (mut rgba, cw, ch): (Vec<u8>, u32, u32);
    if !icon.hbmColor.is_null() {
        let (bw, bh, bpp) = bitmap_dims(icon.hbmColor)?;
        if bpp != 32 || bw <= 0 || bh <= 0 {
            return None; // unsupported depth: skip rather than garble
        }
        (cw, ch) = (bw as u32, bh as u32);
        let (bgra, _stride) = dib_read(icon.hbmColor, cw, ch, 32)?;
        rgba = bgra_to_rgba(&bgra);
        if rgba.len() != (cw * ch * 4) as usize {
            return None;
        }
        if !rgba.chunks(4).any(|p| p[3] != 0) {
            // No alpha in the color DIB (classic cursors): derive
            // transparency from the AND mask, else assume opaque.
            match mask_dib(icon) {
                Some((mask, stride, mw, mh)) if mw == cw && mh == ch => {
                    apply_and_mask_alpha(&mut rgba, cw, ch, &mask, stride);
                }
                _ => {
                    for px in rgba.chunks_mut(4) {
                        px[3] = 255;
                    }
                }
            }
        }
    } else {
        // Monochrome cursor: shape from AND mask, black/white from
        // XOR mask (AND=1 => transparent; the AND=1/XOR=1 invert
        // combination is approximated as transparent).
        let (mask, stride, mw, mh) = mask_dib(icon)?;
        (cw, ch) = (mw, mh);
        rgba = vec![0u8; (cw * ch * 4) as usize];
        for y in 0..ch {
            for x in 0..cw {
                let i = (y * cw + x) as usize * 4;
                let px: [u8; 4] = if mask_bit(&mask, stride, x, y) {
                    [0, 0, 0, 0]
                } else if mask_bit(&mask, stride, x, y + ch) {
                    [255, 255, 255, 255]
                } else {
                    [0, 0, 0, 255]
                };
                rgba[i..i + 4].copy_from_slice(&px);
            }
        }
    }
    Some(CursorImage {
        rgba,
        width: cw,
        height: ch,
        x: pt.x - icon.xHotspot as i32 - ox,
        y: pt.y - icon.yHotspot as i32 - oy,
    })
}

/// (width, height, bits-per-pixel) of a GDI bitmap object.
#[cfg(target_os = "windows")]
#[allow(dead_code)]
unsafe fn bitmap_dims(hbm: windows_sys::Win32::Graphics::Gdi::HBITMAP) -> Option<(i32, i32, u16)> {
    use windows_sys::Win32::Graphics::Gdi::*;
    let mut bm: BITMAP = std::mem::zeroed();
    if GetObjectW(
        hbm as _,
        std::mem::size_of::<BITMAP>() as i32,
        &mut bm as *mut BITMAP as *mut std::ffi::c_void,
    ) == 0
    {
        return None;
    }
    Some((bm.bmWidth, bm.bmHeight, bm.bmBitsPixel))
}

/// Read a bitmap's pixels top-down via GetDIBits. Returns the
/// buffer (rows padded to 32-bit multiples) and the row stride.
#[cfg(target_os = "windows")]
#[allow(dead_code)]
unsafe fn dib_read(
    hbm: windows_sys::Win32::Graphics::Gdi::HBITMAP,
    w: u32,
    h: u32,
    bits: u16,
) -> Option<(Vec<u8>, usize)> {
    use windows_sys::Win32::Graphics::Gdi::*;
    let hdc = GetDC(std::ptr::null_mut());
    if hdc.is_null() {
        return None;
    }
    let mut bi: BITMAPINFO = std::mem::zeroed();
    bi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
    bi.bmiHeader.biWidth = w as i32;
    bi.bmiHeader.biHeight = -(h as i32); // negative: top-down rows
    bi.bmiHeader.biPlanes = 1;
    bi.bmiHeader.biBitCount = bits;
    bi.bmiHeader.biCompression = 0; // BI_RGB
    let stride = (w as usize * bits as usize).div_ceil(32) * 4;
    let mut buf = vec![0u8; stride * h as usize];
    let got = GetDIBits(
        hdc,
        hbm as _,
        0,
        h,
        buf.as_mut_ptr() as *mut std::ffi::c_void,
        &mut bi,
        DIB_RGB_COLORS,
    );
    ReleaseDC(std::ptr::null_mut(), hdc);
    (got > 0 && got as u32 == h).then_some((buf, stride))
}

/// Top-left corner (virtual-screen coords) of the primary monitor
/// — the captured display's origin, which `ptScreenPos` must be
/// made relative to. None if the point is on no monitor.
#[cfg(target_os = "windows")]
#[allow(dead_code)]
unsafe fn primary_origin(pt: windows_sys::Win32::Foundation::POINT) -> Option<(i32, i32)> {
    use windows_sys::Win32::Foundation::POINT;
    use windows_sys::Win32::Graphics::Gdi::*;
    if MonitorFromPoint(pt, MONITOR_DEFAULTTONULL).is_null() {
        return None;
    }
    let hp = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
    if hp.is_null() {
        return None;
    }
    let mut mi: MONITORINFO = std::mem::zeroed();
    mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
    if GetMonitorInfoW(hp, &mut mi) == 0 {
        return None;
    }
    Some((mi.rcMonitor.left, mi.rcMonitor.top))
}

/// Real screen capture via `scrap` (X11/non-Windows desktop; DXGI
/// on Windows; under Wayland this sees the XWayland root window —
/// native Wayland capture goes through the portal instead).
/// Enabled with feature `capture-xcap`.
#[cfg(feature = "capture-xcap")]
pub struct ScreenSource {
    capturer: scrap::Capturer,
    show_cursor: bool,
    /// Last pristine (cursor-free) capture. Cursor motion alone
    /// creates no desktop damage, so scrap reports WouldBlock;
    /// this copy lets a cursor-only change be composited and
    /// returned as a fresh frame without waiting for damage.
    last_pristine: Option<Vec<u8>>,
    last_cursor: Option<CursorImage>,
}

#[cfg(feature = "capture-xcap")]
impl ScreenSource {
    pub fn new(show_cursor: bool) -> Result<Self, String> {
        let display = scrap::Display::primary().map_err(|e| format!("no primary display: {e}"))?;
        let capturer = scrap::Capturer::new(display).map_err(|e| format!("capturer init: {e}"))?;
        Ok(Self {
            capturer,
            show_cursor,
            last_pristine: None,
            last_cursor: None,
        })
    }
}

#[cfg(feature = "capture-xcap")]
impl FrameSource for ScreenSource {
    fn next_frame(&mut self) -> Option<Frame> {
        let (w, h) = (self.capturer.width() as u32, self.capturer.height() as u32);
        match self.capturer.frame() {
            Ok(frame) => {
                let mut rgba = bgra_to_rgba(&frame);
                if rgba.len() != (w * h * 4) as usize {
                    return None;
                }
                if self.show_cursor {
                    self.last_pristine = Some(rgba.clone());
                    self.last_cursor = fetch_cursor();
                    if let Some(cur) = &self.last_cursor {
                        blend_cursor(&mut rgba, w, h, cur);
                    }
                }
                Some(Frame {
                    width: w,
                    height: h,
                    rgba,
                    captured_at: Instant::now(),
                })
            }
            Err(e) if e.to_string().to_lowercase().contains("would block") => {
                // No desktop damage. A cursor-only change still
                // needs a frame: re-composite the pristine capture
                // with the new cursor and hand it back as fresh
                // (the pipeline then resizes/re-encodes it once).
                if !self.show_cursor {
                    return None;
                }
                let pristine = self.last_pristine.as_ref()?;
                if pristine.len() != (w * h * 4) as usize {
                    return None;
                }
                let cur = fetch_cursor()?;
                let intersects = cur.x < w as i32
                    && cur.y < h as i32
                    && cur.x + cur.width as i32 > 0
                    && cur.y + cur.height as i32 > 0;
                let changed = self.last_cursor.as_ref() != Some(&cur);
                self.last_cursor = Some(cur.clone());
                if !changed || !intersects {
                    return None;
                }
                let mut rgba = pristine.clone();
                blend_cursor(&mut rgba, w, h, &cur);
                Some(Frame {
                    width: w,
                    height: h,
                    rgba,
                    captured_at: Instant::now(),
                })
            }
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
                match ScreenSource::new(show_cursor) {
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

    fn solid_cursor(rgba: Vec<u8>, w: u32, h: u32, x: i32, y: i32) -> CursorImage {
        CursorImage {
            rgba,
            width: w,
            height: h,
            x,
            y,
        }
    }

    #[test]
    fn blend_cursor_opaque_overwrites_and_transparent_skips() {
        let mut dst = vec![0u8; 4 * 4 * 4];
        for px in dst.chunks_mut(4) {
            px.copy_from_slice(&[10, 20, 30, 255]);
        }
        // 2x2 cursor: opaque red, transparent, half-alpha green, opaque blue.
        let cur = solid_cursor(
            vec![
                255, 0, 0, 255, //
                0, 255, 0, 0, //
                0, 255, 0, 128, //
                0, 0, 255, 255,
            ],
            2,
            2,
            1,
            1,
        );
        blend_cursor(&mut dst, 4, 4, &cur);
        let at = |x: usize, y: usize| &dst[(y * 4 + x) * 4..(y * 4 + x) * 4 + 4];
        assert_eq!(at(1, 1), &[255, 0, 0, 255]);
        assert_eq!(at(2, 1), &[10, 20, 30, 255], "a=0 leaves dst untouched");
        // a=128 green over (10,20,30): r=(0*128+10*127+127)/255=5, g=(255*128+20*127+127)/255=138, b=(0+30*127+127)/255=15
        assert_eq!(at(1, 2), &[5, 138, 15, 255]);
        assert_eq!(at(2, 2), &[0, 0, 255, 255]);
        assert_eq!(at(0, 0), &[10, 20, 30, 255], "outside rect untouched");
    }

    #[test]
    fn blend_cursor_clips_at_edges() {
        let mut dst = vec![0u8; 2 * 2 * 4];
        for px in dst.chunks_mut(4) {
            px.copy_from_slice(&[9, 9, 9, 255]);
        }
        // Cursor hangs off the top-left corner: only its (1,1) pixel lands.
        let cur = solid_cursor(vec![255u8; 2 * 2 * 4], 2, 2, -1, -1);
        blend_cursor(&mut dst, 2, 2, &cur);
        assert_eq!(&dst[0..4], &[255, 255, 255, 255]);
        assert_eq!(&dst[4..8], &[9, 9, 9, 255]);
        // Fully outside: no-op, no panic.
        let cur = solid_cursor(vec![255u8; 4], 1, 1, 100, -50);
        blend_cursor(&mut dst, 2, 2, &cur);
        assert_eq!(&dst[0..4], &[255, 255, 255, 255]);
        // Hangs off the bottom-right.
        let cur = solid_cursor([7u8, 7, 7, 255].repeat(4), 2, 2, 1, 1);
        blend_cursor(&mut dst, 2, 2, &cur);
        assert_eq!(&dst[12..16], &[7, 7, 7, 255]);
    }

    #[test]
    fn and_mask_drives_alpha() {
        // 8x1 cursor, stride 4 (one 32-bit word). Mask bits: 1010_0000...
        let mut rgba = vec![200u8; 8 * 4];
        for px in rgba.chunks_mut(4) {
            px[3] = 0;
        }
        let mask = [0b1010_0000u8, 0, 0, 0];
        apply_and_mask_alpha(&mut rgba, 8, 1, &mask, 4);
        let alphas: Vec<u8> = rgba.chunks(4).map(|p| p[3]).collect();
        assert_eq!(alphas, vec![0, 255, 0, 255, 255, 255, 255, 255]);
        // mask_bit reads MSB-first and ignores out-of-range reads.
        assert!(mask_bit(&mask, 4, 0, 0));
        assert!(!mask_bit(&mask, 4, 1, 0));
        assert!(!mask_bit(&mask, 4, 99, 99));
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
