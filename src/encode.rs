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

/// Area-average downscale of a packed RGBA buffer. Each output
/// pixel averages the source rectangle it covers, weighted by
/// overlap area. Total work is O(source pixels).
fn area_downscale_rgba(src: &[u8], sw: u32, sh: u32, dw: u32, dh: u32) -> Vec<u8> {
    let (sw, sh, dw, dh) = (sw as usize, sh as usize, dw as usize, dh as usize);
    let mut out = vec![0u8; dw * dh * 4];
    let overlap = |a0: f64, a1: f64, b0: f64, b1: f64| (a1.min(b1) - a0.max(b0)).max(0.0);
    for dy in 0..dh {
        let y0 = dy as f64 * sh as f64 / dh as f64;
        let y1 = (dy + 1) as f64 * sh as f64 / dh as f64;
        let sy_lo = y0.floor() as usize;
        let sy_hi = (y1.ceil() as usize).min(sh);
        for dx in 0..dw {
            let x0 = dx as f64 * sw as f64 / dw as f64;
            let x1 = (dx + 1) as f64 * sw as f64 / dw as f64;
            let sx_lo = x0.floor() as usize;
            let sx_hi = (x1.ceil() as usize).min(sw);
            let (mut acc, mut wsum) = ([0f64; 4], 0f64);
            for sy in sy_lo..sy_hi {
                let wy = overlap(y0, y1, sy as f64, sy as f64 + 1.0);
                if wy <= 0.0 {
                    continue;
                }
                let row = &src[sy * sw * 4..(sy + 1) * sw * 4];
                for sx in sx_lo..sx_hi {
                    let wx = overlap(x0, x1, sx as f64, sx as f64 + 1.0);
                    let w = wx * wy;
                    if w <= 0.0 {
                        continue;
                    }
                    let px = &row[sx * 4..sx * 4 + 4];
                    for (a, &v) in acc.iter_mut().zip(px.iter()) {
                        *a += v as f64 * w;
                    }
                    wsum += w;
                }
            }
            if wsum > 0.0 {
                let at = (dy * dw + dx) * 4;
                for (i, a) in acc.iter().enumerate() {
                    out[at + i] = (a / wsum).round().clamp(0.0, 255.0) as u8;
                }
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
