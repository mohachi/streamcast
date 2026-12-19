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
            other => Err(ConfigError::BadValue(format!("unknown source '{other}' (want synthetic|screen)"))),
        }
    }
    pub fn label(&self) -> &'static str {
        match self {
            Self::Synthetic => "synthetic",
            Self::Screen => "screen",
        }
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
    Preset { name: "1080p60", width: 1920, height: 1080, fps: 60, bitrate_kbps: 8000, jpeg_quality: 72 },
    Preset { name: "1080p30", width: 1920, height: 1080, fps: 30, bitrate_kbps: 4500, jpeg_quality: 75 },
    Preset { name: "720p60", width: 1280, height: 720, fps: 60, bitrate_kbps: 4000, jpeg_quality: 72 },
    Preset { name: "720p30", width: 1280, height: 720, fps: 30, bitrate_kbps: 2500, jpeg_quality: 75 },
];

impl Preset {
    pub fn by_name(name: &str) -> Option<&'static Preset> {
        PRESETS.iter().find(|p| p.name.eq_ignore_ascii_case(name))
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Settings {
    pub port: u16,
    pub bind: String,
    pub preset: String,
    pub source: SourceKind,
    /// Optional join PIN. `None` = anyone on the LAN may view.
    pub pin: Option<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            port: 8080,
            bind: "0.0.0.0".to_string(),
            preset: "720p30".to_string(),
            source: SourceKind::Synthetic,
            pin: None,
        }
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
            return Err(ConfigError::BadValue("port 0 invalid (would pick ephemeral; set e.g. 8080)".into()));
        }
        if self.bind.trim().is_empty() {
            return Err(ConfigError::BadValue("bind address empty".into()));
        }
        let preset = Preset::by_name(&self.preset).ok_or_else(|| {
            ConfigError::BadValue(format!(
                "unknown preset '{}' (want one of: {})",
                self.preset,
                PRESETS.iter().map(|p| p.name).collect::<Vec<_>>().join(", ")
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
        let bad = Preset { width: 1279, ..PRESETS[3] };
        assert!(bad.validate().is_err());
    }

    #[test]
    fn fps_and_bitrate_ranges_enforced() {
        assert!(Preset { fps: 0, ..PRESETS[0] }.validate().is_err());
        assert!(Preset { fps: 241, ..PRESETS[0] }.validate().is_err());
        assert!(Preset { bitrate_kbps: 50, ..PRESETS[0] }.validate().is_err());
        assert!(Preset { jpeg_quality: 0, ..PRESETS[0] }.validate().is_err());
        assert!(Preset { jpeg_quality: 101, ..PRESETS[0] }.validate().is_err());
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
        assert!(Settings { port: 0, ..Default::default() }.validate().is_err());
        assert!(Settings { preset: "nope".into(), ..Default::default() }.validate().is_err());
    }

    #[test]
    fn source_parse_roundtrip_and_garbage() {
        assert_eq!(SourceKind::parse("Synthetic").unwrap(), SourceKind::Synthetic);
        assert_eq!(SourceKind::parse("screen").unwrap(), SourceKind::Screen);
        assert!(SourceKind::parse("webcam").is_err());
        for k in [SourceKind::Synthetic, SourceKind::Screen] {
            assert_eq!(SourceKind::parse(k.label()).unwrap(), k);
        }
    }

    #[test]
    fn settings_toml_roundtrip() {
        let s = Settings { pin: Some("1234".into()), ..Default::default() };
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
