//! streamcast binary entry point.
//! Default: egui GUI (feature `gui`). `--headless`: server only, useful
//! for testing, services, and machines without a display.
//!
//! Settings come from `config.toml` (if present) with CLI flags
//! overriding individual fields; the GUI writes its choices back to
//! the file on Start.

#![cfg_attr(windows, windows_subsystem = "windows")]

use clap::Parser;
use streamcast::config::{AudioMode, EncoderKind, Preset, Settings, SourceKind, SETTINGS_PATH};
use streamcast::runtime::PipelineOpts;

#[cfg(feature = "gui")]
mod gui;

const LICENSE_TEXT: &str = include_str!("../LICENSE");
const THIRD_PARTY_TEXT: &str = include_str!("../THIRD_PARTY_LICENSES");

#[derive(Parser, Debug)]
#[command(
    name = "streamcast",
    version,
    about = "LAN screen streaming to browser viewers and native apps",
    long_about = "LAN screen streaming to browser viewers and native streamcast apps — no cloud, no internet needed.\n\nstreamcast is developed by Mohachi and released under the MIT license. Viewers need only a browser; native apps discover streams automatically on the LAN.",
    after_help = "License: MIT (streamcast contributors). Run with --license for the full text, --credits for third-party dependency licenses."
)]
struct Args {
    /// Run without the GUI (server + pipeline only).
    #[arg(long)]
    headless: bool,
    /// Frame source: synthetic (test pattern) or screen (real display).
    #[arg(long)]
    source: Option<String>,
    /// Preset: 1080p60 | 1080p30 | 720p60 | 720p30.
    #[arg(long)]
    preset: Option<String>,
    /// TCP port for the viewer web server.
    #[arg(long)]
    port: Option<u16>,
    /// Bind address.
    #[arg(long)]
    bind: Option<String>,
    /// Optional join PIN viewers must supply as ?pin=NNNN.
    #[arg(long)]
    pin: Option<String>,
    /// Audio (WebRTC only): off | system | mic | both | synthetic.
    #[arg(long)]
    audio: Option<String>,
    /// Video encoder: auto (VAAPI if available) | software | hardware.
    #[arg(long)]
    encoder: Option<String>,
    /// Hide the mouse cursor in captured screen frames.
    #[arg(long)]
    no_cursor: bool,
    /// Custom geometry overrides (headless): stream width.
    #[arg(long)]
    width: Option<u32>,
    /// Custom geometry overrides (headless): stream height.
    #[arg(long)]
    height: Option<u32>,
    /// Custom geometry overrides (headless): frames per second.
    #[arg(long)]
    fps: Option<u32>,
    /// Custom geometry overrides (headless): video bitrate, kbps.
    #[arg(long)]
    bitrate_kbps: Option<u32>,
    /// Print the MIT license text and exit.
    #[arg(long)]
    license: bool,
    /// Print third-party dependency licenses and exit.
    #[arg(long)]
    credits: bool,
}

/// Log file location: next to the executable (where double-click
/// launches find it), falling back to the CWD, then the temp dir.
pub(crate) fn log_file_path() -> std::path::PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(std::env::temp_dir)
        .join("streamcast.log")
}

#[derive(Clone)]
struct LogWriter {
    file: Option<std::sync::Arc<std::sync::Mutex<std::fs::File>>>,
    stderr: bool,
}

impl std::io::Write for LogWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let mut n = buf.len();
        if let Some(f) = &self.file {
            let mut f = f.lock().unwrap_or_else(|e| e.into_inner());
            n = f.write(buf)?;
        }
        if self.stderr {
            let _ = std::io::stderr().write_all(buf);
        }
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        if let Some(f) = &self.file {
            let _ = f.lock().unwrap_or_else(|e| e.into_inner()).flush();
        }
        Ok(())
    }
}

/// Initialize tracing to a log file (always) plus stderr in debug
/// builds (or when the file cannot be opened, so logs are never lost
/// silently). Returns the log path.
fn init_logging() -> std::path::PathBuf {
    use std::sync::Arc;
    let path = log_file_path();
    if let Ok(meta) = std::fs::metadata(&path) {
        if meta.len() > 10_000_000 {
            let _ = std::fs::rename(&path, path.with_extension("log.1"));
        }
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .ok()
        .map(|f| Arc::new(std::sync::Mutex::new(f)));
    let writer = LogWriter {
        stderr: cfg!(debug_assertions) || file.is_none(),
        file,
    };
    tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "streamcast=debug,info".into()),
        )
        .init();

    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        tracing::error!("panic: {info}");
        tracing::error!("backtrace:\n{}", std::backtrace::Backtrace::force_capture());
        prev_hook(info);
    }));
    path
}

fn main() -> anyhow::Result<()> {
    let log_path = init_logging();

    if cfg!(debug_assertions) {
        tracing::warn!(
            "DEBUG build: encoding is ~10x slower than release — latency will be seconds. \
             Rebuild with `cargo run --release` for live streaming."
        );
    }

    let args = Args::parse();

    // License/credits corners: print and exit before any server/GUI.
    if args.license {
        print!("{LICENSE_TEXT}");
        return Ok(());
    }
    if args.credits {
        print!("{THIRD_PARTY_TEXT}");
        return Ok(());
    }

    // Base settings from config.toml (defaults when absent), CLI wins.
    let (mut settings, note) = Settings::load(SETTINGS_PATH);
    if let Some(n) = note {
        tracing::warn!("{n}");
    }
    if let Some(v) = &args.source {
        settings.source = SourceKind::parse(v)?;
    }
    if let Some(v) = &args.preset {
        settings.preset = v.clone();
    }
    if let Some(v) = args.port {
        settings.port = v;
    }
    if let Some(v) = &args.bind {
        settings.bind = v.clone();
    }
    if let Some(v) = &args.pin {
        settings.pin = if v.is_empty() { None } else { Some(v.clone()) };
    }
    if let Some(v) = &args.audio {
        settings.audio = AudioMode::parse(v)?;
    }
    if let Some(v) = &args.encoder {
        settings.encoder = EncoderKind::parse(v)?;
    }
    if args.no_cursor {
        settings.show_cursor = false;
    }
    let base_preset = *settings.validate()?;

    // Custom geometry (headless power feature; the GUI pick-list is
    // preset-based and ignores these).
    let has_custom = args.width.is_some()
        || args.height.is_some()
        || args.fps.is_some()
        || args.bitrate_kbps.is_some();
    let preset = if has_custom && args.headless {
        let p = Preset::custom(
            &base_preset,
            args.width,
            args.height,
            args.fps,
            args.bitrate_kbps,
        );
        p.validate()?;
        p
    } else {
        base_preset
    };
    if has_custom && !args.headless {
        tracing::warn!(
            "--width/--height/--fps/--bitrate-kbps apply in headless mode only; ignoring in GUI"
        );
    }

    tracing::info!(
        "streamcast {} starting on {} {}; source={} preset={} {}x{}@{} audio={} encoder={} bind={}:{} show_cursor={} pin={}; log file: {}",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH,
        settings.source.label(),
        preset.name,
        preset.width,
        preset.height,
        preset.fps,
        settings.audio.label(),
        settings.encoder.label(),
        settings.bind,
        settings.port,
        settings.show_cursor,
        if settings.pin.is_some() { "set" } else { "off" },
        log_path.display(),
    );
    // App-lifetime usage summary, emitted on exit (see
    // resource_log). Explicitly dropped before the exit line.
    let app_usage = streamcast::resource_log::ResourceEvent::new("app");

    let opts = PipelineOpts {
        show_cursor: settings.show_cursor,
        audio: settings.audio,
        encoder: settings.encoder,
    };

    let result = if args.headless {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?;
        rt.block_on(streamcast::runtime::run_headless(
            settings.bind.clone(),
            settings.port,
            preset,
            settings.source,
            settings.pin.clone(),
            opts,
        ))
    } else {
        #[cfg(feature = "gui")]
        {
            gui::run(settings)
        }
        #[cfg(not(feature = "gui"))]
        {
            anyhow::bail!(
                "this build has no GUI (feature `gui` disabled); rerun with --headless or rebuild with default features"
            )
        }
    };
    drop(app_usage);
    match &result {
        Ok(()) => tracing::info!("streamcast exiting normally"),
        Err(e) => tracing::error!("streamcast exiting with error: {e}"),
    }
    result
}
