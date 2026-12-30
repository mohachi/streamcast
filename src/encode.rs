//! Frame conversion: resize to the preset size, then JPEG-encode for
//! the current MJPEG transport. Phase 1 swaps the JPEG step for
//! VP8/H.264 behind this same boundary (`encode_frame`).

use crate::pipeline::{scaled_dims, Frame};
use std::io::Cursor;

#[derive(Debug)]
pub enum EncodeError {
    #[allow(dead_code)]
    Resize(String),
    Jpeg(String),
}

impl std::fmt::Display for EncodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Resize(m) => write!(f, "resize: {m}"),
            Self::Jpeg(m) => write!(f, "jpeg encode: {m}"),
        }
    }
}
impl std::error::Error for EncodeError {}
impl From<image::ImageError> for EncodeError {
    fn from(e: image::ImageError) -> Self {
        EncodeError::Jpeg(e.to_string())
    }
}

/// Resize `frame` to fit inside `box_w`×`box_h` (aspect preserved,
/// never upscaled). Returns the frame unchanged (cloned metadata aside)
/// when it already fits.
///
/// The downscale path is a direct area-average over the source
/// pixels: it reads `frame.rgba` in place instead of cloning the
/// full frame into a `DynamicImage` and running the generic
/// Triangle filter (at 1080p that clone+filter cost dominated the
/// pipeline on small CPUs). Screen content downscales cleanly with
/// box averaging.
pub fn resize_to_fit(frame: &Frame, box_w: u32, box_h: u32) -> Frame {
    let (tw, th) = scaled_dims(frame.width, frame.height, box_w, box_h);
    if tw == frame.width && th == frame.height {
        return Frame {
            captured_at: frame.captured_at,
            ..frame.clone()
        };
    }
    Frame {
        width: tw,
        height: th,
        rgba: area_downscale_rgba(&frame.rgba, frame.width, frame.height, tw, th),
        captured_at: frame.captured_at,
    }
}

/// Per-output-pixel source spans with exact rational overlap
/// weights for one axis. Output pixel `d` covers
/// `[d*src, (d+1)*src)` in units of 1/`dst` source pixels; each
/// covered source pixel `s` gets weight
/// `min((d+1)*src, (s+1)*dst) - max(d*src, s*dst)` (in those units),
/// so the weights sum to exactly `src` for every output pixel.
/// Precomputed once per resize: the inner loop is integer-only.
fn axis_spans(src: u32, dst: u32) -> Vec<Vec<(u32, u32)>> {
    let (src, dst) = (src as u64, dst as u64);
    (0..dst)
        .map(|d| {
            let (a0, a1) = (d * src, (d + 1) * src);
            let first = a0 / dst;
            let last = (a1 - 1) / dst;
            (first..=last)
                .map(|s| {
                    let w = a1.min((s + 1) * dst) - a0.max(s * dst);
                    (s as u32, w as u32)
                })
                .collect()
        })
        .collect()
}

/// Area-average downscale of a packed RGBA buffer. Each output
/// pixel averages the source rectangle it covers, weighted by
/// overlap area. Total weight per output pixel is the constant
/// `sw*sh` (see `axis_spans`), so normalization is one reciprocal
/// multiply per channel instead of a division. All integer math:
/// the previous f64 version cost ~48ms per 1080p→960×540 frame on
/// the Windows test laptop (pipeline thread saturated, adaptive
/// step-downs, ~18fps delivered).
fn area_downscale_rgba(src: &[u8], sw: u32, sh: u32, dw: u32, dh: u32) -> Vec<u8> {
    let (sw_us, dw_us) = (sw as usize, dw as usize);
    let mut out = vec![0u8; dw_us * dh as usize * 4];
    let x_spans = axis_spans(sw, dw);
    let y_spans = axis_spans(sh, dh);
    let denom = sw as u64 * sh as u64;
    // ceil(2^32 / denom): (acc + denom/2) * inv >> 32 == acc/denom
    // rounded, clamped below. acc <= 255*denom so the product fits
    // u64 with room to spare for any realistic frame size.
    let inv = (1u64 << 32).div_ceil(denom.max(1));
    let half = denom / 2;
    for (dy, yspan) in y_spans.iter().enumerate() {
        for (dx, xspan) in x_spans.iter().enumerate() {
            let mut acc = [0u64; 4];
            for &(sy, wy) in yspan {
                let row = &src[sy as usize * sw_us * 4..(sy as usize + 1) * sw_us * 4];
                for &(sx, wx) in xspan {
                    let w = wx as u64 * wy as u64;
                    let px = &row[sx as usize * 4..sx as usize * 4 + 4];
                    for (a, &v) in acc.iter_mut().zip(px.iter()) {
                        *a += v as u64 * w;
                    }
                }
            }
            let at = (dy * dw_us + dx) * 4;
            for (i, a) in acc.iter().enumerate() {
                let v = ((a + half) * inv) >> 32;
                out[at + i] = v.min(255) as u8;
            }
        }
    }
    out
}

/// JPEG-encode an RGBA frame. `quality` is 1..=100 (higher = bigger/slower).
pub fn jpeg_encode(frame: &Frame, quality: u8) -> Result<Vec<u8>, EncodeError> {
    let rgba = image::RgbaImage::from_raw(frame.width, frame.height, frame.rgba.clone())
        .ok_or_else(|| EncodeError::Jpeg("bad frame size".into()))?;
    let rgb = image::DynamicImage::ImageRgba8(rgba).into_rgb8();
    let mut buf = Cursor::new(Vec::with_capacity(frame.rgba.len() / 4));
    let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, quality);
    enc.encode_image(&rgb)
        .map_err(|e| EncodeError::Jpeg(e.to_string()))?;
    Ok(buf.into_inner())
}

/// Full encode step used by the pipeline: resize + JPEG.
pub fn encode_frame(
    frame: &Frame,
    box_w: u32,
    box_h: u32,
    quality: u8,
) -> Result<Vec<u8>, EncodeError> {
    let resized = resize_to_fit(frame, box_w, box_h);
    jpeg_encode(&resized, quality)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::SyntheticSource;
    use std::time::Instant;

    fn decode_dims(bytes: &[u8]) -> (u32, u32) {
        let img = image::load_from_memory(bytes).expect("jpeg must decode");
        (img.width(), img.height())
    }

    #[test]
    fn jpeg_output_is_a_real_jpeg() {
        let f = Frame::solid(64, 48, [10, 200, 30, 255]);
        let out = jpeg_encode(&f, 80).unwrap();
        assert_eq!(&out[0..2], &[0xFF, 0xD8], "JPEG SOI marker");
        assert_eq!(decode_dims(&out), (64, 48));
    }

    #[test]
    fn jpeg_quality_affects_size() {
        let s = SyntheticSource::new(320, 180);
        let f = s.frame_at(1234);
        let lo = jpeg_encode(&f, 10).unwrap();
        let hi = jpeg_encode(&f, 95).unwrap();
        assert!(
            hi.len() > lo.len(),
            "q95 ({}B) should exceed q10 ({}B)",
            hi.len(),
            lo.len()
        );
    }

    #[test]
    fn resize_fits_box_and_preserves_aspect() {
        let f = Frame::solid(1920, 1080, [0, 0, 255, 255]);
        let r = resize_to_fit(&f, 1280, 720);
        assert_eq!((r.width, r.height), (1280, 720));
        assert_eq!(r.rgba.len(), 1280 * 720 * 4);
    }

    #[test]
    fn resize_never_upscales() {
        let f = Frame::solid(320, 240, [0, 255, 0, 255]);
        let r = resize_to_fit(&f, 1920, 1080);
        assert_eq!((r.width, r.height), (320, 240));
    }

    #[test]
    fn downscale_averages_exact_boxes() {
        // 2x2 -> 1x1: plain average of the four pixels.
        let mut f = Frame::solid(2, 2, [0, 0, 0, 255]);
        f.rgba[0..4].copy_from_slice(&[0, 100, 200, 255]);
        f.rgba[4..8].copy_from_slice(&[100, 100, 200, 255]);
        f.rgba[8..12].copy_from_slice(&[200, 100, 200, 255]);
        f.rgba[12..16].copy_from_slice(&[255, 255, 255, 255]);
        let r = resize_to_fit(&f, 1, 1);
        assert_eq!(
            (r.width, r.height),
            (2, 2),
            "never upscaled, never below source here"
        );
        // Force the downscale path with a 4x4 -> 2x2 (2x box average).
        let mut g = Frame::solid(4, 4, [0, 0, 0, 255]);
        for i in 0..16 {
            g.rgba[i * 4] = (i * 10) as u8;
        }
        let r = resize_to_fit(&g, 2, 2);
        assert_eq!((r.width, r.height), (2, 2));
        // Top-left output averages source (0,0),(1,0),(0,1),(1,1) = 0,10,40,50.
        assert_eq!(r.rgba[0], 25);
        // Bottom-right averages (2,2),(3,2),(2,3),(3,3) = 100,110,140,150.
        assert_eq!(r.rgba[12], 125);
    }

    #[test]
    fn downscale_fractional_weights() {
        // 3x1 -> 2x1 (via a 3x2 source so scaled_dims can shrink):
        // out0 covers src x in [0,1.5): (0*1 + 100*0.5)/1.5 = 33.3 -> 33
        // out1 covers [1.5,3): (100*0.5 + 200)/1.5... weights 0.5,1 -> 166.7 -> 167
        let mut f = Frame::solid(3, 2, [0, 0, 0, 255]);
        for row in 0..2 {
            for (x, v) in [0u8, 100, 200].iter().enumerate() {
                f.rgba[(row * 3 + x) * 4] = *v;
            }
        }
        let r = resize_to_fit(&f, 2, 2);
        assert_eq!((r.width, r.height), (2, 2));
        assert_eq!(r.rgba[0], 33);
        assert_eq!(r.rgba[4], 167);
        // Alpha stayed 255 everywhere.
        assert!(r.rgba.chunks(4).all(|p| p[3] == 255));
    }

    #[test]
    fn downscale_solid_color_is_exact() {
        let f = Frame::solid(1920, 1080, [12, 34, 56, 255]);
        for &(bw, bh) in &[(1280, 720), (960, 540), (638, 360)] {
            let r = resize_to_fit(&f, bw, bh);
            assert!(
                r.rgba.chunks(4).all(|p| p == [12, 34, 56, 255]),
                "solid color must survive {bw}x{bh} exactly"
            );
        }
    }

    #[test]
    fn encode_frame_end_to_end_dims() {
        let f = Frame {
            width: 2560,
            height: 1440,
            rgba: vec![128u8; 2560 * 1440 * 4],
            captured_at: Instant::now(),
        };
        let out = encode_frame(&f, 1280, 720, 75).unwrap();
        assert_eq!(decode_dims(&out), (1280, 720));
    }
}
