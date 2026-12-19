//! Iced GUI host application.
//!
//! Pressing Start activates a `Subscription` that runs the whole
//! streaming stack (capture pipeline thread + Axum server) as a stream
//! of `Message`s; stats arrive every 500 ms. Stopping drops the
//! subscription, which cancels the server future and joins the
//! pipeline thread via `PipelineHandle`'s `Drop`.

use streamcast::config::{Preset, Settings, SourceKind, PRESETS};
use streamcast::runtime::spawn_pipeline;
use streamcast::server::{build_router, AppState};
use streamcast::stats::{Stats, StatsSnapshot};
use futures_util::SinkExt;
use iced::widget::{button, column, pick_list, row, text};
use iced::{Element, Length, Subscription, Task, Theme};
use std::sync::Arc;
use std::time::Duration;

#[derive(Debug, Clone)]
pub enum Message {
    PresetSelected(String),
    SourceSelected(String),
    Toggle,
    CopyUrl,
    Stats(StatsSnapshot),
    Serving(String),
    Note(String),
    Failed(String),
}

/// Identity + payload of one streaming session. Changing any field
/// (incl. the monotonically increasing `id`) respawns the subscription.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct StreamCfg {
    id: u64,
    bind: String,
    port: u16,
    preset: String,
    source: SourceKind,
    pin: Option<String>,
}

pub struct App {
    bind: String,
    port: u16,
    pin: Option<String>,
    preset: String,
    source: SourceKind,
    running: bool,
    run_id: u64,
    join_url: String,
    stats: Option<StatsSnapshot>,
    note: Option<String>,
    error: Option<String>,
}

impl App {
    pub fn new(settings: Settings) -> Self {
        Self {
            bind: settings.bind,
            port: settings.port,
            pin: settings.pin,
            preset: settings.preset,
            source: settings.source,
            running: false,
            run_id: 0,
            join_url: String::new(),
            stats: None,
            note: None,
            error: None,
        }
    }

    fn stream_cfg(&self) -> StreamCfg {
        StreamCfg {
            id: self.run_id,
            bind: self.bind.clone(),
            port: self.port,
            preset: self.preset.clone(),
            source: self.source,
            pin: self.pin.clone(),
        }
    }

    pub fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::PresetSelected(p) => {
                if !self.running {
                    self.preset = p;
                }
                Task::none()
            }
            Message::SourceSelected(s) => {
                if !self.running {
                    if let Ok(kind) = SourceKind::parse(&s) {
                        self.source = kind;
                    }
                }
                Task::none()
            }
            Message::Toggle => {
                if self.running {
                    self.running = false;
                    self.stats = None;
                    self.note = None;
                } else {
                    self.run_id += 1;
                    self.running = true;
                    self.error = None;
                    self.note = None;
                    let ip = streamcast::net::detect_lan_ip();
                    self.join_url = streamcast::net::join_url(ip, self.port);
                }
                Task::none()
            }
            Message::CopyUrl => {
                if self.join_url.is_empty() {
                    Task::none()
                } else {
                    iced::clipboard::write(self.join_url.clone())
                }
            }
            Message::Stats(snap) => {
                self.stats = Some(snap);
                Task::none()
            }
            Message::Serving(url) => {
                self.join_url = url;
                self.running = true;
                Task::none()
            }
            Message::Note(n) => {
                self.note = Some(n);
                Task::none()
            }
            Message::Failed(e) => {
                self.error = Some(e);
                self.running = false;
                self.stats = None;
                Task::none()
            }
        }
    }

    pub fn view(&self) -> Element<'_, Message> {
        let preset_names: Vec<String> = PRESETS.iter().map(|p| p.name.to_string()).collect();
        let source_names = vec!["synthetic".to_string(), "screen".to_string()];

        let mut col = column![
            text("streamcast").size(30),
            text("Stream this screen to browser viewers on your LAN — latency target < 1 s, no viewer install needed."),
            row![
                text("Preset:"),
                pick_list(preset_names, Some(self.preset.clone()), Message::PresetSelected),
            ]
            .spacing(8),
            row![
                text("Source:"),
                pick_list(source_names, Some(self.source.label().to_string()), Message::SourceSelected),
            ]
            .spacing(8),
            button(if self.running { "Stop streaming" } else { "Start streaming" })
                .on_press(Message::Toggle)
                .padding(10),
        ]
        .spacing(14)
        .padding(24)
        .width(Length::Fill);

        if self.running {
            col = col.push(text(format!("Join URL: {}", self.join_url)).size(18));
            col = col.push(
                button("Copy join URL").on_press(Message::CopyUrl).padding(8),
            );
            col = col.push(text("Viewers: open the URL in any browser on this network (add ?pin=NNNN if a PIN is set)."));
            if let Some(snap) = &self.stats {
                for line in stats_summary(snap) {
                    col = col.push(text(line));
                }
            } else {
                col = col.push(text("Starting pipeline…"));
            }
        } else {
            col = col.push(text("Idle. Pick a preset and source, then Start streaming."));
        }

        if let Some(note) = &self.note {
            col = col.push(text(note.to_string()));
        }
        if let Some(err) = &self.error {
            col = col.push(text(format!("Error: {err}")));
        }
        col.into()
    }

    pub fn subscription(&self) -> Subscription<Message> {
        if self.running {
            Subscription::run_with(self.stream_cfg(), worker)
        } else {
            Subscription::none()
        }
    }
}

/// One-line-per-statistic rendering (pure; unit-tested).
pub fn stats_summary(s: &StatsSnapshot) -> Vec<String> {
    vec![
        format!("State: {}", if s.running { "LIVE" } else { "idle" }),
        format!("Viewers: {} ({} via WebRTC)", s.viewers, s.webrtc_viewers),
        format!(
            "{}x{} @ {:.1} fps (target {} fps)",
            s.width, s.height, s.fps, s.target_fps
        ),
        format!("Bitrate: ~{} kbps", s.bitrate_kbps),
        format!(
            "Encode: {:.1} ms/frame, frame age: {:.1} ms (capture->publish)",
            s.encode_ms, s.frame_age_ms
        ),
        format!(
            "Frames: {} captured, {} encoded, {} dropped",
            s.frames_captured, s.frames_encoded, s.frames_dropped
        ),
        format!("Uptime: {} s", s.uptime_secs),
    ]
}

/// The streaming worker: pipeline thread + Axum server + stats ticker.
/// Lives as long as the subscription does.
fn worker(cfg: &StreamCfg) -> impl iced::futures::Stream<Item = Message> {
    let cfg = cfg.clone();
    iced::stream::channel(64, async move |mut output| {
        let preset: Preset = match Preset::by_name(&cfg.preset) {
            Some(p) => *p,
            None => {
                let _ = output
                    .send(Message::Failed(format!("unknown preset '{}'", cfg.preset)))
                    .await;
                return;
            }
        };
        let stats = Arc::new(Stats::new());
        let ip = streamcast::net::detect_lan_ip();
        let mut url = streamcast::net::join_url(ip, cfg.port);
        if let Some(pin) = &cfg.pin {
            url = format!("{url}/?pin={pin}");
        }
        let state = AppState::new(Arc::clone(&stats), preset, cfg.pin.clone(), url.clone());
        #[cfg(feature = "webrtc")]
        let state = state.with_webrtc(
            streamcast::webrtc_hub::WebrtcHub::new(
                tokio::runtime::Handle::current(),
                Arc::clone(&stats),
            )
            .map_err(|e| tracing::warn!("webrtc disabled: {e}"))
            .ok(),
        );
        let pipeline = spawn_pipeline(state.clone(), preset, cfg.source);
        if let Some(note) = &pipeline.fallback_note {
            let _ = output.send(Message::Note(note.clone())).await;
        }

        let listener = match tokio::net::TcpListener::bind((cfg.bind.as_str(), cfg.port)).await {
            Ok(l) => l,
            Err(e) => {
                let _ = output
                    .send(Message::Failed(format!(
                        "cannot bind {}:{} — {e} (port already in use?)",
                        cfg.bind, cfg.port
                    )))
                    .await;
                return;
            }
        };
        let _ = output.send(Message::Serving(url)).await;

        let mut ticker_out = output.clone();
        let ticker_stats = Arc::clone(&stats);
        let ticker = tokio::spawn(async move {
            let mut iv = tokio::time::interval(Duration::from_millis(500));
            iv.tick().await; // immediate first tick is useless; wait one interval
            loop {
                iv.tick().await;
                if ticker_out
                    .send(Message::Stats(ticker_stats.snapshot()))
                    .await
                    .is_err()
                {
                    break;
                }
            }
        });

        let _ = axum::serve(listener, build_router(state)).await;
        ticker.abort();
        // `pipeline` drops here (or when the subscription future is
        // cancelled), joining the capture thread.
        drop(pipeline);
    })
}

pub fn run(settings: Settings) -> anyhow::Result<()> {
    iced::application(
        move || (App::new(settings.clone()), Task::none()),
        App::update,
        App::view,
    )
    .title("streamcast")
    .theme(Theme::Dark)
    .window_size((820.0, 560.0))
    .subscription(App::subscription)
    .run()
    .map_err(|e| anyhow::anyhow!("iced runtime error: {e}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_settings() -> Settings {
        Settings::default()
    }

    fn snap() -> StatsSnapshot {
        StatsSnapshot {
            running: true,
            viewers: 3,
            webrtc_viewers: 2,
            width: 1280,
            height: 720,
            target_fps: 30,
            fps: 29.8,
            bitrate_kbps: 2400,
            frames_captured: 900,
            frames_encoded: 880,
            frames_dropped: 20,
            uptime_secs: 31,
            encode_ms: 12.0,
            frame_age_ms: 45.0,
        }
    }

    #[test]
    fn new_app_starts_idle_with_settings_preset() {
        let app = App::new(test_settings());
        assert!(!app.running);
        assert_eq!(app.preset, "720p30");
        assert_eq!(app.source, SourceKind::Synthetic);
        assert_eq!(app.run_id, 0);
    }

    #[test]
    fn toggle_starts_then_stops_and_bumps_run_id() {
        let mut app = App::new(test_settings());
        let _ = app.update(Message::Toggle);
        assert!(app.running);
        assert_eq!(app.run_id, 1);
        assert!(app.join_url.starts_with("http://"), "{}", app.join_url);
        let _ = app.update(Message::Toggle);
        assert!(!app.running);
        let _ = app.update(Message::Toggle);
        assert_eq!(app.run_id, 2, "each start must be a fresh subscription");
    }

    #[test]
    fn preset_and_source_locked_while_running() {
        let mut app = App::new(test_settings());
        let _ = app.update(Message::PresetSelected("1080p60".into()));
        assert_eq!(app.preset, "1080p60");
        let _ = app.update(Message::Toggle);
        let _ = app.update(Message::PresetSelected("720p30".into()));
        assert_eq!(app.preset, "1080p60", "preset must not change mid-stream");
        let _ = app.update(Message::SourceSelected("screen".into()));
        assert_eq!(app.source, SourceKind::Synthetic);
    }

    #[test]
    fn failed_message_stops_app_and_records_error() {
        let mut app = App::new(test_settings());
        let _ = app.update(Message::Toggle);
        assert!(app.running);
        let _ = app.update(Message::Failed("port in use".into()));
        assert!(!app.running);
        assert_eq!(app.error.as_deref(), Some("port in use"));
    }

    #[test]
    fn stats_summary_includes_key_figures() {
        let lines = stats_summary(&snap());
        let joined = lines.join("\n");
        assert!(joined.contains("LIVE"), "{joined}");
        assert!(joined.contains("Viewers: 3"), "{joined}");
        assert!(joined.contains("1280x720"), "{joined}");
        assert!(joined.contains("880 encoded"), "{joined}");
    }
}
