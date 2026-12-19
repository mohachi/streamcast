//! streamcast binary entry point.
//! Default: Iced GUI (feature `gui`). `--headless`: server only, useful
//! for testing, services, and machines without a display.

use clap::Parser;
use streamcast::config::{Settings, SourceKind};

#[cfg(feature = "gui")]
mod gui;

#[derive(Parser, Debug)]
#[command(name = "streamcast", about = "LAN screen streaming to browser viewers")]
struct Args {
    /// Run without the GUI (server + pipeline only).
    #[arg(long)]
    headless: bool,
    /// Frame source: synthetic (test pattern) or screen (real display).
    #[arg(long, default_value = "synthetic")]
    source: String,
    /// Preset: 1080p60 | 1080p30 | 720p60 | 720p30
    #[arg(long, default_value = "720p30")]
    preset: String,
    /// TCP port for the viewer web server.
    #[arg(long, default_value_t = 8080)]
    port: u16,
    /// Bind address.
    #[arg(long, default_value = "0.0.0.0")]
    bind: String,
    /// Optional join PIN viewers must supply as ?pin=NNNN.
    #[arg(long)]
    pin: Option<String>,
}

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "streamcast=info".into()),
        )
        .init();

    if cfg!(debug_assertions) {
        tracing::warn!(
            "DEBUG build: JPEG encoding is ~10x slower than release — latency will be seconds. \
             Rebuild with `cargo run --release` for live streaming."
        );
    }

    let args = Args::parse();
    let settings = Settings {
        port: args.port,
        bind: args.bind.clone(),
        preset: args.preset.clone(),
        source: SourceKind::parse(&args.source)?,
        pin: args.pin.clone(),
    };
    let preset = *settings.validate()?;

    if args.headless {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?;
        rt.block_on(streamcast::runtime::run_headless(
            args.bind,
            args.port,
            preset,
            settings.source,
            args.pin,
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
    }
}
