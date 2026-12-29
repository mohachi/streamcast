//! Phase 2 audio: 48 kHz stereo s16le PCM -> Opus (libopus, low-delay
//! VOIP application, 20 ms frames) -> RTP via the WebRTC hub.
//!
//! Capture sources (Linux-first, like the rest of streamcast):
//! - system output: `parec -d @DEFAULT_MONITOR@` (PipeWire-Pulse monitor)
//! - microphone:    `parec -d @DEFAULT_SOURCE@`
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

/// `parec` child process streaming raw s16le PCM on stdout.
/// Linux/PipeWire-Pulse only; Windows audio capture is not wired up
/// yet (see `make_audio_source`).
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

/// Build the audio source for a mode. `Off` is handled by the caller
/// (no thread, no audio m-line). Real-capture legs that cannot start
/// fall back to silence with a note, mirroring `make_source` for video.
pub fn make_audio_source(
    mode: AudioMode,
    stop: Arc<AtomicBool>,
) -> (Option<Box<dyn AudioSource>>, Option<String>) {
    let _ = &stop; // stop is observed by the audio thread loop, not sources
                   // Real capture legs are parec (Linux/PipeWire) only for now; on
                   // Windows report unavailable instead of spawning a missing binary.
    #[cfg(windows)]
    if matches!(
        mode,
        AudioMode::System | AudioMode::Mic | AudioMode::SystemMic
    ) {
        return (
            None,
            Some(
                "audio capture is not available on Windows yet — that input is silent".to_string(),
            ),
        );
    }
    #[allow(unused_mut)] // mutated only by the parec legs (not on Windows)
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
        // Unreachable on Windows (returned early above); present for
        // match exhaustiveness.
        #[cfg(target_os = "windows")]
        AudioMode::System | AudioMode::Mic | AudioMode::SystemMic => Box::new(SilenceSource),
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
