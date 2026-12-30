//! H.264 encoding via system libx264 (ultrafast + zerolatency presets).
//!
//! RGBA → YUV420 (BT.601 limited range, 2×2 chroma box averaging) →
//! libx264 → Annex-B access units (start codes, SPS/PPS repeated on
//! every IDR) ready for the RTP H.264 payloader. The encoder is owned
//! by the pipeline thread; recreate it when dimensions change.
//!
//! Requires feature `webrtc`; the libx264 software encoder
//! additionally requires feature `x264` (linked against the
//! system libx264). Builds without `x264` (e.g. Android, where
//! the platform encoder feeds access units in externally) keep
//! the VAAPI encoder and report software encode as unavailable.

#[cfg(feature = "x264")]
use std::ffi::CString;
#[cfg(feature = "x264")]
use std::os::raw::c_int;
#[cfg(feature = "x264")]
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
pub fn rgba_to_i420(
    rgba: &[u8],
    width: u32,
    height: u32,
    y: &mut [u8],
    u: &mut [u8],
    v: &mut [u8],
) {
    let w = width as usize;
    let h = height as usize;
    debug_assert_eq!(rgba.len(), w * h * 4);
    debug_assert_eq!(y.len(), w * h);
    for row in 0..h {
        let src = &rgba[row * w * 4..(row + 1) * w * 4];
        let dst = &mut y[row * w..(row + 1) * w];
        for (d, px) in dst.iter_mut().zip(src.as_chunks::<4>().0.iter()) {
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
                    let i = ((by * 2 + dy) * w + (bx * 2 + dx)) * 4;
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

#[cfg(feature = "x264")]
pub struct H264Encoder {
    enc: *mut x::x264_t,
    pub width: u32,
    pub height: u32,
    /// Resolved x264 thread count (logged for CPU attribution).
    pub threads: i32,
    /// True when x264 auto-sized the thread count from core count.
    pub threads_auto: bool,
    y: Vec<u8>,
    u: Vec<u8>,
    v: Vec<u8>,
    pts: i64,
}

#[cfg(feature = "x264")]
impl H264Encoder {
    pub fn new(width: u32, height: u32, fps: u32, bitrate_kbps: u32) -> Result<Self, String> {
        if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
            return Err(format!(
                "H264 needs even non-zero dims, got {width}x{height}"
            ));
        }
        let (enc, threads, threads_auto) = unsafe {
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
            // x264 resolves i_threads<=0 ("auto") to the core count
            // internally; mirror that for the log line.
            let threads_auto = param.i_threads <= 0;
            let threads = if threads_auto {
                std::thread::available_parallelism()
                    .map(|n| n.get() as c_int)
                    .unwrap_or(1)
            } else {
                param.i_threads
            };
            let e = x::x264_encoder_open(&mut param);
            if e.is_null() {
                return Err("x264_encoder_open failed".into());
            }
            (e, threads, threads_auto)
        };
        Ok(Self {
            enc,
            width,
            height,
            threads,
            threads_auto,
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
        rgba_to_i420(
            rgba,
            self.width,
            self.height,
            &mut self.y,
            &mut self.u,
            &mut self.v,
        );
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
                let r =
                    x::x264_encoder_encode(self.enc, &mut nal, &mut n_nal, &mut pic, &mut pic_out);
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

#[cfg(feature = "x264")]
impl Drop for H264Encoder {
    fn drop(&mut self) {
        if !self.enc.is_null() {
            unsafe { x::x264_encoder_close(self.enc) };
            self.enc = std::ptr::null_mut();
        }
    }
}

// ---------------------------------------------------------------------
// Phase 2: hardware encode (VAAPI via an ffmpeg subprocess) + a
// unified VideoEncoder selecting software vs hardware at startup.
//
// Why a subprocess: libva FFI encoding is hundreds of lines of unsafe
// surface/config plumbing per-driver, while ffmpeg's h264_vaapi is one
// battle-tested pipeline (rawvideo in -> Annex-B out) usable on any
// GPU with a VAAPI driver. Frames are written to ffmpeg's stdin; a
// reader thread splits the output into access units at AUD markers
// (ffmpeg `-aud 1`) and hands them back with the capture timestamp of
// the frame that produced them, so the pipeline's publish loop stays
// simple. The encoder PROBES itself at construction (one black frame,
// AU expected within 2 s): on machines without a VAAPI driver (e.g.
// Intel without intel-media-driver) creation fails fast and the
// caller falls back to libx264 with a note instead of stalling.

use crate::config::EncoderKind;
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::Instant;

/// Splits an Annex-B byte stream into access units at AUD (NAL type 9)
/// start codes. Holds any trailing partial AU until more data arrives.
/// Pure and unit-tested without ffmpeg.
#[derive(Default)]
pub struct AudSplitter {
    buf: Vec<u8>,
}

fn aud_positions(buf: &[u8]) -> Vec<usize> {
    let mut pos = Vec::new();
    let mut i = 0usize;
    while i + 3 < buf.len() {
        // 4-byte start code 00 00 00 01, NAL header at i+4.
        if buf[i] == 0 && buf[i + 1] == 0 && buf[i + 2] == 0 && buf[i + 3] == 1 {
            if i + 4 < buf.len() && buf[i + 4] & 0x1f == 9 {
                pos.push(i);
            }
            i += 4;
            continue;
        }
        // 3-byte start code 00 00 01, NAL header at i+3.
        if buf[i] == 0 && buf[i + 1] == 0 && buf[i + 2] == 1 {
            if i + 3 < buf.len() && buf[i + 3] & 0x1f == 9 {
                pos.push(i);
            }
            i += 3;
            continue;
        }
        i += 1;
    }
    pos
}

impl AudSplitter {
    pub fn push(&mut self, chunk: &[u8]) -> Vec<Vec<u8>> {
        self.buf.extend_from_slice(chunk);
        let mut out = Vec::new();
        loop {
            let starts = aud_positions(&self.buf);
            if starts.len() < 2 {
                break;
            }
            // Everything before the second AUD is one complete AU.
            let au: Vec<u8> = self.buf.drain(..starts[1]).collect();
            if !au.is_empty() {
                out.push(au);
            }
        }
        out
    }
}

pub struct VaapiEncoder {
    /// Input (capture) dims fed to ffmpeg stdin.
    in_w: u32,
    in_h: u32,
    /// Output (encoded) dims after GPU scaling.
    out_w: u32,
    out_h: u32,
    fps: u32,
    bitrate_kbps: u32,
    device: String,
    child: Option<Child>,
    ftx: Option<mpsc::SyncSender<Vec<u8>>>,
    writer: Option<std::thread::JoinHandle<()>>,
    rx: Option<mpsc::Receiver<Vec<u8>>>,
    reader: Option<std::thread::JoinHandle<()>>,
    pending_ts: VecDeque<Instant>,
    started: bool,
}

/// Keep a child console app (ffmpeg) from opening its own console
/// window when spawned from this GUI process on Windows.
#[cfg(windows)]
fn hide_console(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
}

#[cfg(not(windows))]
fn hide_console(_cmd: &mut Command) {}

impl VaapiEncoder {
    /// Create + probe. Err = VAAPI unusable here (no driver/device/
    /// ffmpeg, or no AU produced) — caller falls back to software.
    // In/out dims + fps/bitrate/device/probe as plain args: this is
    // a constructor called from a handful of sites; a params struct
    // would add ceremony without clarity.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        in_w: u32,
        in_h: u32,
        out_w: u32,
        out_h: u32,
        fps: u32,
        bitrate_kbps: u32,
        device: String,
        probe: bool,
    ) -> Result<Self, String> {
        if in_w == 0 || in_h == 0 || !in_w.is_multiple_of(2) || !in_h.is_multiple_of(2) {
            return Err(format!(
                "VAAPI needs even non-zero input dims, got {in_w}x{in_h}"
            ));
        }
        if out_w == 0 || out_h == 0 || !out_w.is_multiple_of(2) || !out_h.is_multiple_of(2) {
            return Err(format!(
                "VAAPI needs even non-zero output dims, got {out_w}x{out_h}"
            ));
        }
        let mut enc = Self {
            in_w,
            in_h,
            out_w,
            out_h,
            fps: fps.max(1),
            bitrate_kbps: bitrate_kbps.max(100),
            device,
            child: None,
            ftx: None,
            writer: None,
            rx: None,
            reader: None,
            pending_ts: VecDeque::new(),
            started: false,
        };
        enc.spawn()?;
        if !probe {
            // Deferred-probe mode (pipeline): no black-frame warmup;
            // encode() has a watchdog that errors if no AU ever
            // arrives, and the caller falls back to software then.
            // This keeps encoder (re)creation off the critical path —
            // probing used to stall the pipeline thread for hundreds
            // of ms on every adaptive step-down.
            return Ok(enc);
        }
        // Probe: feed black frames until one complete AU comes back
        // (≤2 s). More than one frame is needed: h264_vaapi holds the
        // first frame before emitting (one-frame encoder delay,
        // verified empirically), and our AUD splitter can only
        // release an AU once the NEXT AU's delimiter arrives — so a
        // single-frame probe could never succeed even on a healthy
        // VAAPI setup.
        let black = vec![0u8; (in_w * in_h * 4) as usize];
        let deadline = Instant::now() + std::time::Duration::from_secs(2);
        let mut probed = false;
        while Instant::now() < deadline && !probed {
            if let Err(e) = enc.write_frame(&black, Instant::now()) {
                enc.shutdown();
                return Err(format!("vaapi probe write failed: {e}"));
            }
            // Poll briefly for an AU, then feed another frame.
            let poll_end = Instant::now() + std::time::Duration::from_millis(120);
            while Instant::now() < poll_end {
                match enc.rx.as_ref().unwrap().try_recv() {
                    Ok(_au) => {
                        probed = true;
                        break;
                    }
                    Err(mpsc::TryRecvError::Empty) => {
                        std::thread::sleep(std::time::Duration::from_millis(10))
                    }
                    Err(mpsc::TryRecvError::Disconnected) => break,
                }
            }
        }
        enc.pending_ts.clear(); // probe frames' timestamps are not real frames
        if !probed {
            enc.shutdown();
            return Err("vaapi probe: ffmpeg produced no access unit within 2s \
                 (missing VAAPI driver? try installing intel-media-driver / mesa-amdgpu)"
                .into());
        }
        Ok(enc)
    }

    fn filter_graph(&self) -> String {
        if self.in_w == self.out_w && self.in_h == self.out_h {
            "format=nv12,hwupload".to_string()
        } else {
            format!(
                "format=nv12,hwupload,scale_vaapi=w={}:h={}",
                self.out_w, self.out_h
            )
        }
    }

    fn spawn(&mut self) -> Result<(), String> {
        let gop = (self.fps * 2).max(1);
        let mut cmd = Command::new("ffmpeg");
        cmd.args(["-hide_banner", "-loglevel", "error"])
            .args(["-vaapi_device", &self.device])
            .args(["-f", "rawvideo", "-pix_fmt", "rgba"])
            .args(["-s", &format!("{}x{}", self.in_w, self.in_h)])
            .args(["-r", &self.fps.to_string(), "-i", "pipe:0"])
            // GPU scaling (scale_vaapi) instead of a ~50ms CPU resize
            // per frame; skipped when input already matches output.
            .args(["-vf", &self.filter_graph()])
            .args(["-c:v", "h264_vaapi"])
            .args(["-rc_mode", "CBR"])
            .args(["-b:v", &format!("{}k", self.bitrate_kbps)])
            .args(["-maxrate", &format!("{}k", self.bitrate_kbps)])
            .args(["-bufsize", &format!("{}k", self.bitrate_kbps)])
            .args([
                "-g",
                &gop.to_string(),
                "-bf",
                "0",
                "-aud",
                "1",
                "-flush_packets",
                "1",
            ])
            .args(["-f", "h264", "pipe:1"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        hide_console(&mut cmd);
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("spawn ffmpeg (h264_vaapi on {}): {e}", self.device))?;
        let mut stdin = child.stdin.take().ok_or("ffmpeg stdin missing")?;
        let mut stdout = child.stdout.take().ok_or("ffmpeg stdout missing")?;
        // Writer thread owns stdin: the pipeline thread must never
        // block on a pipe write (ffmpeg startup/rate-control hiccups
        // would freeze publishing and add recovering lag downstream).
        // Bounded channel (2): when ffmpeg falls behind, frames are
        // dropped here instead of queueing latency.
        let (ftx, frx) = mpsc::sync_channel::<Vec<u8>>(2);
        let writer = std::thread::Builder::new()
            .name("vaapi-writer".into())
            .spawn(move || {
                while let Ok(frame) = frx.recv() {
                    if stdin.write_all(&frame).is_err() {
                        break;
                    }
                }
            })
            .map_err(|e| format!("spawn vaapi writer thread: {e}"))?;
        let (tx, rx) = mpsc::channel::<Vec<u8>>();
        let reader = std::thread::Builder::new()
            .name("vaapi-reader".into())
            .spawn(move || {
                let mut splitter = AudSplitter::default();
                let mut buf = vec![0u8; 16 * 1024];
                loop {
                    match stdout.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            for au in splitter.push(&buf[..n]) {
                                if tx.send(au).is_err() {
                                    return;
                                }
                            }
                        }
                    }
                }
            })
            .map_err(|e| format!("spawn vaapi reader thread: {e}"))?;
        self.ftx = Some(ftx);
        self.writer = Some(writer);
        self.child = Some(child);
        self.rx = Some(rx);
        self.reader = Some(reader);
        self.started = false;
        Ok(())
    }

    fn shutdown(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        self.ftx.take(); // writer sees disconnect (or its write fails post-kill)
        if let Some(w) = self.writer.take() {
            let _ = w.join();
        }
        if let Some(r) = self.reader.take() {
            let _ = r.join();
        }
        self.rx = None;
        self.pending_ts.clear();
        self.started = false;
    }

    fn restart(&mut self) -> Result<(), String> {
        self.shutdown();
        self.spawn()
    }

    /// Queue one frame for the writer thread. Returns Ok(true) when
    /// accepted, Ok(false) when dropped because ffmpeg is behind
    /// (channel full) — the pipeline must never block here.
    fn write_frame(&mut self, rgba: &[u8], ts: Instant) -> Result<bool, String> {
        let tx = self.ftx.as_ref().ok_or("vaapi ffmpeg not running")?;
        match tx.try_send(rgba.to_vec()) {
            Ok(()) => {
                self.pending_ts.push_back(ts);
                self.started = true;
                Ok(true)
            }
            Err(mpsc::TrySendError::Full(_)) => Ok(false),
            Err(mpsc::TrySendError::Disconnected(_)) => {
                Err("vaapi writer thread gone (ffmpeg died?)".into())
            }
        }
    }

    /// Feed one frame; return any completed (capture_ts, AU) pairs
    /// (usually 0 or 1 — ffmpeg timestamps trail input slightly).
    pub fn encode(
        &mut self,
        rgba: &[u8],
        force_idr: bool,
        ts: Instant,
    ) -> Result<Vec<(Instant, Vec<u8>)>, String> {
        // No in-band keyframe-forcing for pipe input; a fresh ffmpeg
        // process starts with an IDR (and repeats SPS/PPS), which is
        // exactly what a newly-joined viewer needs. Occasional (join /
        // quality switch), so the ~100 ms respawn cost is acceptable.
        if force_idr && self.started {
            self.restart()?;
        }
        self.write_frame(rgba, ts)?;
        let mut out = Vec::new();
        if let Some(rx) = &self.rx {
            while let Ok(au) = rx.try_recv() {
                let t = self.pending_ts.pop_front().unwrap_or(ts);
                out.push((t, au));
            }
        }
        // Watchdog (deferred-probe mode): a dead/hung ffmpeg accepts
        // frames into the void. If complete AUs lag input by a lot,
        // fail so the caller recreates (and falls back to software).
        if self.pending_ts.len() > 12 {
            return Err(format!(
                "vaapi watchdog: {} frames fed, no access units (ffmpeg stalled?)",
                self.pending_ts.len()
            ));
        }
        Ok(out)
    }
}

impl Drop for VaapiEncoder {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// First render node (`/dev/dri/renderD128` preferred), if any.
pub fn detect_render_device() -> Option<String> {
    let preferred = "/dev/dri/renderD128";
    if std::path::Path::new(preferred).exists() {
        return Some(preferred.to_string());
    }
    let entries = std::fs::read_dir("/dev/dri").ok()?;
    let mut names: Vec<String> = entries
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("renderD"))
        .collect();
    names.sort();
    names.first().map(|n| format!("/dev/dri/{n}"))
}

/// Selected H.264 encoder (software libx264 or hardware VAAPI).
pub enum VideoEncoder {
    #[cfg(feature = "x264")]
    Software(H264Encoder),
    Vaapi(VaapiEncoder),
}

impl VideoEncoder {
    pub fn backend_label(&self) -> &'static str {
        match self {
            #[cfg(feature = "x264")]
            Self::Software(_) => "libx264",
            Self::Vaapi(_) => "h264_vaapi",
        }
    }
    /// Worker-thread description for the "encoder ready" log line
    /// (CPU attribution: x264 threadpool vs pipeline thread).
    pub fn threads_label(&self) -> String {
        match self {
            #[cfg(feature = "x264")]
            Self::Software(e) => {
                if e.threads_auto {
                    format!("{} (auto)", e.threads)
                } else {
                    format!("{}", e.threads)
                }
            }
            Self::Vaapi(_) => "n/a".to_string(),
        }
    }
    /// Encoded output width (what viewers see).
    pub fn width(&self) -> u32 {
        match self {
            #[cfg(feature = "x264")]
            Self::Software(e) => e.width,
            Self::Vaapi(e) => e.out_w,
        }
    }
    pub fn height(&self) -> u32 {
        match self {
            #[cfg(feature = "x264")]
            Self::Software(e) => e.height,
            Self::Vaapi(e) => e.out_h,
        }
    }
    /// Input width this encoder expects to be fed.
    pub fn in_width(&self) -> u32 {
        match self {
            #[cfg(feature = "x264")]
            Self::Software(e) => e.width,
            Self::Vaapi(e) => e.in_w,
        }
    }
    pub fn in_height(&self) -> u32 {
        match self {
            #[cfg(feature = "x264")]
            Self::Software(e) => e.height,
            Self::Vaapi(e) => e.in_h,
        }
    }
    pub fn is_vaapi(&self) -> bool {
        matches!(self, Self::Vaapi(_))
    }
    /// Encode one frame; returns (capture_ts, Annex-B AU) pairs ready
    /// to publish (0..n: VAAPI may lag a frame, libx264 is immediate).
    pub fn encode(
        &mut self,
        rgba: &[u8],
        force_idr: bool,
        ts: Instant,
    ) -> Result<Vec<(Instant, Vec<u8>)>, String> {
        match self {
            #[cfg(feature = "x264")]
            Self::Software(e) => {
                let au = e.encode_frame(rgba, force_idr)?;
                if au.is_empty() {
                    Ok(Vec::new())
                } else {
                    Ok(vec![(ts, au)])
                }
            }
            Self::Vaapi(e) => e.encode(rgba, force_idr, ts),
        }
    }
}

/// Create the encoder for `kind`, probing hardware when asked/auto.
/// Hardware failure always degrades to libx264 with an explanatory
/// note (never to no-stream): HW encode is an optimization, not a
/// single point of failure.
// Same rationale as VaapiEncoder::new: flat dimension args here.
#[allow(clippy::too_many_arguments)]
pub fn make_video_encoder(
    kind: EncoderKind,
    in_w: u32,
    in_h: u32,
    out_w: u32,
    out_h: u32,
    fps: u32,
    bitrate_kbps: u32,
    probe: bool,
) -> (Option<VideoEncoder>, Option<String>) {
    let software = |note: Option<String>| -> (Option<VideoEncoder>, Option<String>) {
        #[cfg(feature = "x264")]
        {
            match H264Encoder::new(out_w, out_h, fps, bitrate_kbps) {
                Ok(e) => (Some(VideoEncoder::Software(e)), note),
                Err(e2) => (None, Some(format!("{e2} (software fallback also failed)"))),
            }
        }
        #[cfg(not(feature = "x264"))]
        {
            let _ = note;
            (
                None,
                Some("libx264 software encode not compiled in this build".to_string()),
            )
        }
    };
    match kind {
        EncoderKind::Software => software(None),
        EncoderKind::Auto | EncoderKind::Hardware => {
            let Some(device) = detect_render_device() else {
                return software(Some(
                    if cfg!(target_os = "windows") {
                        "no hardware encoder on Windows yet — using libx264 software encode"
                    } else {
                        "no /dev/dri/renderD* device — using libx264 software encode"
                    }
                    .into(),
                ));
            };
            match VaapiEncoder::new(
                in_w,
                in_h,
                out_w,
                out_h,
                fps,
                bitrate_kbps,
                device.clone(),
                probe,
            ) {
                Ok(e) => (Some(VideoEncoder::Vaapi(e)), None),
                Err(err) => software(Some(format!(
                    "hardware encode unavailable on {device} ({err}) — using libx264"
                ))),
            }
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
            [0, 0, 0],
            [255, 255, 255],
            [255, 0, 0],
            [0, 255, 0],
            [0, 0, 255],
            [0, 0, 0],
            [255, 255, 255],
            [255, 0, 0],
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
    #[cfg(feature = "x264")]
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
    fn aud_splitter_splits_access_units() {
        // Fake stream: [AUD SPS IDR...][AUD slice...][AUD slice...]
        let au = |tag: u8| -> Vec<u8> {
            let mut v = vec![0, 0, 0, 1, 0x09, 0x10];
            v.extend_from_slice(b"\x00\x00\x00\x01\x67"); // SPS-ish
            v.push(tag);
            v
        };
        let stream: Vec<u8> = [au(1), au(2), au(3)].concat();
        let mut sp = AudSplitter::default();
        // Fed whole: first two AUs complete, third held as partial.
        let got = sp.push(&stream);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0], au(1));
        assert_eq!(got[1], au(2));
        // Byte-by-byte feeding must reassemble identically.
        let mut sp2 = AudSplitter::default();
        let mut got2 = Vec::new();
        for b in &stream {
            got2.extend(sp2.push(&[*b]));
        }
        assert_eq!(got2, vec![au(1), au(2)]);
        // Junk before the first AUD is dropped with the first AU slot.
        let mut sp3 = AudSplitter::default();
        let mut junk_stream = vec![0xFF, 0xEE];
        junk_stream.extend_from_slice(&stream);
        let got3 = sp3.push(&junk_stream);
        assert_eq!(got3.len(), 2);
        assert!(
            got3[0].starts_with(&[0xFF, 0xEE]),
            "leading junk rides with first AU"
        );
    }

    #[test]
    fn vaapi_encoder_probes_or_skips() {
        // Machines without a VAAPI driver (this dev box: Intel iGPU,
        // no intel-media-driver) must fail probe fast, not hang/panic.
        let Some(device) = detect_render_device() else {
            eprintln!("no render device; skipping vaapi probe");
            return;
        };
        match VaapiEncoder::new(64, 48, 64, 48, 30, 1000, device, true) {
            Err(e) => eprintln!("vaapi unavailable here (expected fallback path): {e}"),
            Ok(mut enc) => {
                let rgba = vec![128u8; 64 * 48 * 4];
                let mut aus = Vec::new();
                for _ in 0..5 {
                    aus.extend(
                        enc.encode(&rgba, false, Instant::now())
                            .expect("vaapi encode"),
                    );
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                assert!(!aus.is_empty(), "vaapi produced no access units");
                let au = &aus[0].1;
                assert!(
                    au.starts_with(&[0, 0, 0, 1]) || au.starts_with(&[0, 0, 1]),
                    "AU must start with Annex-B start code"
                );
            }
        }
    }

    #[test]
    #[cfg(feature = "x264")]
    fn make_video_encoder_software_and_fallback() {
        let (enc, note) = make_video_encoder(EncoderKind::Software, 64, 48, 64, 48, 30, 1000, true);
        assert!(enc.is_some() && note.is_none());
        // Hardware kind must yield SOME encoder (vaapi or sw fallback).
        let (enc, note) = make_video_encoder(EncoderKind::Hardware, 64, 48, 64, 48, 30, 1000, true);
        let enc = enc.expect("hardware kind must fall back to software, never None");
        if let Some(note) = note {
            assert_eq!(enc.backend_label(), "libx264");
            assert!(note.contains("libx264"));
        }
    }

    #[test]
    fn vaapi_encoder_scales_on_gpu() {
        // Input 320x240 -> output 160x120 via scale_vaapi. Skips
        // gracefully where VAAPI is unavailable (probe fails).
        let Some(device) = detect_render_device() else {
            return;
        };
        let mut enc = match VaapiEncoder::new(320, 240, 160, 120, 30, 500, device, true) {
            Ok(e) => e,
            Err(e) => {
                eprintln!("vaapi scaled probe unavailable: {e}");
                return;
            }
        };
        assert_eq!(
            (enc.in_w, enc.in_h, enc.out_w, enc.out_h),
            (320, 240, 160, 120)
        );
        let rgba = vec![90u8; 320 * 240 * 4];
        let mut aus = Vec::new();
        for _ in 0..6 {
            aus.extend(
                enc.encode(&rgba, false, Instant::now())
                    .expect("scaled encode"),
            );
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        assert!(!aus.is_empty(), "scaled vaapi produced no AUs");
        assert!(aus[0].1.starts_with(&[0, 0, 0, 1]) || aus[0].1.starts_with(&[0, 0, 1]));
    }

    #[test]
    #[cfg(feature = "x264")]
    fn encoder_rejects_odd_dims() {
        assert!(H264Encoder::new(63, 48, 30, 1000).is_err());
        assert!(H264Encoder::new(64, 47, 30, 1000).is_err());
        assert!(H264Encoder::new(0, 48, 30, 1000).is_err());
    }
}
