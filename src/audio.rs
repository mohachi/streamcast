//! Phase 2 audio: 48 kHz stereo s16le PCM -> Opus (libopus, low-delay
//! VOIP application, 20 ms frames) -> RTP via the WebRTC hub.
//!
//! Capture sources:
//! - system output: `parec -d @DEFAULT_MONITOR@` (PipeWire-Pulse
//!   monitor, Linux) / WASAPI loopback (Windows)
//! - microphone:    `parec -d @DEFAULT_SOURCE@` (Linux) / WASAPI
//!   capture endpoint (Windows)
//! - both: the two mixed sample-wise with clamping (`MixedSource`)
//! - synthetic: a quiet 440 Hz tone (`ToneSource`) so the whole audio
//!   path works headless/in CI, mirroring the synthetic video source
//!
//! `parec` emits exactly the 48 kHz stereo s16le stream we want and is
//! present wherever PipeWire-Pulse is; if it (or the Pulse server) is
//! unavailable the leg falls back to silence with an explanatory note
//! instead of killing the stream. Requires feature `webrtc` (links
//! the system libopus, like `h264` links libx264).

use crate::config::AudioMode;
#[cfg(not(target_os = "windows"))]
use std::io::Read;
#[cfg(not(target_os = "windows"))]
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

pub const SAMPLE_RATE: u32 = 48_000;
pub const CHANNELS: usize = 2;
/// Samples per channel in one 20 ms frame @48 kHz.
pub const FRAME_SAMPLES: usize = 960;
/// Interleaved i16 samples in one stereo frame.
pub const BLOCK_SAMPLES: usize = FRAME_SAMPLES * CHANNELS;
pub const BLOCK_BYTES: usize = BLOCK_SAMPLES * 2;
pub const FRAME_MS: u64 = 20;

#[cfg(not(target_os = "android"))]
const OPUS_APPLICATION_VOIP: i32 = 2048;

// --- libopus FFI (minimal: just what this module uses) ---
// Android builds do not link libopus: the platform encoder
// (MediaCodec) feeds Opus packets into the core directly, and
// decoding happens in the Kotlin shell. The stubs below keep
// this module's API compiling there.

#[cfg(not(target_os = "android"))]
#[allow(non_camel_case_types)]
enum OpusEncoderRaw {}
#[cfg(not(target_os = "android"))]
#[allow(non_camel_case_types)]
enum OpusDecoderRaw {}

#[cfg(not(target_os = "android"))]
#[cfg_attr(target_os = "windows", link(name = "opus", kind = "static"))]
#[cfg_attr(not(target_os = "windows"), link(name = "opus"))]
unsafe extern "C" {
    fn opus_encoder_create(
        fs: i32,
        channels: i32,
        application: i32,
        error: *mut i32,
    ) -> *mut OpusEncoderRaw;
    fn opus_encoder_destroy(enc: *mut OpusEncoderRaw);
    fn opus_encode(
        enc: *mut OpusEncoderRaw,
        pcm: *const i16,
        frame_size: i32,
        data: *mut u8,
        max_bytes: i32,
    ) -> i32;
    fn opus_decoder_create(fs: i32, channels: i32, error: *mut i32) -> *mut OpusDecoderRaw;
    fn opus_decoder_destroy(dec: *mut OpusDecoderRaw);
    fn opus_decode(
        dec: *mut OpusDecoderRaw,
        data: *const u8,
        len: i32,
        pcm: *mut i16,
        frame_size: i32,
        decode_fec: i32,
    ) -> i32;
}

/// Encode one 20 ms stereo PCM block (exactly `BLOCK_SAMPLES` i16)
/// into one Opus packet. Owned by the audio thread; not Sync.
#[cfg(not(target_os = "android"))]
pub struct OpusEncoder {
    enc: *mut OpusEncoderRaw,
}

#[cfg(not(target_os = "android"))]
impl OpusEncoder {
    pub fn new() -> Result<Self, String> {
        let mut err: i32 = 0;
        let enc = unsafe {
            opus_encoder_create(
                SAMPLE_RATE as i32,
                CHANNELS as i32,
                OPUS_APPLICATION_VOIP,
                &mut err,
            )
        };
        if enc.is_null() || err != 0 {
            return Err(format!("opus_encoder_create failed (err {err})"));
        }
        Ok(Self { enc })
    }

    /// Encode exactly one frame. Wrong-sized input is rejected here
    /// rather than silently producing garbage packets.
    pub fn encode(&mut self, pcm: &[i16]) -> Result<Vec<u8>, String> {
        if pcm.len() != BLOCK_SAMPLES {
            return Err(format!(
                "opus frame must be {BLOCK_SAMPLES} samples (20ms stereo), got {}",
                pcm.len()
            ));
        }
        // Opus at 128 kbps / 20 ms needs < 400 B; 4000 is generous.
        let mut out = vec![0u8; 4000];
        let n = unsafe {
            opus_encode(
                self.enc,
                pcm.as_ptr(),
                FRAME_SAMPLES as i32,
                out.as_mut_ptr(),
                out.len() as i32,
            )
        };
        if n < 0 {
            return Err(format!("opus_encode failed ({n})"));
        }
        out.truncate(n as usize);
        Ok(out)
    }
}

#[cfg(not(target_os = "android"))]
impl Drop for OpusEncoder {
    fn drop(&mut self) {
        if !self.enc.is_null() {
            unsafe { opus_encoder_destroy(self.enc) };
            self.enc = std::ptr::null_mut();
        }
    }
}

/// Minimal decoder, used by tests to verify encode round-trips.
#[cfg(not(target_os = "android"))]
pub struct OpusDecoder {
    dec: *mut OpusDecoderRaw,
}

#[cfg(not(target_os = "android"))]
impl OpusDecoder {
    pub fn new() -> Result<Self, String> {
        let mut err: i32 = 0;
        let dec = unsafe { opus_decoder_create(SAMPLE_RATE as i32, CHANNELS as i32, &mut err) };
        if dec.is_null() || err != 0 {
            return Err(format!("opus_decoder_create failed (err {err})"));
        }
        Ok(Self { dec })
    }

    /// Decode one packet; returns interleaved stereo samples.
    pub fn decode(&mut self, packet: &[u8]) -> Result<Vec<i16>, String> {
        let mut pcm = vec![0i16; BLOCK_SAMPLES];
        let n = unsafe {
            opus_decode(
                self.dec,
                packet.as_ptr(),
                packet.len() as i32,
                pcm.as_mut_ptr(),
                FRAME_SAMPLES as i32,
                0,
            )
        };
        if n < 0 {
            return Err(format!("opus_decode failed ({n})"));
        }
        pcm.truncate(n as usize * CHANNELS);
        Ok(pcm)
    }
}

#[cfg(not(target_os = "android"))]
impl Drop for OpusDecoder {
    fn drop(&mut self) {
        if !self.dec.is_null() {
            unsafe { opus_decoder_destroy(self.dec) };
            self.dec = std::ptr::null_mut();
        }
    }
}

/// Android stubs: no libopus in Android builds (see module note).
#[cfg(target_os = "android")]
pub struct OpusEncoder {
    _priv: (),
}

#[cfg(target_os = "android")]
impl OpusEncoder {
    pub fn new() -> Result<Self, String> {
        Err("libopus is not linked in Android builds; the platform encoder feeds Opus packets directly".into())
    }

    pub fn encode(&mut self, _pcm: &[i16]) -> Result<Vec<u8>, String> {
        Err("libopus unavailable on Android".into())
    }
}

#[cfg(target_os = "android")]
pub struct OpusDecoder {
    _priv: (),
}

#[cfg(target_os = "android")]
impl OpusDecoder {
    pub fn new() -> Result<Self, String> {
        Err("libopus is not linked in Android builds; the platform decoder handles Opus".into())
    }

    pub fn decode(&mut self, _packet: &[u8]) -> Result<Vec<i16>, String> {
        Err("libopus unavailable on Android".into())
    }
}

/// One block of stereo PCM per call. Blocking implementations
/// (parec) pace themselves in real time; instant ones (tone) are
/// paced by the caller's 20 ms deadline loop.
pub trait AudioSource: Send {
    fn next_block(&mut self) -> Option<Vec<i16>>;
}

/// Pure tone sample at absolute frame index `n` (both channels).
/// Amplitude 1/12 of full scale: audible in tests, not clipping.
pub fn tone_sample(n: u64) -> i16 {
    const FREQ: f64 = 440.0;
    let phase = 2.0 * std::f64::consts::PI * FREQ * (n as f64) / SAMPLE_RATE as f64;
    (phase.sin() * (i16::MAX as f64 / 12.0)) as i16
}

pub struct ToneSource {
    next_frame: u64,
}

impl ToneSource {
    pub fn new() -> Self {
        Self { next_frame: 0 }
    }
}

impl Default for ToneSource {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioSource for ToneSource {
    fn next_block(&mut self) -> Option<Vec<i16>> {
        let mut out = Vec::with_capacity(BLOCK_SAMPLES);
        for _ in 0..FRAME_SAMPLES {
            let s = tone_sample(self.next_frame);
            self.next_frame += 1;
            out.push(s);
            out.push(s);
        }
        Some(out)
    }
}

pub struct SilenceSource;

impl AudioSource for SilenceSource {
    fn next_block(&mut self) -> Option<Vec<i16>> {
        Some(vec![0i16; BLOCK_SAMPLES])
    }
}

/// Mix two legs sample-wise with i32 clamping. A leg returning None
/// contributes silence for that block (parec hiccup/dropout should
/// mute one input, not kill the stream); both None -> None so the
/// caller can back off instead of spinning.
pub struct MixedSource {
    a: Box<dyn AudioSource>,
    b: Box<dyn AudioSource>,
}

impl MixedSource {
    pub fn new(a: Box<dyn AudioSource>, b: Box<dyn AudioSource>) -> Self {
        Self { a, b }
    }
}

impl AudioSource for MixedSource {
    fn next_block(&mut self) -> Option<Vec<i16>> {
        let x = self.a.next_block();
        let y = self.b.next_block();
        match (x, y) {
            (None, None) => None,
            (Some(x), Some(y)) => Some(
                x.iter()
                    .zip(&y)
                    .map(|(p, q)| {
                        (*p as i32 + *q as i32).clamp(i16::MIN as i32, i16::MAX as i32) as i16
                    })
                    .collect(),
            ),
            (Some(x), None) => Some(x),
            (None, Some(y)) => Some(y),
        }
    }
}

// --- WASAPI leg support (Windows capture) ---
//
// Pure conversion helpers shared by the fallback format path: the
// device mix format (usually f32 stereo at the device rate) is
// normalized to interleaved f32 stereo, resampled to 48 kHz with
// linear interpolation, and converted to s16 stereo blocks. All
// platform-independent and unit-tested; the COM plumbing that
// feeds them is cfg(windows) further below.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // constructed by the Windows leg
enum SampleKind {
    F32,
    S16,
    S32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
struct PcmFormat {
    sample_rate: u32,
    channels: u16,
    kind: SampleKind,
}

impl PcmFormat {
    #[allow(dead_code)]
    fn bytes_per_sample(&self) -> usize {
        match self.kind {
            SampleKind::F32 | SampleKind::S32 => 4,
            SampleKind::S16 => 2,
        }
    }
    #[allow(dead_code)]
    fn frame_bytes(&self) -> usize {
        self.channels.max(1) as usize * self.bytes_per_sample()
    }
}

/// Decode little-endian samples to interleaved f32 stereo frames.
/// Mono is duplicated to both channels; >2 channels keeps the
/// first two. Trailing partial frames are dropped.
#[allow(dead_code)]
fn bytes_to_f32_stereo(bytes: &[u8], fmt: &PcmFormat) -> Vec<f32> {
    let fb = fmt.frame_bytes().max(1);
    let frames = bytes.len() / fb;
    let read = |i: usize, ch: usize| -> f32 {
        let off = i * fb + ch * fmt.bytes_per_sample();
        let b = &bytes[off..off + fmt.bytes_per_sample()];
        match fmt.kind {
            SampleKind::F32 => f32::from_le_bytes([b[0], b[1], b[2], b[3]]),
            SampleKind::S16 => i16::from_le_bytes([b[0], b[1]]) as f32 / 32768.0,
            SampleKind::S32 => i32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f32 / 2147483648.0,
        }
    };
    let mut out = Vec::with_capacity(frames * 2);
    for i in 0..frames {
        let l = read(i, 0);
        let r = if fmt.channels >= 2 { read(i, 1) } else { l };
        out.push(l);
        out.push(r);
    }
    out
}

/// Stateful linear-interpolation resampler: interleaved f32
/// stereo in at `src_rate`, interleaved f32 stereo out at
/// `SAMPLE_RATE`. The most recent input frame is always retained
/// (one frame of latency) so interpolation at block boundaries is
/// continuous. Identity rate emits samples unchanged.
#[allow(dead_code)]
struct Resampler {
    step: f64,
    buf: Vec<f32>,
    pos: f64,
}

#[allow(dead_code)]
impl Resampler {
    fn new(src_rate: u32) -> Self {
        Self {
            step: src_rate.max(1) as f64 / SAMPLE_RATE as f64,
            buf: Vec::new(),
            pos: 0.0,
        }
    }

    fn push(&mut self, input: &[f32]) -> Vec<f32> {
        self.buf.extend_from_slice(input);
        let frames = self.buf.len() / 2;
        let mut out = Vec::new();
        loop {
            let i = self.pos.floor() as usize;
            if i + 2 > frames {
                break; // need frames i and i+1 to interpolate
            }
            let frac = (self.pos - i as f64) as f32;
            for c in 0..2 {
                let a = self.buf[i * 2 + c];
                let b = self.buf[(i + 1) * 2 + c];
                out.push(a + (b - a) * frac);
            }
            self.pos += self.step;
        }
        // Drop consumed whole frames, keeping the last frame.
        let consumed = (self.pos.floor() as usize).min(frames.saturating_sub(1));
        if consumed > 0 {
            self.buf.drain(0..consumed * 2);
            self.pos -= consumed as f64;
        }
        out
    }
}

/// f32 stereo -> s16 stereo with clamping and rounding.
#[allow(dead_code)]
fn f32_stereo_to_s16(input: &[f32]) -> Vec<i16> {
    input
        .iter()
        .map(|&v| (v.clamp(-1.0, 1.0) * 32767.0).round() as i16)
        .collect()
}

/// `parec` child process streaming raw s16le PCM on stdout.
/// Linux/PipeWire-Pulse only (Windows uses WASAPI legs below).
#[cfg(not(target_os = "windows"))]
pub struct ParecSource {
    child: Child,
    stdout: ChildStdout,
    buf: Vec<u8>,
}

#[cfg(not(target_os = "windows"))]
impl ParecSource {
    /// `device`: "@DEFAULT_MONITOR@" (system output), "@DEFAULT_SOURCE@" (mic).
    pub fn spawn(device: &str) -> Result<Self, String> {
        let mut child = Command::new("parec")
            .args([
                "--format=s16le",
                &format!("--rate={SAMPLE_RATE}"),
                &format!("--channels={CHANNELS}"),
                "-d",
                device,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("spawn parec ({device}): {e}"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "parec stdout missing".to_string())?;
        Ok(Self {
            child,
            stdout,
            buf: vec![0u8; BLOCK_BYTES],
        })
    }
}

#[cfg(not(target_os = "windows"))]
impl AudioSource for ParecSource {
    fn next_block(&mut self) -> Option<Vec<i16>> {
        match self.stdout.read_exact(&mut self.buf) {
            Ok(()) => Some(
                self.buf
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|c| i16::from_le_bytes([c[0], c[1]]))
                    .collect(),
            ),
            Err(_) => None, // parec exited / pulse went away
        }
    }
}

#[cfg(not(target_os = "windows"))]
impl Drop for ParecSource {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(not(target_os = "windows"))]
fn parec_leg(device: &str, problems: &mut Vec<String>) -> Box<dyn AudioSource> {
    match ParecSource::spawn(device) {
        Ok(s) => Box::new(s),
        Err(e) => {
            problems.push(e);
            Box::new(SilenceSource)
        }
    }
}

// --- WASAPI legs (Windows) ---
//
// Polling capture clients, one per leg (loopback render endpoint
// for system audio, default capture endpoint for the microphone).
// windows-sys 0.61 ships the WASAPI functions/constants but no
// COM interface types, so the three vtables used here are
// declared by hand (same manual-FFI style as the opus bindings).
// COM is initialized lazily on the audio thread (MTA) in the
// first next_block call; construction only probes (below) so the
// GUI note is honest before the stream starts.

#[cfg(target_os = "windows")]
const IID_IMM_DEVICE_ENUMERATOR: windows_sys::core::GUID =
    windows_sys::core::GUID::from_u128(0xa95664d2_9614_4f35_a746_550bd8b8c85f);
#[cfg(target_os = "windows")]
const IID_IAUDIO_CLIENT: windows_sys::core::GUID =
    windows_sys::core::GUID::from_u128(0x1cb9ad4c_dbfa_4c32_a8c4_8c7f22f065a3);
#[cfg(target_os = "windows")]
const IID_IAUDIO_CAPTURE_CLIENT: windows_sys::core::GUID =
    windows_sys::core::GUID::from_u128(0xc8adbd64_5c51_4cae_b67e_fb9f297f6a71);
/// AUDCLNT_STREAMFLAGS_SRC (system sample-rate conversion to the
/// requested format). windows-sys 0.61 does not export the name;
/// the bit aliases CROSSPROCESS in current SDKs, harmless here.
#[cfg(target_os = "windows")]
const AUDCLNT_STREAMFLAGS_SRC_LOCAL: u32 = 0x0001_0000;

#[cfg(target_os = "windows")]
type ComFn0 = unsafe extern "system" fn(*mut std::ffi::c_void) -> i32;
#[cfg(target_os = "windows")]
type ComRelease = unsafe extern "system" fn(*mut std::ffi::c_void) -> u32;

#[cfg(target_os = "windows")]
#[repr(C)]
struct ImmDeviceEnumeratorVtbl {
    query_interface: usize,
    add_ref: usize,
    release: ComRelease,
    enum_audio_endpoints: usize,
    get_default_audio_endpoint: unsafe extern "system" fn(
        *mut std::ffi::c_void,
        i32,
        i32,
        *mut *mut std::ffi::c_void,
    ) -> i32,
    get_device: usize,
    register_notification: usize,
    unregister_notification: usize,
}

#[cfg(target_os = "windows")]
#[repr(C)]
struct ImmDeviceVtbl {
    query_interface: usize,
    add_ref: usize,
    release: ComRelease,
    activate: unsafe extern "system" fn(
        *mut std::ffi::c_void,
        *const windows_sys::core::GUID,
        u32,
        *mut std::ffi::c_void,
        *mut *mut std::ffi::c_void,
    ) -> i32,
    open_property_store: usize,
    get_id: unsafe extern "system" fn(*mut std::ffi::c_void, *mut *mut u16) -> i32,
    set_endpoint_visibility: usize,
    get_state: usize,
}

#[cfg(target_os = "windows")]
#[repr(C)]
struct AudioClientVtbl {
    query_interface: usize,
    add_ref: usize,
    release: ComRelease,
    initialize: unsafe extern "system" fn(
        *mut std::ffi::c_void,
        i32,
        u32,
        i64,
        i64,
        *const windows_sys::Win32::Media::Audio::WAVEFORMATEX,
        *const windows_sys::core::GUID,
    ) -> i32,
    get_buffer_size_max: usize,
    get_stream_latency: usize,
    get_current_padding: usize,
    is_format_supported: usize,
    get_mix_format: unsafe extern "system" fn(
        *mut std::ffi::c_void,
        *mut *mut windows_sys::Win32::Media::Audio::WAVEFORMATEX,
    ) -> i32,
    get_device_period: usize,
    start: ComFn0,
    stop: ComFn0,
    reset: usize,
    set_event_handle: usize,
    get_service: unsafe extern "system" fn(
        *mut std::ffi::c_void,
        *const windows_sys::core::GUID,
        *mut *mut std::ffi::c_void,
    ) -> i32,
}

#[cfg(target_os = "windows")]
#[repr(C)]
struct AudioCaptureClientVtbl {
    query_interface: usize,
    add_ref: usize,
    release: ComRelease,
    get_buffer: unsafe extern "system" fn(
        *mut std::ffi::c_void,
        *mut u32,
        *mut *mut u8,
        *mut u32,
        *mut u64,
    ) -> i32,
    release_buffer: unsafe extern "system" fn(*mut std::ffi::c_void, u32) -> i32,
    get_next_packet_size: unsafe extern "system" fn(*mut std::ffi::c_void, *mut u32) -> i32,
}

/// View an object's vtable as `T` (first field of every COM object).
#[cfg(target_os = "windows")]
unsafe fn com_vtbl<'a, T>(obj: *mut std::ffi::c_void) -> &'a T {
    &*(*(obj as *const *const u8) as *const T)
}

/// IUnknown::Release through the vtable (slot 2 in every COM
/// interface). Null-safe.
#[cfg(target_os = "windows")]
unsafe fn com_release(obj: *mut std::ffi::c_void) {
    if !obj.is_null() {
        let vt = com_vtbl::<ImmDeviceVtbl>(obj);
        (vt.release)(obj);
    }
}

#[cfg(target_os = "windows")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WasapiKind {
    Loopback,
    Mic,
}

#[cfg(target_os = "windows")]
impl WasapiKind {
    fn label(&self) -> &'static str {
        match self {
            Self::Loopback => "system output",
            Self::Mic => "microphone",
        }
    }
}

/// Live WASAPI client pair plus the COM apartment reference from
/// `wasapi_open_client`. Drop stops the client, releases both
/// interfaces, and balances CoInitializeEx.
#[cfg(target_os = "windows")]
struct WasapiInner {
    // Stored as usize so WasapiSource stays Send (raw COM pointers
    // are !Send); cast back at every use site. Only ever touched
    // on the audio thread between open and drop.
    client: usize,
    capture: usize,
}

#[cfg(target_os = "windows")]
impl Drop for WasapiInner {
    fn drop(&mut self) {
        // SAFETY: pointers from wasapi_open_client, released once
        // here and nowhere else; only used on the owning thread.
        unsafe {
            let client = self.client as *mut std::ffi::c_void;
            let capture = self.capture as *mut std::ffi::c_void;
            let vt = com_vtbl::<AudioClientVtbl>(client);
            let _ = (vt.stop)(client);
            com_release(capture);
            com_release(client);
            windows_sys::Win32::System::Com::CoUninitialize();
        }
    }
}

/// Streaming WASAPI capture source: one blocking 20 ms stereo
/// block per call, pacing itself by draining device packets.
#[cfg(target_os = "windows")]
pub struct WasapiSource {
    kind: WasapiKind,
    inner: Option<WasapiInner>,
    fmt: Option<PcmFormat>,
    resampler: Resampler,
    pending: Vec<i16>,
    dead: bool,
    warned: bool,
}

#[cfg(target_os = "windows")]
impl WasapiSource {
    fn new(kind: WasapiKind) -> Self {
        Self {
            kind,
            inner: None,
            fmt: None,
            resampler: Resampler::new(SAMPLE_RATE),
            pending: Vec::new(),
            dead: false,
            warned: false,
        }
    }

    fn warn_once(&mut self, msg: String) {
        if !self.warned {
            self.warned = true;
            tracing::warn!("wasapi {}: {msg}", self.kind.label());
        }
    }

    /// Initialize COM + client on first use (audio thread).
    /// Returns false once dead (init error already warned).
    fn ensure_started(&mut self) -> bool {
        if self.dead {
            return false;
        }
        if self.inner.is_some() {
            return true;
        }
        match wasapi_open_client(self.kind) {
            Ok((client, fmt, name)) => {
                // SAFETY: client from wasapi_open_client; on any
                // failure here it is released and COM balanced
                // before returning false.
                unsafe {
                    let vt = com_vtbl::<AudioClientVtbl>(client);
                    let mut cap: *mut std::ffi::c_void = std::ptr::null_mut();
                    let hr = (vt.get_service)(client, &IID_IAUDIO_CAPTURE_CLIENT, &mut cap);
                    let started = hr >= 0 && !cap.is_null() && (vt.start)(client) >= 0;
                    if !started {
                        com_release(cap);
                        com_release(client);
                        windows_sys::Win32::System::Com::CoUninitialize();
                        self.warn_once(format!("failed to start capture client (0x{hr:08x})"));
                        self.dead = true;
                        return false;
                    }
                    tracing::debug!(
                        "wasapi {}: capturing from {} ({:?} @{}Hz)",
                        self.kind.label(),
                        name,
                        fmt.kind,
                        fmt.sample_rate
                    );
                    self.resampler = Resampler::new(fmt.sample_rate);
                    self.fmt = Some(fmt);
                    self.inner = Some(WasapiInner {
                        client: client as usize,
                        capture: cap as usize,
                    });
                    true
                }
            }
            Err(e) => {
                self.warn_once(e);
                self.dead = true;
                false
            }
        }
    }
}

#[cfg(target_os = "windows")]
impl AudioSource for WasapiSource {
    fn next_block(&mut self) -> Option<Vec<i16>> {
        use std::time::Duration;
        if !self.ensure_started() {
            return None;
        }
        let fmt = self.fmt?;
        let poll_deadline = std::time::Instant::now() + Duration::from_millis(200);
        while self.pending.len() < BLOCK_SAMPLES {
            // SAFETY: inner pointers owned by this source, used
            // only on this thread until drop. The data pointer
            // from GetBuffer is copied before ReleaseBuffer.
            let progressed = unsafe {
                let inner = self.inner.as_ref()?;
                let capture = inner.capture as *mut std::ffi::c_void;
                let vt = com_vtbl::<AudioCaptureClientVtbl>(capture);
                let mut next = 0u32;
                let hr = (vt.get_next_packet_size)(capture, &mut next);
                if hr < 0 {
                    self.warn_once(format!("GetNextPacketSize failed (0x{hr:08x})"));
                    self.dead = true;
                    return None;
                }
                if next == 0 {
                    false // no packet yet: poll again after a nap
                } else {
                    let mut data: *mut u8 = std::ptr::null_mut();
                    let mut flags = 0u32;
                    let hr = (vt.get_buffer)(
                        capture,
                        &mut next,
                        &mut data,
                        &mut flags,
                        std::ptr::null_mut(),
                    );
                    if hr < 0 {
                        self.warn_once(format!("GetBuffer failed (0x{hr:08x})"));
                        self.dead = true;
                        return None;
                    }
                    let nbytes = next as usize * fmt.frame_bytes();
                    let silent = flags
                        & windows_sys::Win32::Media::Audio::AUDCLNT_BUFFERFLAGS_SILENT as u32
                        != 0;
                    let bytes: Vec<u8> = if silent || data.is_null() {
                        vec![0u8; nbytes]
                    } else {
                        std::slice::from_raw_parts(data, nbytes).to_vec()
                    };
                    let _ = (vt.release_buffer)(capture, next);
                    let f32s = bytes_to_f32_stereo(&bytes, &fmt);
                    let out = self.resampler.push(&f32s);
                    self.pending.extend(f32_stereo_to_s16(&out));
                    true
                }
            };
            if !progressed {
                if std::time::Instant::now() >= poll_deadline {
                    // Device stopped delivering (unplugged?):
                    // give up this block; the caller backs off
                    // and retries on the next call.
                    self.warn_once("capture stalled (no packets)".into());
                    return None;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        Some(self.pending.drain(0..BLOCK_SAMPLES).collect())
    }
}

/// Sample kind of a WAVEFORMATEX (extensible subformat aware).
#[cfg(target_os = "windows")]
fn waveformat_kind(wf: &windows_sys::Win32::Media::Audio::WAVEFORMATEX) -> Option<SampleKind> {
    use windows_sys::Win32::Media::Audio::WAVE_FORMAT_PCM;
    const WAVE_FORMAT_IEEE_FLOAT_LOCAL: u16 = 0x0003;
    // WAVE_FORMAT_EXTENSIBLE (0xFFFE): the real tag is the low
    // u16 of SubFormat.data1 in the WAVEFORMATEXTENSIBLE tail.
    let tag = if wf.wFormatTag == 0xFFFE {
        let ext = wf as *const _ as *const windows_sys::Win32::Media::Audio::WAVEFORMATEXTENSIBLE;
        let sub = unsafe { std::ptr::read_unaligned(std::ptr::addr_of!((*ext).SubFormat)) };
        (sub.data1 & 0xffff) as u16
    } else {
        wf.wFormatTag
    };
    match tag {
        x if x == WAVE_FORMAT_IEEE_FLOAT_LOCAL => Some(SampleKind::F32),
        x if x == WAVE_FORMAT_PCM as u16 => match wf.wBitsPerSample {
            16 => Some(SampleKind::S16),
            32 => Some(SampleKind::S32),
            _ => None,
        },
        _ => None,
    }
}

/// Open (but do not start) a WASAPI audio client for `kind`:
/// CoInitializeEx + enumerator + default endpoint + Activate +
/// Initialize. On Ok the caller owns one COM init reference plus
/// the client (release both, and CoUninitialize, when done). On
/// Err every partial acquisition has been released already.
#[cfg(target_os = "windows")]
fn wasapi_open_client(
    kind: WasapiKind,
) -> Result<(*mut std::ffi::c_void, PcmFormat, String), String> {
    use windows_sys::Win32::Media::Audio::*;
    use windows_sys::Win32::System::Com::*;
    // SAFETY: every call below uses initialized locals; COM
    // pointers are released on all failure paths before return.
    unsafe {
        let hr = CoInitializeEx(std::ptr::null(), COINIT_MULTITHREADED as u32);
        if hr < 0 {
            return Err(format!(
                "wasapi {}: CoInitializeEx failed (0x{hr:08x})",
                kind.label()
            ));
        }
        let work = || -> Result<(*mut std::ffi::c_void, PcmFormat, String), String> {
            let mut en: *mut std::ffi::c_void = std::ptr::null_mut();
            let hr = CoCreateInstance(
                &MMDeviceEnumerator,
                std::ptr::null_mut(),
                CLSCTX_ALL,
                &IID_IMM_DEVICE_ENUMERATOR,
                &mut en,
            );
            if hr < 0 || en.is_null() {
                return Err(format!(
                    "wasapi {}: MMDeviceEnumerator unavailable (0x{hr:08x})",
                    kind.label()
                ));
            }
            let (flow, role) = match kind {
                WasapiKind::Loopback => (eRender, eConsole),
                WasapiKind::Mic => (eCapture, eCommunications),
            };
            let mut dev: *mut std::ffi::c_void = std::ptr::null_mut();
            let hr = (com_vtbl::<ImmDeviceEnumeratorVtbl>(en).get_default_audio_endpoint)(
                en, flow, role, &mut dev,
            );
            com_release(en);
            if hr < 0 || dev.is_null() {
                return Err(format!(
                    "wasapi {}: no default {} endpoint (0x{hr:08x})",
                    kind.label(),
                    match kind {
                        WasapiKind::Loopback => "render",
                        WasapiKind::Mic => "capture",
                    }
                ));
            }
            // Device id string for the log (best-effort).
            let mut name = String::new();
            let mut pw: *mut u16 = std::ptr::null_mut();
            if (com_vtbl::<ImmDeviceVtbl>(dev).get_id)(dev, &mut pw) >= 0 && !pw.is_null() {
                let mut len = 0usize;
                while *pw.add(len) != 0 {
                    len += 1;
                }
                name = String::from_utf16_lossy(std::slice::from_raw_parts(pw, len));
                CoTaskMemFree(pw as *mut std::ffi::c_void);
            }
            let mut client: *mut std::ffi::c_void = std::ptr::null_mut();
            let hr = (com_vtbl::<ImmDeviceVtbl>(dev).activate)(
                dev,
                &IID_IAUDIO_CLIENT,
                CLSCTX_ALL,
                std::ptr::null_mut(),
                &mut client,
            );
            com_release(dev);
            if hr < 0 || client.is_null() {
                return Err(format!(
                    "wasapi {}: Activate failed (0x{hr:08x})",
                    kind.label()
                ));
            }
            let vt = com_vtbl::<AudioClientVtbl>(client);
            let loop_flag = if kind == WasapiKind::Loopback {
                AUDCLNT_STREAMFLAGS_LOOPBACK
            } else {
                0
            };
            // Primary: requested 48 kHz s16 stereo, engine converts.
            let mut want: WAVEFORMATEX = std::mem::zeroed();
            want.wFormatTag = WAVE_FORMAT_PCM as u16;
            want.nChannels = 2;
            want.nSamplesPerSec = SAMPLE_RATE;
            want.nAvgBytesPerSec = SAMPLE_RATE * 4;
            want.nBlockAlign = 4;
            want.wBitsPerSample = 16;
            let flags =
                AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_LOCAL | loop_flag;
            if (vt.initialize)(
                client,
                AUDCLNT_SHAREMODE_SHARED,
                flags,
                0,
                0,
                &want,
                std::ptr::null(),
            ) >= 0
            {
                return Ok((
                    client,
                    PcmFormat {
                        sample_rate: SAMPLE_RATE,
                        channels: 2,
                        kind: SampleKind::S16,
                    },
                    name,
                ));
            }
            // Fallback: device mix format, manual conversion.
            let mut pwf: *mut WAVEFORMATEX = std::ptr::null_mut();
            let fmt = if (vt.get_mix_format)(client, &mut pwf) >= 0 && !pwf.is_null() {
                let wf = &*pwf;
                waveformat_kind(wf).map(|k| PcmFormat {
                    sample_rate: wf.nSamplesPerSec,
                    channels: wf.nChannels,
                    kind: k,
                })
            } else {
                None
            };
            let result = fmt.and_then(|f| {
                let hr = (vt.initialize)(
                    client,
                    AUDCLNT_SHAREMODE_SHARED,
                    loop_flag,
                    0,
                    0,
                    pwf,
                    std::ptr::null(),
                );
                (hr >= 0).then_some((client, f, name.clone()))
            });
            if !pwf.is_null() {
                CoTaskMemFree(pwf as *mut std::ffi::c_void);
            }
            match result {
                Some(v) => Ok(v),
                None => {
                    com_release(client);
                    Err(format!("wasapi {}: Initialize failed", kind.label()))
                }
            }
        };
        match work() {
            Ok(v) => Ok(v),
            Err(e) => {
                CoUninitialize();
                Err(e)
            }
        }
    }
}

/// Probe that a WASAPI leg opens cleanly (used at construction
/// for the GUI note, mirroring a failed `parec` spawn). Returns
/// the device id on success.
#[cfg(target_os = "windows")]
fn wasapi_probe(kind: WasapiKind) -> Result<String, String> {
    let (client, _fmt, name) = wasapi_open_client(kind)?;
    // SAFETY: client from wasapi_open_client; released here
    // along with its COM init reference. Never started.
    unsafe {
        com_release(client);
        windows_sys::Win32::System::Com::CoUninitialize();
    }
    Ok(name)
}

#[cfg(target_os = "windows")]
fn wasapi_leg(kind: WasapiKind, problems: &mut Vec<String>) -> Box<dyn AudioSource> {
    match wasapi_probe(kind) {
        Ok(_name) => Box::new(WasapiSource::new(kind)),
        Err(e) => {
            problems.push(e);
            Box::new(SilenceSource)
        }
    }
}

/// Build the audio source for a mode. `Off` is handled by the caller
/// (no thread, no audio m-line). Real-capture legs that cannot start
/// fall back to silence with a note, mirroring `make_source` for video.
pub fn make_audio_source(
    mode: AudioMode,
    stop: Arc<AtomicBool>,
) -> (Option<Box<dyn AudioSource>>, Option<String>) {
    let _ = &stop; // stop is observed by the audio thread loop, not sources
    let mut problems: Vec<String> = Vec::new();
    let src: Box<dyn AudioSource> = match mode {
        AudioMode::Off => return (None, None),
        AudioMode::Synthetic => Box::new(ToneSource::new()),
        #[cfg(not(target_os = "windows"))]
        AudioMode::System => parec_leg("@DEFAULT_MONITOR@", &mut problems),
        #[cfg(not(target_os = "windows"))]
        AudioMode::Mic => parec_leg("@DEFAULT_SOURCE@", &mut problems),
        #[cfg(not(target_os = "windows"))]
        AudioMode::SystemMic => {
            let sys = parec_leg("@DEFAULT_MONITOR@", &mut problems);
            let mic = parec_leg("@DEFAULT_SOURCE@", &mut problems);
            Box::new(MixedSource::new(sys, mic))
        }
        #[cfg(target_os = "windows")]
        AudioMode::System => wasapi_leg(WasapiKind::Loopback, &mut problems),
        #[cfg(target_os = "windows")]
        AudioMode::Mic => wasapi_leg(WasapiKind::Mic, &mut problems),
        #[cfg(target_os = "windows")]
        AudioMode::SystemMic => {
            let sys = wasapi_leg(WasapiKind::Loopback, &mut problems);
            let mic = wasapi_leg(WasapiKind::Mic, &mut problems);
            Box::new(MixedSource::new(sys, mic))
        }
    };
    let note = if problems.is_empty() {
        None
    } else {
        Some(format!(
            "audio capture unavailable ({}) — that input is silent",
            problems.join("; ")
        ))
    };
    (Some(src), note)
}

/// Whether the stop flag is set (tiny helper for the audio loop).
pub fn stopped(stop: &AtomicBool) -> bool {
    stop.load(Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FixedSource(Vec<i16>);
    impl AudioSource for FixedSource {
        fn next_block(&mut self) -> Option<Vec<i16>> {
            Some(self.0.clone())
        }
    }
    struct NoneSource;
    impl AudioSource for NoneSource {
        fn next_block(&mut self) -> Option<Vec<i16>> {
            None
        }
    }

    #[test]
    fn tone_block_is_full_size_and_audible() {
        let mut t = ToneSource::new();
        let b = t.next_block().unwrap();
        assert_eq!(b.len(), BLOCK_SAMPLES);
        let peak = b.iter().map(|s| s.unsigned_abs()).max().unwrap();
        assert!(peak > 1000, "tone too quiet: peak {peak}");
        assert!(peak < i16::MAX as u16 / 4, "tone unexpectedly loud: {peak}");
        // Both channels identical (mono tone duplicated).
        assert!(b.as_chunks::<2>().0.iter().all(|c| c[0] == c[1]));
        // Phase advances: next block differs.
        let b2 = t.next_block().unwrap();
        assert_ne!(b, b2);
    }

    #[test]
    fn silence_is_zero() {
        let mut s = SilenceSource;
        assert!(s.next_block().unwrap().iter().all(|v| *v == 0));
    }

    #[test]
    fn mixed_source_clamps_and_tolerates_dead_leg() {
        let loud = FixedSource(vec![30_000i16; BLOCK_SAMPLES]);
        let loud2 = FixedSource(vec![30_000i16; BLOCK_SAMPLES]);
        let mut m = MixedSource::new(Box::new(loud), Box::new(loud2));
        let out = m.next_block().unwrap();
        assert!(
            out.iter().all(|v| *v == i16::MAX),
            "30000+30000 must clamp to i16::MAX"
        );

        let mut m = MixedSource::new(
            Box::new(NoneSource),
            Box::new(FixedSource(vec![7; BLOCK_SAMPLES])),
        );
        assert!(m.next_block().unwrap().iter().all(|v| *v == 7));

        let mut m = MixedSource::new(Box::new(NoneSource), Box::new(NoneSource));
        assert!(m.next_block().is_none());
    }

    #[test]
    fn bytes_to_f32_stereo_decodes_all_kinds() {
        // f32 stereo: (0.5, -0.25)
        let f = PcmFormat {
            sample_rate: 48000,
            channels: 2,
            kind: SampleKind::F32,
        };
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&0.5f32.to_le_bytes());
        bytes.extend_from_slice(&(-0.25f32).to_le_bytes());
        assert_eq!(bytes_to_f32_stereo(&bytes, &f), vec![0.5, -0.25]);

        // s16 mono duplicated to stereo: (16384, -16384) -> (0.5, 0.5), (-0.5, -0.5)
        let m = PcmFormat {
            sample_rate: 48000,
            channels: 1,
            kind: SampleKind::S16,
        };
        let bytes: Vec<u8> = [16384i16, -16384]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        assert_eq!(bytes_to_f32_stereo(&bytes, &m), vec![0.5, 0.5, -0.5, -0.5]);

        // s32 stereo: full-scale-ish values.
        let s = PcmFormat {
            sample_rate: 44100,
            channels: 2,
            kind: SampleKind::S32,
        };
        let bytes: Vec<u8> = [i32::MAX, 0].iter().flat_map(|v| v.to_le_bytes()).collect();
        let out = bytes_to_f32_stereo(&bytes, &s);
        assert!((out[0] - 1.0).abs() < 1e-6, "{out:?}");
        assert_eq!(out[1], 0.0);

        // Trailing partial frame dropped.
        let mut bytes = vec![0u8; 5];
        bytes.extend_from_slice(&1.0f32.to_le_bytes()); // 1 full f32 frame of 2ch? 5+4=9 bytes < 8? no: 2ch f32 frame = 8B
        let out = bytes_to_f32_stereo(&bytes, &f);
        assert_eq!(out.len(), 2, "one complete stereo frame only");
    }

    #[test]
    fn resampler_identity_at_48k() {
        let mut r = Resampler::new(48000);
        // Stereo frames with L==R: (0,0) (1,1) (2,2) (3,3).
        let input: Vec<f32> = (0..4).flat_map(|i| [i as f32, i as f32]).collect();
        let out = r.push(&input);
        // Last frame retained for boundary interpolation continuity.
        assert_eq!(out, vec![0.0, 0.0, 1.0, 1.0, 2.0, 2.0]);
        let out2 = r.push(&[4.0, 4.0]);
        assert_eq!(out2, vec![3.0, 3.0]);
    }

    #[test]
    fn resampler_441_to_48_length_and_ramp() {
        let mut r = Resampler::new(44100);
        // 441 stereo frames of a rising ramp (value == frame index).
        let input: Vec<f32> = (0..441).flat_map(|i| [i as f32, i as f32]).collect();
        let out = r.push(&input);
        let frames = out.len() / 2;
        // 441 input frames -> ~480 output frames, minus the retained tail.
        assert!((479..=481).contains(&frames), "frames={frames}");
        // Ramp stays monotonic and ends near the top of the ramp.
        assert!(out.windows(2).all(|w| w[0] <= w[1] + 1e-6));
        let last = out[out.len() - 2];
        assert!(last > 438.0 && last <= 441.0, "last={last}");
        // Constant signal resamples to the same constant.
        let mut r2 = Resampler::new(44100);
        let out = r2.push(&vec![0.25f32; 2 * 441]);
        assert!(out.iter().all(|&v| (v - 0.25).abs() < 1e-6));
    }

    #[test]
    fn f32_to_s16_clamps_and_rounds() {
        let out = f32_stereo_to_s16(&[0.0, 0.5, -0.5, 1.0, -1.0, 2.0, -2.0]);
        assert_eq!(out, vec![0, 16384, -16384, 32767, -32767, 32767, -32767]);
    }

    #[test]
    fn opus_roundtrip_preserves_tone_energy() {
        let mut enc = OpusEncoder::new().expect("opus encoder");
        let mut dec = OpusDecoder::new().expect("opus decoder");
        let mut tone = ToneSource::new();
        let pcm = tone.next_block().unwrap();
        let packet = enc.encode(&pcm).expect("encode");
        assert!(
            !packet.is_empty() && packet.len() < 1000,
            "packet {}B",
            packet.len()
        );
        let back = dec.decode(&packet).expect("decode");
        assert!(
            (back.len() as i32 - BLOCK_SAMPLES as i32).abs() <= 2 * CHANNELS as i32,
            "decoded {} samples",
            back.len()
        );
        let energy = |v: &[i16]| -> f64 { v.iter().map(|s| (*s as f64) * (*s as f64)).sum() };
        let ratio = energy(&back) / energy(&pcm);
        assert!(
            ratio > 0.3 && ratio < 3.0,
            "roundtrip energy ratio {ratio:.2}"
        );
        // Silence encodes to a tiny packet (comfort noise / SILC), still valid.
        let sp = enc
            .encode(&vec![0i16; BLOCK_SAMPLES])
            .expect("encode silence");
        assert!(!sp.is_empty());
        assert!(dec.decode(&sp).is_ok());
    }

    #[test]
    fn opus_encoder_rejects_wrong_frame_size() {
        let mut enc = OpusEncoder::new().expect("opus encoder");
        assert!(enc.encode(&[0i16; 100]).is_err());
        assert!(enc.encode(&[]).is_err());
    }

    #[test]
    fn make_audio_source_synthetic_and_off() {
        let stop = Arc::new(AtomicBool::new(false));
        let (src, note) = make_audio_source(AudioMode::Synthetic, Arc::clone(&stop));
        assert!(note.is_none());
        let mut src = src.expect("tone source");
        assert_eq!(src.next_block().unwrap().len(), BLOCK_SAMPLES);
        let (src, note) = make_audio_source(AudioMode::Off, stop);
        assert!(src.is_none() && note.is_none());
    }
}
