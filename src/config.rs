//! Presets and settings: what resolution/fps/bitrate to stream at,
//! plus validation so bad config fails loudly at startup, not mid-stream.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SourceKind {
    /// Animated test pattern. Works headless, on Wayland, in CI.
    Synthetic,
    /// Real screen via `scrap` (X11/XWayland; native Wayland is Phase 3).
    Screen,
}

impl SourceKind {
    pub fn parse(s: &str) -> Result<Self, ConfigError> {
        match s.to_ascii_lowercase().as_str() {
            "synthetic" | "test" | "pattern" => Ok(Self::Synthetic),
            "screen" | "scrap" | "wayland" | "real" => Ok(Self::Screen),
            other => Err(ConfigError::BadValue(format!(
                "unknown source '{other}' (want synthetic|screen)"
            ))),
        }
    }
    pub fn label(&self) -> &'static str {
        match self {
            Self::Synthetic => "synthetic",
            Self::Screen => "screen",
        }
    }
}

/// What audio (if any) rides along on the WebRTC stream. MJPEG
/// viewers never get audio (no <video> element to play it on).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum AudioMode {
    /// No audio track at all (video-only negotiation, zero overhead).
    Off,
    /// System/desktop output only (PulseAudio/PipeWire monitor source).
    System,
    /// Microphone only (default PulseAudio/PipeWire source).
    Mic,
    /// System output mixed with the microphone (Discord Go Live style).
    #[default]
    SystemMic,
    /// Synthetic sine tone — headless/CI/test patterns, like the
    /// synthetic video source. Lets the whole audio path be verified
    /// without audio hardware.
    Synthetic,
}

impl AudioMode {
    pub fn parse(s: &str) -> Result<Self, ConfigError> {
        let normalized: String = s
            .to_ascii_lowercase()
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .collect();
        match normalized.as_str() {
            "off" | "none" | "no" => Ok(Self::Off),
            "system" | "desktop" | "monitor" => Ok(Self::System),
            "mic" | "microphone" | "voice" => Ok(Self::Mic),
            "systemmic" | "both" | "mix" => Ok(Self::SystemMic),
            "synthetic" | "test" | "tone" => Ok(Self::Synthetic),
            other => Err(ConfigError::BadValue(format!(
                "unknown audio mode '{other}' (want off|system|mic|both|synthetic)"
            ))),
        }
    }
    pub fn label(&self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::System => "system",
            Self::Mic => "mic",
            Self::SystemMic => "system+mic",
            Self::Synthetic => "synthetic",
        }
    }
    /// Whether WebRTC negotiation should include an audio m-line.
    pub fn enabled(&self) -> bool {
        !matches!(self, Self::Off)
    }
    /// All labels for pick-lists (GUI).
    pub fn all_labels() -> [&'static str; 5] {
        ["off", "system", "mic", "system+mic", "synthetic"]
    }
}

/// H.264 encoder backend selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum EncoderKind {
    /// Hardware (VAAPI) when it probes OK on this machine, else libx264.
    #[default]
    Auto,
    /// Always system libx264 (software).
    Software,
    /// Hardware VAAPI via ffmpeg `h264_vaapi`; falls back to software
    /// (with a note) when the GPU/driver/ffmpeg path is unavailable.
    Hardware,
}

impl EncoderKind {
    pub fn parse(s: &str) -> Result<Self, ConfigError> {
        match s.to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "software" | "sw" | "x264" | "libx264" => Ok(Self::Software),
            "hardware" | "hw" | "vaapi" => Ok(Self::Hardware),
            other => Err(ConfigError::BadValue(format!(
                "unknown encoder '{other}' (want auto|software|hardware)"
            ))),
        }
    }
    pub fn label(&self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Software => "software",
            Self::Hardware => "hardware",
        }
    }
    pub fn all_labels() -> [&'static str; 3] {
        ["auto", "software", "hardware"]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Preset {
    pub name: &'static str,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// Target video bitrate (advisory for MJPEG today; authoritative for WebRTC).
    pub bitrate_kbps: u32,
    /// JPEG quality for the current MJPEG transport, 1..=100.
    pub jpeg_quality: u8,
}

pub const PRESETS: &[Preset] = &[
    Preset {
        name: "1080p60",
        width: 1920,
        height: 1080,
        fps: 60,
        bitrate_kbps: 8000,
        jpeg_quality: 72,
    },
    Preset {
        name: "1080p30",
        width: 1920,
        height: 1080,
        fps: 30,
        bitrate_kbps: 4500,
        jpeg_quality: 75,
    },
    Preset {
        name: "720p60",
        width: 1280,
        height: 720,
        fps: 60,
        bitrate_kbps: 4000,
        jpeg_quality: 72,
    },
    Preset {
        name: "720p30",
        width: 1280,
        height: 720,
        fps: 30,
        bitrate_kbps: 2500,
        jpeg_quality: 75,
    },
];

impl Preset {
    pub fn by_name(name: &str) -> Option<&'static Preset> {
        PRESETS.iter().find(|p| p.name.eq_ignore_ascii_case(name))
    }

    /// Build (but do not yet validate) a custom preset from a base preset
    /// with individual fields overridden — backs the CLI
    /// `--width/--height/--fps/--bitrate-kbps` overrides. `name` is
    /// synthesized from the final geometry, e.g. "custom-1280x720p30".
    /// Leaked to `&'static` because `Preset.name` is a `&'static str`;
    /// presets are created once at startup, so this is bounded.
    pub fn custom(
        base: &Preset,
        width: Option<u32>,
        height: Option<u32>,
        fps: Option<u32>,
        bitrate_kbps: Option<u32>,
    ) -> Preset {
        let w = width.unwrap_or(base.width);
        let h = height.unwrap_or(base.height);
        let f = fps.unwrap_or(base.fps);
        let name: &'static str = Box::leak(format!("custom-{w}x{h}p{f}").into_boxed_str());
        Preset {
            name,
            width: w,
            height: h,
            fps: f,
            bitrate_kbps: bitrate_kbps.unwrap_or(base.bitrate_kbps),
            jpeg_quality: base.jpeg_quality,
        }
    }
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.width < 16 || self.height < 16 || self.width > 7680 || self.height > 4320 {
            return Err(ConfigError::BadValue(format!(
                "preset {}: resolution {}x{} out of range",
                self.name, self.width, self.height
            )));
        }
        // Even dimensions are mandatory for H.264 later; enforce now so
        // switching transports never invalidates saved presets.
        if !self.width.is_multiple_of(2) || !self.height.is_multiple_of(2) {
            return Err(ConfigError::BadValue(format!(
                "preset {}: dimensions must be even",
                self.name
            )));
        }
        if self.fps == 0 || self.fps > 240 {
            return Err(ConfigError::BadValue(format!(
                "preset {}: fps {} out of range 1..=240",
                self.name, self.fps
            )));
        }
        if self.bitrate_kbps < 100 || self.bitrate_kbps > 100_000 {
            return Err(ConfigError::BadValue(format!(
                "preset {}: bitrate {} kbps out of range 100..=100000",
                self.name, self.bitrate_kbps
            )));
        }
        if !(1..=100).contains(&self.jpeg_quality) {
            return Err(ConfigError::BadValue(format!(
                "preset {}: jpeg quality {} out of range 1..=100",
                self.name, self.jpeg_quality
            )));
        }
        Ok(())
    }
}

fn default_audio() -> AudioMode {
    AudioMode::SystemMic
}
fn default_encoder() -> EncoderKind {
    EncoderKind::Auto
}
fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Settings {
    pub port: u16,
    pub bind: String,
    pub preset: String,
    pub source: SourceKind,
    /// Optional join PIN. `None` = anyone on the LAN may view.
    #[serde(default)]
    pub pin: Option<String>,
    /// Audio to send with the video (Phase 2). Absent in older config
    /// files -> default_audio().
    #[serde(default = "default_audio")]
    pub audio: AudioMode,
    /// H.264 encoder backend (Phase 2).
    #[serde(default = "default_encoder")]
    pub encoder: EncoderKind,
    /// Include the mouse cursor in captured screen frames (Phase 2).
    /// Wayland: portal CursorMode::EMBEDDED vs HIDDEN. X11/scrap never
    /// draws a cursor into frames regardless of this setting.
    #[serde(default = "default_true")]
    pub show_cursor: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            port: 8080,
            bind: "0.0.0.0".to_string(),
            preset: "720p30".to_string(),
            source: SourceKind::Synthetic,
            pin: None,
            audio: default_audio(),
            encoder: default_encoder(),
            show_cursor: true,
        }
    }
}

/// Default on-disk settings file (next to wherever the app is launched;
/// already covered by the repo `.gitignore`).
pub const SETTINGS_PATH: &str = "config.toml";

impl Settings {
    /// Load settings from a TOML file. Missing file -> defaults (not an
    /// error: first run). Unparsable file -> defaults with the error in
    /// `note`, so a hand-edited mistake never bricks startup; validation
    /// of field *values* still happens in `validate()` at start time.
    pub fn load(path: &str) -> (Self, Option<String>) {
        match std::fs::read_to_string(path) {
            Ok(text) => match toml::from_str::<Settings>(&text) {
                Ok(s) => (s, None),
                Err(e) => (
                    Self::default(),
                    Some(format!("{path}: ignoring unparsable settings ({e})")),
                ),
            },
            Err(_) => (Self::default(), None),
        }
    }

    /// Persist settings to a TOML file (best-effort at call sites).
    pub fn save(&self, path: &str) -> Result<(), String> {
        let text = toml::to_string(self).map_err(|e| format!("serialize settings: {e}"))?;
        std::fs::write(path, text).map_err(|e| format!("write {path}: {e}"))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigError {
    BadValue(String),
}

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BadValue(m) => write!(f, "invalid config: {m}"),
        }
    }
}
impl std::error::Error for ConfigError {}

impl Settings {
    pub fn validate(&self) -> Result<&'static Preset, ConfigError> {
        if self.port == 0 {
            return Err(ConfigError::BadValue(
                "port 0 invalid (would pick ephemeral; set e.g. 8080)".into(),
            ));
        }
        if self.bind.trim().is_empty() {
            return Err(ConfigError::BadValue("bind address empty".into()));
        }
        let preset = Preset::by_name(&self.preset).ok_or_else(|| {
            ConfigError::BadValue(format!(
                "unknown preset '{}' (want one of: {})",
                self.preset,
                PRESETS
                    .iter()
                    .map(|p| p.name)
                    .collect::<Vec<_>>()
                    .join(", ")
            ))
        })?;
        preset.validate()?;
        Ok(preset)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_builtin_presets_are_valid() {
        for p in PRESETS {
            p.validate().expect("builtin preset must validate");
        }
    }

    #[test]
    fn even_dimensions_enforced() {
        let bad = Preset {
            width: 1279,
            ..PRESETS[3]
        };
        assert!(bad.validate().is_err());
    }

    #[test]
    fn fps_and_bitrate_ranges_enforced() {
        assert!(Preset {
            fps: 0,
            ..PRESETS[0]
        }
        .validate()
        .is_err());
        assert!(Preset {
            fps: 241,
            ..PRESETS[0]
        }
        .validate()
        .is_err());
        assert!(Preset {
            bitrate_kbps: 50,
            ..PRESETS[0]
        }
        .validate()
        .is_err());
        assert!(Preset {
            jpeg_quality: 0,
            ..PRESETS[0]
        }
        .validate()
        .is_err());
        assert!(Preset {
            jpeg_quality: 101,
            ..PRESETS[0]
        }
        .validate()
        .is_err());
    }

    #[test]
    fn preset_lookup_is_case_insensitive() {
        assert_eq!(Preset::by_name("720P30").unwrap().width, 1280);
        assert!(Preset::by_name("4k-meme").is_none());
    }

    #[test]
    fn default_settings_validate() {
        let s = Settings::default();
        assert_eq!(s.validate().unwrap().name, "720p30");
    }

    #[test]
    fn port_zero_and_unknown_preset_rejected() {
        assert!(Settings {
            port: 0,
            ..Default::default()
        }
        .validate()
        .is_err());
        assert!(Settings {
            preset: "nope".into(),
            ..Default::default()
        }
        .validate()
        .is_err());
    }

    #[test]
    fn source_parse_roundtrip_and_garbage() {
        assert_eq!(
            SourceKind::parse("Synthetic").unwrap(),
            SourceKind::Synthetic
        );
        assert_eq!(SourceKind::parse("screen").unwrap(), SourceKind::Screen);
        assert!(SourceKind::parse("webcam").is_err());
        for k in [SourceKind::Synthetic, SourceKind::Screen] {
            assert_eq!(SourceKind::parse(k.label()).unwrap(), k);
        }
    }

    #[test]
    fn audio_mode_parse_labels_roundtrip() {
        for (s, want) in [
            ("off", AudioMode::Off),
            ("system", AudioMode::System),
            ("mic", AudioMode::Mic),
            ("system+mic", AudioMode::SystemMic),
            ("both", AudioMode::SystemMic),
            ("synthetic", AudioMode::Synthetic),
        ] {
            assert_eq!(AudioMode::parse(s).unwrap(), want);
            assert_eq!(AudioMode::parse(want.label()).unwrap(), want);
        }
        assert!(AudioMode::parse("loud").is_err());
        assert!(!AudioMode::Off.enabled());
        assert!(AudioMode::SystemMic.enabled());
    }

    #[test]
    fn encoder_kind_parse_labels_roundtrip() {
        for (s, want) in [
            ("auto", EncoderKind::Auto),
            ("software", EncoderKind::Software),
            ("x264", EncoderKind::Software),
            ("hardware", EncoderKind::Hardware),
            ("vaapi", EncoderKind::Hardware),
        ] {
            assert_eq!(EncoderKind::parse(s).unwrap(), want);
            assert_eq!(EncoderKind::parse(want.label()).unwrap(), want);
        }
        assert!(EncoderKind::parse("nvenc-please").is_err());
    }

    #[test]
    fn custom_preset_overrides_and_validates() {
        let p = Preset::custom(&PRESETS[3], Some(1600), Some(900), Some(60), Some(6000));
        assert_eq!(
            (p.width, p.height, p.fps, p.bitrate_kbps),
            (1600, 900, 60, 6000)
        );
        assert_eq!(
            p.jpeg_quality, PRESETS[3].jpeg_quality,
            "quality inherited from base"
        );
        p.validate().expect("custom preset must validate");
        // Partial override keeps the rest of the base.
        let q = Preset::custom(&PRESETS[3], None, None, Some(24), None);
        assert_eq!((q.width, q.height, q.fps), (1280, 720, 24));
        // Odd dimension is rejected by the shared validation.
        let bad = Preset::custom(&PRESETS[3], Some(1279), None, None, None);
        assert!(bad.validate().is_err());
    }

    #[test]
    fn settings_file_roundtrip_and_missing_file_defaults() {
        let dir = std::env::temp_dir();
        let path = dir.join(format!(
            "streamcast-settings-test-{}.toml",
            std::process::id()
        ));
        let path = path.to_str().unwrap().to_string();
        let _ = std::fs::remove_file(&path);

        // Missing file -> defaults, no note.
        let (s, note) = Settings::load(&path);
        assert!(note.is_none());
        assert_eq!(s.port, 8080);
        assert_eq!(s.audio, AudioMode::SystemMic);
        assert!(s.show_cursor);

        let want = Settings {
            pin: Some("9999".into()),
            audio: AudioMode::Mic,
            encoder: EncoderKind::Hardware,
            show_cursor: false,
            ..Default::default()
        };
        want.save(&path).expect("save settings");
        let (got, note) = Settings::load(&path);
        assert!(note.is_none(), "{note:?}");
        assert_eq!(got.pin.as_deref(), Some("9999"));
        assert_eq!(got.audio, AudioMode::Mic);
        assert_eq!(got.encoder, EncoderKind::Hardware);
        assert!(!got.show_cursor);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn settings_toml_roundtrip() {
        let s = Settings {
            pin: Some("1234".into()),
            ..Default::default()
        };
        // Serde roundtrip proves the fields are (de)serializable; real
        // TOML file persistence lands in Phase 2.
        let wire = serde_json::to_string(&s).unwrap();
        let back: Settings = serde_json::from_str(&wire).expect("parse back");
        assert_eq!(back.port, s.port);
        assert_eq!(back.preset, s.preset);
        assert_eq!(back.pin.as_deref(), Some("1234"));
        assert_eq!(back.source, s.source);
    }
}
