//! H.264 encoding via system libx264 (ultrafast + zerolatency presets).
//!
//! RGBA → YUV420 (BT.601 limited range, 2×2 chroma box averaging) →
//! libx264 → Annex-B access units (start codes, SPS/PPS repeated on
//! every IDR) ready for the RTP H.264 payloader. The encoder is owned
//! by the pipeline thread; recreate it when dimensions change.
//!
//! Requires feature `webrtc` (pulls in `x264-sys`, linked against the
//! system libx264).

use std::ffi::CString;
use std::os::raw::c_int;
use x264_sys as x;

fn clamp(v: i32, lo: i32, hi: i32) -> u8 {
    v.clamp(lo, hi) as u8
}

#[inline]
fn rgb_to_y(r: i32, g: i32, b: i32) -> u8 {
    clamp(((66 * r + 129 * g + 25 * b + 128) >> 8) + 16, 16, 235)
}
#[inline]
fn rgb_to_cb(r: i32, g: i32, b: i32) -> u8 {
    clamp(((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128, 16, 240)
}
#[inline]
fn rgb_to_cr(r: i32, g: i32, b: i32) -> u8 {
    clamp(((112 * r - 94 * g - 18 * b + 128) >> 8) + 128, 16, 240)
}

/// Convert tight RGBA (`width*height*4`, width/height even) into I420
/// planes. `y`/`u`/`v` must be sized `w*h`, `w*h/4`, `w*h/4`.
pub fn rgba_to_i420(rgba: &[u8], width: u32, height: u32, y: &mut [u8], u: &mut [u8], v: &mut [u8]) {
    let w = width as usize;
    let h = height as usize;
    debug_assert_eq!(rgba.len(), w * h * 4);
    debug_assert_eq!(y.len(), w * h);
    for row in 0..h {
        let src = &rgba[row * w * 4..(row + 1) * w * 4];
        let dst = &mut y[row * w..(row + 1) * w];
        for (d, px) in dst.iter_mut().zip(src.chunks_exact(4)) {
            *d = rgb_to_y(px[0] as i32, px[1] as i32, px[2] as i32);
        }
    }
    // Chroma: average each 2x2 block in RGB, then convert.
    let cw = w / 2;
    for by in 0..h / 2 {
        for bx in 0..cw {
            let (mut r, mut g, mut b) = (0i32, 0i32, 0i32);
            for dy in 0..2 {
                for dx in 0..2 {
                    let i = (((by * 2 + dy) * w + (bx * 2 + dx)) * 4) as usize;
                    r += rgba[i] as i32;
                    g += rgba[i + 1] as i32;
                    b += rgba[i + 2] as i32;
                }
            }
            let idx = by * cw + bx;
            u[idx] = rgb_to_cb(r / 4, g / 4, b / 4);
            v[idx] = rgb_to_cr(r / 4, g / 4, b / 4);
        }
    }
}

pub struct H264Encoder {
    enc: *mut x::x264_t,
    pub width: u32,
    pub height: u32,
    y: Vec<u8>,
    u: Vec<u8>,
    v: Vec<u8>,
    pts: i64,
}

impl H264Encoder {
    pub fn new(width: u32, height: u32, fps: u32, bitrate_kbps: u32) -> Result<Self, String> {
        if width == 0 || height == 0 || width % 2 != 0 || height % 2 != 0 {
            return Err(format!("H264 needs even non-zero dims, got {width}x{height}"));
        }
        let enc = unsafe {
            let mut param: x::x264_param_t = std::mem::zeroed();
            let preset = CString::new("ultrafast").unwrap();
            let tune = CString::new("zerolatency").unwrap();
            if x::x264_param_default_preset(&mut param, preset.as_ptr(), tune.as_ptr()) < 0 {
                return Err("x264_param_default_preset failed".into());
            }
            param.i_csp = x::X264_CSP_I420 as c_int;
            param.i_width = width as c_int;
            param.i_height = height as c_int;
            param.i_fps_num = fps.max(1);
            param.i_fps_den = 1;
            param.rc.i_bitrate = bitrate_kbps.max(100) as c_int;
            param.rc.i_vbv_max_bitrate = (bitrate_kbps.max(100) * 2) as c_int;
            param.rc.i_vbv_buffer_size = bitrate_kbps.max(100) as c_int;
            param.i_keyint_max = (fps.max(1) * 2) as c_int; // 2 s GOP
            param.b_annexb = 1;
            param.b_repeat_headers = 1;
            let e = x::x264_encoder_open(&mut param);
            if e.is_null() {
                return Err("x264_encoder_open failed".into());
            }
            e
        };
        Ok(Self {
            enc,
            width,
            height,
            y: vec![0; (width * height) as usize],
            u: vec![0; (width * height / 4) as usize],
            v: vec![0; (width * height / 4) as usize],
            pts: 0,
        })
    }

    /// Encode one RGBA frame (tight, matching this encoder's dims) into
    /// an Annex-B access unit. Empty vec = encoder buffered the frame
    /// (not expected with zerolatency tune, but handled).
    pub fn encode_frame(&mut self, rgba: &[u8], force_idr: bool) -> Result<Vec<u8>, String> {
        rgba_to_i420(rgba, self.width, self.height, &mut self.y, &mut self.u, &mut self.v);
        let w = self.width as usize;
        let mut out = Vec::with_capacity(64 * 1024);
        let mut first = true;
        // At most a couple iterations: zerolatency outputs immediately;
        // the loop only flushes if the encoder buffered anything.
        for _ in 0..4 {
            let ret = unsafe {
                let mut pic: x::x264_picture_t = std::mem::zeroed();
                x::x264_picture_init(&mut pic);
                if first {
                    pic.i_type = if force_idr {
                        x::X264_TYPE_IDR as c_int
                    } else {
                        x::X264_TYPE_AUTO as c_int
                    };
                    pic.i_pts = self.pts;
                    self.pts += 1;
                    pic.img.i_csp = x::X264_CSP_I420 as c_int;
                    pic.img.plane[0] = self.y.as_mut_ptr();
                    pic.img.i_stride[0] = w as c_int;
                    pic.img.plane[1] = self.u.as_mut_ptr();
                    pic.img.i_stride[1] = (w / 2) as c_int;
                    pic.img.plane[2] = self.v.as_mut_ptr();
                    pic.img.i_stride[2] = (w / 2) as c_int;
                } else {
                    // Flush picture: AUTO type, no planes.
                    pic.i_type = x::X264_TYPE_AUTO as c_int;
                    pic.i_pts = self.pts;
                    self.pts += 1;
                }
                first = false;

                let mut nal: *mut x::x264_nal_t = std::ptr::null_mut();
                let mut n_nal: c_int = 0;
                let mut pic_out: x::x264_picture_t = std::mem::zeroed();
                let r = x::x264_encoder_encode(
                    self.enc,
                    &mut nal,
                    &mut n_nal,
                    &mut pic,
                    &mut pic_out,
                );
                if r >= 0 && n_nal > 0 && !nal.is_null() {
                    for i in 0..n_nal as isize {
                        let n = &*nal.offset(i);
                        if n.i_payload > 0 && !n.p_payload.is_null() {
                            out.extend_from_slice(std::slice::from_raw_parts(
                                n.p_payload,
                                n.i_payload as usize,
                            ));
                        }
                    }
                }
                r
            };
            if ret < 0 {
                return Err(format!("x264_encoder_encode failed ({ret})"));
            }
            if ret > 0 {
                break;
            }
        }
        Ok(out)
    }
}

impl Drop for H264Encoder {
    fn drop(&mut self) {
        if !self.enc.is_null() {
            unsafe { x::x264_encoder_close(self.enc) };
            self.enc = std::ptr::null_mut();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn px(rgba: &[u8], x: usize, y: usize, w: usize) -> [u8; 3] {
        let i = (y * w + x) * 4;
        [rgba[i], rgba[i + 1], rgba[i + 2]]
    }

    #[test]
    fn i420_black_white_primaries() {
        let (w, h) = (4u32, 2u32);
        let mut rgba = vec![0u8; (w * h * 4) as usize];
        // row0: black, white, red, green ; row1: blue, black, white, red
        let cols: [[u8; 3]; 8] = [
            [0, 0, 0], [255, 255, 255], [255, 0, 0], [0, 255, 0],
            [0, 0, 255], [0, 0, 0], [255, 255, 255], [255, 0, 0],
        ];
        for (i, c) in cols.iter().enumerate() {
            rgba[i * 4..i * 4 + 3].copy_from_slice(c);
            rgba[i * 4 + 3] = 255;
        }
        let _ = px(&rgba, 0, 0, w as usize);
        let (mut y, mut u, mut v) = (vec![0u8; 8], vec![0u8; 2], vec![0u8; 2]);
        rgba_to_i420(&rgba, w, h, &mut y, &mut u, &mut v);
        assert_eq!(y[0], 16, "black Y");
        assert_eq!(y[1], 235, "white Y");
        assert_eq!(y[2], 82, "red Y (BT601)");
        // Green: ((129*255+128)>>8)+16 = 128+16=144? (32895+128)>>8=128 -> 144
        assert_eq!(y[3], 144, "green Y");
        assert_eq!(y[4], 41, "blue Y");
    }

    #[test]
    fn i420_chroma_of_solid_red_block() {
        // 2x2 all red -> single chroma sample: Cb=90, Cr=240 (BT601)
        let rgba: Vec<u8> = (0..4).flat_map(|_| [255u8, 0, 0, 255]).collect();
        let (mut y, mut u, mut v) = (vec![0u8; 4], vec![0u8; 1], vec![0u8; 1]);
        rgba_to_i420(&rgba, 2, 2, &mut y, &mut u, &mut v);
        assert_eq!(u[0], 90);
        assert_eq!(v[0], 240);
        assert!(y.iter().all(|&p| p == 82));
    }

    #[test]
    fn encoder_produces_annexb_access_unit() {
        let (w, h) = (64u32, 48u32);
        let mut rgba = vec![0u8; (w * h * 4) as usize];
        for i in (0..rgba.len()).step_by(4) {
            rgba[i] = 200;
            rgba[i + 1] = 100;
            rgba[i + 2] = 50;
            rgba[i + 3] = 255;
        }
        let mut enc = H264Encoder::new(w, h, 30, 1000).expect("encoder");
        let au = enc.encode_frame(&rgba, true).expect("encode");
        assert!(au.len() > 20, "access unit too small: {}B", au.len());
        assert!(
            au.starts_with(&[0, 0, 0, 1]) || au.starts_with(&[0, 0, 1]),
            "must start with Annex-B start code: {:02x?}",
            &au[..4.min(au.len())]
        );
        // Second frame (non-IDR) also encodes.
        let au2 = enc.encode_frame(&rgba, false).expect("encode2");
        assert!(!au2.is_empty());
    }

    #[test]
    fn encoder_rejects_odd_dims() {
        assert!(H264Encoder::new(63, 48, 30, 1000).is_err());
        assert!(H264Encoder::new(64, 47, 30, 1000).is_err());
        assert!(H264Encoder::new(0, 48, 30, 1000).is_err());
    }
}
