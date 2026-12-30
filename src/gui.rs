//! egui desktop shell (Phase 3C): share this screen and watch LAN
//! streams in a chat-app-style layout — a nearby-streams list in the
//! sidebar and a single viewer in the main area.
//!
//! Publishing reuses the pipeline wiring from the old Iced host
//! (`spawn_pipeline` + Axum viewer server on a tokio runtime owned
//! by the app). Remote viewing goes through `StreamcastCore`:
//! mDNS discovery lists publishers; the watched stream gets a
//! multicast receiver session plus a decode worker thread pair
//! (ffmpeg subprocess: Annex-B in on stdin, fixed-size
//! 640x360 rgb24 frames out on stdout — separate writer/reader
//! threads so a full pipe can never deadlock the viewer).

use eframe::egui::{self, ColorImage, TextureHandle};
use std::io::{Read, Write};
use std::net::Ipv4Addr;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};
use streamcast::config::{
    AudioMode, EncoderKind, Preset, Settings, SourceKind, PRESETS, SETTINGS_PATH,
};
use streamcast::core_api::StreamcastCore;
use streamcast::discovery::{self, DiscoveredStream};
use streamcast::receiver::ReceivedUnit;
use streamcast::runtime::{spawn_pipeline, PipelineHandle, PipelineOpts};
use streamcast::server::{build_router, AppState};
use streamcast::stats::{Stats, StatsSnapshot};

/// Normalized viewer frame size (ffmpeg scale+pad target).
const TILE_W: usize = 640;
const TILE_H: usize = 360;
const FRAME_BYTES: usize = TILE_W * TILE_H * 3;
const FFMPEG_VF: &str =
    "scale=640:360:force_original_aspect_ratio=decrease,pad=640:360:(ow-iw)/2:(oh-ih)/2";

// ---------------------------------------------------------------------------
// Design tokens (mirror ui-mockups: dark, one accent, red LIVE)
// ---------------------------------------------------------------------------

const LICENSE_TEXT: &str = include_str!("../LICENSE");
const THIRD_PARTY_TEXT: &str = include_str!("../THIRD_PARTY_LICENSES");

const BG: egui::Color32 = egui::Color32::from_rgb(0x0E, 0x11, 0x16);
const PANEL: egui::Color32 = egui::Color32::from_rgb(0x17, 0x1C, 0x23);
const RAISED: egui::Color32 = egui::Color32::from_rgb(0x1E, 0x24, 0x2D);
const RAISED_HOVER: egui::Color32 = egui::Color32::from_rgb(0x26, 0x2F, 0x3B);
const RAISED_ACTIVE: egui::Color32 = egui::Color32::from_rgb(0x2D, 0x38, 0x46);
const LINE: egui::Color32 = egui::Color32::from_rgb(0x2A, 0x31, 0x3C);
const TEXT: egui::Color32 = egui::Color32::from_rgb(0xE8, 0xED, 0xF4);
const MUTED: egui::Color32 = egui::Color32::from_rgb(0x8B, 0x95, 0xA5);
const ACCENT: egui::Color32 = egui::Color32::from_rgb(0x3D, 0x7B, 0xFD);
const ACCENT_SOFT: egui::Color32 = egui::Color32::from_rgb(0x1E, 0x2C, 0x4D);
const LIVE: egui::Color32 = egui::Color32::from_rgb(0xFF, 0x4D, 0x57);
const LIVE_SOFT: egui::Color32 = egui::Color32::from_rgb(0x3A, 0x1B, 0x20);
const WHITE: egui::Color32 = egui::Color32::from_rgb(0xFF, 0xFF, 0xFF);
const VIDEO_BG: egui::Color32 = egui::Color32::from_rgb(0x08, 0x0A, 0x0E);
const AVATAR_COLORS: [egui::Color32; 6] = [
    egui::Color32::from_rgb(0x4C, 0x6F, 0xFF),
    egui::Color32::from_rgb(0xA6, 0x6B, 0xFF),
    egui::Color32::from_rgb(0x14, 0xB8, 0xA6),
    egui::Color32::from_rgb(0xF5, 0x9E, 0x0B),
    egui::Color32::from_rgb(0xE8, 0x5D, 0x8A),
    egui::Color32::from_rgb(0x3D, 0xBF, 0xFF),
];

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
        format!(
            "Encoder: {}{}",
            if s.encoder_label.is_empty() {
                "(starting…)"
            } else {
                &s.encoder_label
            },
            if s.audio_enabled {
                format!(
                    " · Audio: {} packets ({} KB)",
                    s.audio_packets,
                    s.audio_bytes / 1024
                )
            } else {
                " · Audio: off".to_string()
            }
        ),
        format!("Uptime: {} s", s.uptime_secs),
    ]
}

// ---------------------------------------------------------------------------
// Per-stream decode worker (ffmpeg subprocess, 2 threads: writer + reader)
// ---------------------------------------------------------------------------

#[derive(Default)]
struct TileCounters {
    au: AtomicU64,
    opus: AtomicU64,
    /// Decoded rgb24 frames read from ffmpeg stdout.
    decoded: AtomicU64,
}

struct TileWorker {
    id: String,
    core: Arc<StreamcastCore>,
    stop: Arc<AtomicBool>,
    child: Arc<Mutex<Child>>,
    counters: Arc<TileCounters>,
    frame_rx: mpsc::Receiver<Vec<u8>>,
    writer: Option<std::thread::JoinHandle<()>>,
    reader: Option<std::thread::JoinHandle<()>>,
    started: Instant,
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

impl TileWorker {
    fn spawn(
        core: Arc<StreamcastCore>,
        id: &str,
        group: Ipv4Addr,
        port: u16,
    ) -> Result<Self, String> {
        core.start_receive_for(id, group, port, StreamcastCore::lan_ip())?;
        let mut cmd = Command::new("ffmpeg");
        cmd.args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-fflags",
            "nobuffer",
            "-flags",
            "low_delay",
            "-f",
            "h264",
            "-i",
            "pipe:0",
            "-an",
            "-vf",
            FFMPEG_VF,
            "-f",
            "rawvideo",
            "-pix_fmt",
            "rgb24",
            "pipe:1",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
        hide_console(&mut cmd);
        let mut child = cmd.spawn().map_err(|e| {
            core.stop_receive_for(id);
            format!("could not start ffmpeg ({e}) — is ffmpeg installed?")
        })?;
        let mut stdin = child.stdin.take().expect("ffmpeg stdin");
        let mut stdout = child.stdout.take().expect("ffmpeg stdout");
        let child = Arc::new(Mutex::new(child));
        let stop = Arc::new(AtomicBool::new(false));
        let counters = Arc::new(TileCounters::default());
        let (frame_tx, frame_rx) = mpsc::sync_channel::<Vec<u8>>(2);

        let writer = {
            let core = Arc::clone(&core);
            let stop = Arc::clone(&stop);
            let counters = Arc::clone(&counters);
            let id = id.to_string();
            std::thread::Builder::new()
                .name(format!("view-writer-{id}"))
                .spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        match core.poll_unit_for(&id) {
                            Some(ReceivedUnit::VideoAu { annexb, .. }) => {
                                counters.au.fetch_add(1, Ordering::Relaxed);
                                if stdin.write_all(&annexb).is_err() {
                                    break;
                                }
                            }
                            Some(ReceivedUnit::AudioOpus { .. }) => {
                                counters.opus.fetch_add(1, Ordering::Relaxed);
                            }
                            None => std::thread::sleep(Duration::from_millis(4)),
                        }
                    }
                })
                .ok()
        };
        let reader = {
            let stop = Arc::clone(&stop);
            let counters = Arc::clone(&counters);
            std::thread::Builder::new()
                .name(format!("view-reader-{id}"))
                .spawn(move || {
                    let mut buf = vec![0u8; FRAME_BYTES];
                    while !stop.load(Ordering::Relaxed) {
                        match stdout.read_exact(&mut buf) {
                            Ok(()) => {
                                counters.decoded.fetch_add(1, Ordering::Relaxed);
                                // Drop newest on a full queue: the UI
                                // only ever needs the latest frame.
                                let _ = frame_tx.try_send(buf.clone());
                            }
                            Err(_) => break,
                        }
                    }
                })
                .ok()
        };
        Ok(Self {
            id: id.to_string(),
            core,
            stop,
            child,
            counters,
            frame_rx,
            writer,
            reader,
            started: Instant::now(),
        })
    }

    fn stop(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Ok(mut child) = self.child.lock() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(w) = self.writer.take() {
            let _ = w.join();
        }
        if let Some(r) = self.reader.take() {
            let _ = r.join();
        }
        // Watch-session totals for the log (decode attribution:
        // this process's receiver/GUI share vs the ffmpeg child's
        // 640x360 decode — the child is a separate process).
        let decoded = self.counters.decoded.load(Ordering::Relaxed);
        let secs = self.started.elapsed().as_secs_f64();
        tracing::debug!(
            "watch {} stopped: au={} opus={} decoded={} {}x{} avg_fps={:.1} dur={:.1}s",
            self.id,
            self.counters.au.load(Ordering::Relaxed),
            self.counters.opus.load(Ordering::Relaxed),
            decoded,
            TILE_W,
            TILE_H,
            if secs > 0.0 {
                decoded as f64 / secs
            } else {
                0.0
            },
            secs,
        );
        self.core.stop_receive_for(&self.id);
    }
}

struct Tile {
    id: String,
    name: String,
    group: Ipv4Addr,
    port: u16,
    is_self: bool,
    worker: Option<TileWorker>,
    texture: Option<TextureHandle>,
    fps: f32,
    prev_au: u64,
    last_fps_at: Instant,
    /// Last time a decoded frame landed in `texture` (silence
    /// detection: a publisher that dies without a goodbye leaves
    /// the viewer frozen on its last frame until discovery expiry).
    last_frame_at: Option<Instant>,
    error: Option<String>,
}

impl Tile {
    fn new(s: &DiscoveredStream, is_self: bool) -> Self {
        Self {
            id: s.instance_id.clone(),
            name: s.name.clone(),
            group: s.multicast_ip,
            port: s.multicast_port,
            is_self,
            worker: None,
            texture: None,
            fps: 0.0,
            prev_au: 0,
            last_fps_at: Instant::now(),
            last_frame_at: None,
            error: None,
        }
    }

    fn stop_worker(&mut self) {
        if let Some(w) = self.worker.take() {
            w.stop();
        }
    }
}

// ---------------------------------------------------------------------------
// Small styled widgets (chat-app vocabulary on top of the egui defaults)
// ---------------------------------------------------------------------------

fn apply_theme(ctx: &egui::Context) {
    // Pin the dark theme: egui defaults to following the OS, and
    // `set_style` below only writes the *active* theme slot. On a
    // light-mode desktop our hardcoded dark panels would keep the
    // default light style's black text (black-on-black). Forcing
    // Dark makes the custom style apply regardless of OS theme.
    ctx.set_theme(egui::ThemePreference::Dark);
    let mut style = (*ctx.style()).clone();
    let mut v = egui::Visuals::dark();
    v.panel_fill = BG;
    v.window_fill = PANEL;
    v.faint_bg_color = RAISED;
    v.extreme_bg_color = VIDEO_BG;
    v.override_text_color = Some(TEXT);
    v.hyperlink_color = ACCENT;
    v.selection.bg_fill = ACCENT;
    v.selection.stroke = egui::Stroke::new(1.0_f32, WHITE);
    v.window_corner_radius = egui::CornerRadius::same(12);
    v.menu_corner_radius = egui::CornerRadius::same(10);
    v.widgets.noninteractive.bg_fill = PANEL;
    v.widgets.noninteractive.weak_bg_fill = PANEL;
    v.widgets.noninteractive.bg_stroke = egui::Stroke::new(1.0_f32, LINE);
    v.widgets.noninteractive.fg_stroke = egui::Stroke::new(1.0_f32, MUTED);
    v.widgets.noninteractive.corner_radius = egui::CornerRadius::same(8);
    v.widgets.inactive.bg_fill = RAISED;
    v.widgets.inactive.weak_bg_fill = RAISED;
    v.widgets.inactive.bg_stroke = egui::Stroke::new(1.0_f32, LINE);
    v.widgets.inactive.fg_stroke = egui::Stroke::new(1.0_f32, TEXT);
    v.widgets.inactive.corner_radius = egui::CornerRadius::same(8);
    v.widgets.hovered.bg_fill = RAISED_HOVER;
    v.widgets.hovered.weak_bg_fill = RAISED_HOVER;
    v.widgets.hovered.bg_stroke = egui::Stroke::new(1.0_f32, LINE);
    v.widgets.hovered.fg_stroke = egui::Stroke::new(1.0_f32, TEXT);
    v.widgets.hovered.corner_radius = egui::CornerRadius::same(8);
    v.widgets.active.bg_fill = RAISED_ACTIVE;
    v.widgets.active.weak_bg_fill = RAISED_ACTIVE;
    v.widgets.active.bg_stroke = egui::Stroke::new(1.0_f32, ACCENT);
    v.widgets.active.fg_stroke = egui::Stroke::new(1.0_f32, WHITE);
    v.widgets.active.corner_radius = egui::CornerRadius::same(8);
    v.widgets.open.bg_fill = RAISED;
    v.widgets.open.weak_bg_fill = RAISED;
    v.widgets.open.bg_stroke = egui::Stroke::new(1.0_f32, LINE);
    v.widgets.open.fg_stroke = egui::Stroke::new(1.0_f32, TEXT);
    v.widgets.open.corner_radius = egui::CornerRadius::same(8);
    style.visuals = v;
    style.spacing.item_spacing = egui::vec2(8.0, 8.0);
    style.spacing.button_padding = egui::vec2(10.0, 5.0);
    style.spacing.interact_size.y = 26.0;
    style.text_styles.insert(
        egui::TextStyle::Heading,
        egui::FontId::new(18.0, egui::FontFamily::Proportional),
    );
    style.text_styles.insert(
        egui::TextStyle::Body,
        egui::FontId::new(13.5, egui::FontFamily::Proportional),
    );
    style.text_styles.insert(
        egui::TextStyle::Button,
        egui::FontId::new(13.0, egui::FontFamily::Proportional),
    );
    style.text_styles.insert(
        egui::TextStyle::Small,
        egui::FontId::new(11.5, egui::FontFamily::Proportional),
    );
    ctx.set_style(style);
}

fn avatar_color(id: &str) -> egui::Color32 {
    let h = id
        .bytes()
        .fold(0u32, |a, b| a.wrapping_mul(31).wrapping_add(b as u32));
    AVATAR_COLORS[(h as usize) % AVATAR_COLORS.len()]
}

fn initial(name: &str) -> String {
    name.chars()
        .next()
        .map(|c| c.to_uppercase().to_string())
        .unwrap_or_else(|| "?".to_string())
}

fn avatar(ui: &mut egui::Ui, letter: &str, color: egui::Color32, size: f32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::hover());
    let radius = egui::CornerRadius::same((size * 0.28) as u8);
    ui.painter().rect_filled(rect, radius, color);
    ui.painter().text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        letter,
        egui::FontId::proportional(size * 0.42),
        WHITE,
    );
}

fn live_text(ui: &mut egui::Ui) {
    ui.label(egui::RichText::new("● LIVE").color(LIVE).strong().small());
}

fn chip(ui: &mut egui::Ui, text: &str, fg: egui::Color32, bg: egui::Color32) {
    egui::Frame::NONE
        .fill(bg)
        .corner_radius(egui::CornerRadius::same(6))
        .inner_margin(egui::Margin::symmetric(6, 2))
        .show(ui, |ui| {
            ui.label(egui::RichText::new(text).color(fg).small().strong());
        });
}

fn field_label(ui: &mut egui::Ui, text: &str) {
    ui.add_space(2.0);
    ui.label(egui::RichText::new(text).color(MUTED).small());
}

fn field_row(ui: &mut egui::Ui, key: &str, value: &str) {
    ui.horizontal(|ui| {
        ui.label(egui::RichText::new(key).color(MUTED).small());
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.label(egui::RichText::new(value).small());
        });
    });
}

/// Full-width filled action button (the app's primary/danger pills).
fn action_button(
    ui: &mut egui::Ui,
    label: &str,
    fill: egui::Color32,
    fg: egui::Color32,
    width: f32,
) -> egui::Response {
    ui.add(
        egui::Button::new(egui::RichText::new(label).color(fg).strong())
            .fill(fill)
            .corner_radius(egui::CornerRadius::same(9))
            .min_size(egui::vec2(width, 34.0)),
    )
}

fn combo(ui: &mut egui::Ui, salt: &str, selected: &str) -> egui::ComboBox {
    egui::ComboBox::from_id_salt(salt)
        .width(ui.available_width())
        .selected_text(selected.to_string())
}

/// One nearby-stream row. Returns true when the row was clicked.
fn stream_row(ui: &mut egui::Ui, tile: &Tile, selected: bool) -> bool {
    let watching = tile.worker.is_some();
    let fill = if selected {
        RAISED
    } else {
        egui::Color32::TRANSPARENT
    };
    let stroke = if selected {
        egui::Stroke::new(1.0_f32, LINE)
    } else {
        egui::Stroke::NONE
    };
    let resp = egui::Frame::NONE
        .fill(fill)
        .stroke(stroke)
        .corner_radius(egui::CornerRadius::same(10))
        .inner_margin(egui::Margin::symmetric(8, 7))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                avatar(ui, &initial(&tile.name), avatar_color(&tile.id), 34.0);
                let right_w = if watching { 62.0 } else { 18.0 };
                ui.vertical(|ui| {
                    ui.set_width((ui.available_width() - right_w).max(40.0));
                    ui.add(
                        egui::Label::new(egui::RichText::new(&tile.name).strong().size(13.0))
                            .truncate(),
                    );
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(format!("{}:{}", tile.group, tile.port))
                                .color(MUTED)
                                .small(),
                        )
                        .truncate(),
                    );
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if watching {
                        live_text(ui);
                    } else if tile.is_self {
                        chip(ui, "You", ACCENT, ACCENT_SOFT);
                    } else {
                        ui.label(egui::RichText::new("›").color(MUTED).size(16.0));
                    }
                });
            });
        })
        .response;
    resp.interact(egui::Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .clicked()
}

// ---------------------------------------------------------------------------
// App
// ---------------------------------------------------------------------------

pub struct App {
    // Immutable session settings (from CLI / config file).
    bind: String,
    port: u16,
    pin: Option<String>,
    // Publish controls (locked while running).
    preset: String,
    source: SourceKind,
    audio: AudioMode,
    encoder: EncoderKind,
    show_cursor: bool,
    // Publishing state.
    runtime: tokio::runtime::Runtime,
    running: bool,
    pipeline: Option<PipelineHandle>,
    server_task: Option<tokio::task::JoinHandle<()>>,
    server_rx: Option<mpsc::Receiver<Result<String, String>>>,
    stats: Option<Arc<Stats>>,
    /// Our publishing hub (kept for its multicast config, used to
    /// synthesize the "You" entry — same-process mDNS browse does
    /// not deliver our own advertisement).
    #[cfg(all(feature = "webrtc", feature = "multicast"))]
    pub_hub: Option<Arc<streamcast::webrtc_hub::WebrtcHub>>,
    join_url: String,
    note: Option<String>,
    error: Option<String>,
    // LAN viewing state.
    core: Arc<StreamcastCore>,
    tiles: Vec<Tile>,
    /// The one stream open in the viewer (chat-style: a single
    /// conversation at a time).
    selected: Option<String>,
    /// Shown in the viewer placeholder after the watched stream
    /// disappears (discovery removal or stopped by the user).
    ended: Option<String>,
    own_name: String,
    lan_ip: String,
    /// About (license & credits) modal window visible.
    show_about: bool,
    /// GUI-thread cost accumulator for the periodic debug sample
    /// (update() wall time; separates egui/texture work from decode).
    ui_time_total: Duration,
    ui_updates: u64,
    ui_last_log: Instant,
}

impl App {
    fn new(settings: Settings, runtime: tokio::runtime::Runtime) -> Self {
        let core = Arc::new(StreamcastCore::new(false));
        if let Err(e) = core.start_discovery() {
            tracing::warn!("mDNS discovery failed to start: {e}");
        }
        let lan_ip = streamcast::net::detect_lan_ip().to_string();
        let own_name = core.advertised_name();
        Self {
            bind: settings.bind,
            port: settings.port,
            pin: settings.pin,
            preset: settings.preset,
            source: settings.source,
            audio: settings.audio,
            encoder: settings.encoder,
            show_cursor: settings.show_cursor,
            runtime,
            running: false,
            pipeline: None,
            server_task: None,
            server_rx: None,
            stats: None,
            #[cfg(all(feature = "webrtc", feature = "multicast"))]
            pub_hub: None,
            join_url: String::new(),
            note: None,
            error: None,
            selected: None,
            ended: None,
            core,
            tiles: Vec::new(),
            own_name,
            lan_ip,
            show_about: false,
            ui_time_total: Duration::ZERO,
            ui_updates: 0,
            ui_last_log: Instant::now(),
        }
    }

    fn start_streaming(&mut self) {
        let settings = Settings {
            port: self.port,
            bind: self.bind.clone(),
            preset: self.preset.clone(),
            source: self.source,
            pin: self.pin.clone(),
            audio: self.audio,
            encoder: self.encoder,
            show_cursor: self.show_cursor,
        };
        if let Err(e) = settings.save(SETTINGS_PATH) {
            tracing::warn!("could not save settings: {e}");
        }
        let preset = match Preset::by_name(&self.preset) {
            Some(p) => *p,
            None => {
                self.error = Some(format!("unknown preset '{}'", self.preset));
                return;
            }
        };
        self.error = None;
        self.note = None;
        let stats = Arc::new(Stats::new());
        let ip = streamcast::net::detect_lan_ip();
        let mut url = streamcast::net::join_url(ip, self.port);
        if let Some(pin) = &self.pin {
            url = format!("{url}/?pin={pin}");
        }
        let state = AppState::new(Arc::clone(&stats), preset, self.pin.clone(), url.clone());
        #[cfg(feature = "webrtc")]
        let state = {
            let hub = streamcast::webrtc_hub::WebrtcHub::new(
                self.runtime.handle().clone(),
                Arc::clone(&stats),
                self.audio.enabled(),
            )
            .map_err(|e| tracing::warn!("webrtc disabled: {e}"))
            .ok();
            #[cfg(all(feature = "webrtc", feature = "multicast"))]
            {
                self.pub_hub = hub.clone();
            }
            state.with_webrtc(hub)
        };
        let pipeline = spawn_pipeline(
            state.clone(),
            preset,
            self.source,
            PipelineOpts {
                show_cursor: self.show_cursor,
                audio: self.audio,
                encoder: self.encoder,
            },
        );
        if let Some(note) = &pipeline.fallback_note {
            self.note = Some(note.clone());
        }
        self.pipeline = Some(pipeline);
        self.stats = Some(stats);
        self.join_url = url.clone();
        self.running = true;

        let (tx, rx) = mpsc::channel::<Result<String, String>>();
        self.server_rx = Some(rx);
        let bind = self.bind.clone();
        let port = self.port;
        self.server_task = Some(self.runtime.spawn(async move {
            match tokio::net::TcpListener::bind((bind.as_str(), port)).await {
                Ok(listener) => {
                    let _ = tx.send(Ok(url));
                    let _ = axum::serve(listener, build_router(state)).await;
                }
                Err(e) => {
                    let _ = tx.send(Err(format!(
                        "cannot bind {bind}:{port} — {e} (port already in use?)"
                    )));
                }
            }
        }));
    }

    fn stop_streaming(&mut self) {
        self.running = false;
        #[cfg(all(feature = "webrtc", feature = "multicast"))]
        {
            self.pub_hub = None;
        }
        if let Some(t) = self.server_task.take() {
            t.abort();
        }
        self.server_rx = None;
        self.pipeline = None; // drop: stop flag set, capture thread exits
        self.stats = None;
    }

    fn poll_server(&mut self) {
        let mut failed: Option<String> = None;
        let mut done = false;
        if let Some(rx) = &self.server_rx {
            match rx.try_recv() {
                Ok(Ok(_url)) => done = true,
                Ok(Err(e)) => {
                    failed = Some(e);
                    done = true;
                }
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => done = true,
            }
        }
        if done {
            self.server_rx = None;
        }
        if let Some(e) = failed {
            self.error = Some(e);
            self.stop_streaming();
        }
    }

    fn poll_discovery(&mut self) {
        let (found, removed) = self.core.poll_discovery();
        for s in &found {
            let is_self = discovery::is_self(s);
            if let Some(tile) = self.tiles.iter_mut().find(|t| t.id == s.instance_id) {
                tile.name = s.name.clone();
                tile.group = s.multicast_ip;
                tile.port = s.multicast_port;
                tile.is_self = is_self;
            } else {
                self.tiles.push(Tile::new(s, is_self));
            }
        }
        if !removed.is_empty() {
            for tile in &mut self.tiles {
                if removed.iter().any(|id| id == &tile.id) {
                    tile.stop_worker();
                }
            }
            self.tiles.retain(|t| !removed.iter().any(|id| id == &t.id));
            // The open viewer lost its stream: back to the empty
            // state with a short "stream ended" note.
            if let Some(sel) = &self.selected {
                if removed.iter().any(|id| id == sel) {
                    self.selected = None;
                    self.ended = Some("Stream ended".to_string());
                }
            }
        }
    }

    /// Keep a "You" entry for our own publication in sync with the
    /// hub's multicast config (synthesized, since same-process
    /// mDNS browse does not deliver our own advertisement), and
    /// drop it when publishing stops.
    fn sync_self_tile(&mut self) {
        #[cfg(all(feature = "webrtc", feature = "multicast"))]
        {
            let self_id = self.core.instance_id().to_string();
            let cfg = if self.running {
                self.pub_hub.as_ref().and_then(|h| h.multicast_cfg())
            } else {
                None
            };
            match cfg {
                Some(cfg) => {
                    if let Some(tile) = self.tiles.iter_mut().find(|t| t.id == self_id) {
                        tile.group = cfg.group;
                        tile.port = cfg.port;
                        tile.is_self = true;
                    } else {
                        self.tiles.insert(
                            0,
                            Tile {
                                id: self_id,
                                name: self.own_name.clone(),
                                group: cfg.group,
                                port: cfg.port,
                                is_self: true,
                                worker: None,
                                texture: None,
                                fps: 0.0,
                                prev_au: 0,
                                last_fps_at: Instant::now(),
                                last_frame_at: None,
                                error: None,
                            },
                        );
                    }
                }
                None => {
                    if let Some(pos) = self.tiles.iter().position(|t| t.id == self_id) {
                        self.tiles[pos].stop_worker();
                        self.tiles.remove(pos);
                        if self.selected.as_deref() == Some(self_id.as_str()) {
                            self.selected = None;
                            self.ended = Some("Your stream stopped".to_string());
                        }
                    }
                }
            }
        }
    }

    /// Open a stream in the viewer (stopping whatever was watched
    /// before) and start decoding it.
    fn select_and_watch(&mut self, idx: usize) {
        let id = self.tiles[idx].id.clone();
        if self.selected.as_deref() != Some(id.as_str()) {
            for (i, t) in self.tiles.iter_mut().enumerate() {
                if i != idx {
                    t.stop_worker();
                    t.texture = None;
                }
            }
            self.selected = Some(id);
            self.ended = None;
        }
        if self.tiles[idx].worker.is_none() {
            self.watch(idx);
        }
    }

    fn watch(&mut self, idx: usize) {
        let (id, group, port) = {
            let t = &self.tiles[idx];
            (t.id.clone(), t.group, t.port)
        };
        match TileWorker::spawn(Arc::clone(&self.core), &id, group, port) {
            Ok(w) => {
                self.tiles[idx].worker = Some(w);
                self.tiles[idx].error = None;
                self.tiles[idx].prev_au = 0;
                self.tiles[idx].last_fps_at = Instant::now();
                self.tiles[idx].last_frame_at = None;
            }
            Err(e) => {
                self.tiles[idx].error = Some(e);
            }
        }
    }

    fn stop_watching(&mut self) {
        if let Some(idx) = self
            .selected
            .as_ref()
            .and_then(|id| self.tiles.iter().position(|t| &t.id == id))
        {
            self.tiles[idx].stop_worker();
            self.tiles[idx].texture = None;
            self.tiles[idx].fps = 0.0;
        }
        self.ended = Some("Stopped watching".to_string());
    }

    fn drain_tile_frames(&mut self, ctx: &egui::Context) {
        for tile in &mut self.tiles {
            let Some(worker) = &tile.worker else { continue };
            let mut latest: Option<Vec<u8>> = None;
            while let Ok(frame) = worker.frame_rx.try_recv() {
                latest = Some(frame);
            }
            if let Some(frame) = latest {
                tile.last_frame_at = Some(Instant::now());
                let image = ColorImage::from_rgb([TILE_W, TILE_H], &frame);
                match &mut tile.texture {
                    Some(tex) => tex.set(image, egui::TextureOptions::default()),
                    None => {
                        tile.texture = Some(ctx.load_texture(
                            format!("viewer-{}", tile.id),
                            image,
                            egui::TextureOptions::default(),
                        ));
                    }
                }
            }
            // fps from the worker's AU counter (1 s-ish windows).
            let au = worker.counters.au.load(Ordering::Relaxed);
            let now = Instant::now();
            let dt = now.duration_since(tile.last_fps_at).as_secs_f32();
            if dt >= 0.5 {
                tile.fps = (au.saturating_sub(tile.prev_au)) as f32 / dt;
                tile.prev_au = au;
                tile.last_fps_at = now;
            }
            // Silent publisher (crashed without a goodbye, or a
            // stalled feed): drop the frozen last frame back to
            // the "Waiting for video…" placeholder instead of
            // showing a misleading still. 5 s tolerates sparse
            // damage-driven publishers between screen changes.
            if tile.texture.is_some()
                && tile
                    .last_frame_at
                    .is_none_or(|t| t.elapsed() > Duration::from_secs(5))
            {
                tile.texture = None;
                tile.fps = 0.0;
            }
        }
    }

    // ---------- UI sections ----------

    fn brand_bar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            egui::Frame::NONE
                .fill(ACCENT)
                .corner_radius(egui::CornerRadius::same(7))
                .inner_margin(egui::Margin::symmetric(7, 3))
                .show(ui, |ui| {
                    ui.label(egui::RichText::new("◉").color(WHITE).strong());
                });
            ui.label(egui::RichText::new("streamcast").strong().size(16.0));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if self.running {
                    chip(ui, "● LIVE", WHITE, LIVE);
                } else {
                    ui.label(egui::RichText::new("idle").color(MUTED).small());
                }
                ui.label(egui::RichText::new(&self.lan_ip).color(MUTED).small());
                if ui
                    .add(
                        egui::Button::new(egui::RichText::new("About").color(MUTED).small())
                            .frame(false),
                    )
                    .clicked()
                {
                    self.show_about = true;
                }
            });
        });
    }

    fn share_card(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        egui::Frame::NONE
            .fill(RAISED)
            .stroke(egui::Stroke::new(1.0_f32, LINE))
            .corner_radius(egui::CornerRadius::same(12))
            .inner_margin(egui::Margin::same(12))
            .show(ui, |ui| {
                let width = ui.available_width();
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("Share your screen").strong().size(14.0));
                    if self.running {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            live_text(ui);
                        });
                    }
                });
                ui.add_space(4.0);
                if self.running {
                    field_row(ui, "Preset", &self.preset);
                    field_row(ui, "Source", self.source.label());
                    field_row(ui, "Audio", self.audio.label());
                    field_row(ui, "Encoder", self.encoder.label());
                    field_row(
                        ui,
                        "Cursor",
                        if self.show_cursor { "shown" } else { "hidden" },
                    );
                    ui.add_space(4.0);
                    if !self.join_url.is_empty() {
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(&self.join_url)
                                        .monospace()
                                        .small()
                                        .color(MUTED),
                                )
                                .truncate(),
                            );
                            if ui.small_button("Copy").clicked() {
                                ctx.copy_text(self.join_url.clone());
                            }
                        });
                    }
                    if let Some(snap) = self.stats.as_ref().map(|s| s.snapshot()) {
                        egui::CollapsingHeader::new(egui::RichText::new("Stream stats").small())
                            .show(ui, |ui| {
                                for line in stats_summary(&snap) {
                                    ui.label(egui::RichText::new(line).small().color(MUTED));
                                }
                            });
                    } else {
                        ui.label(
                            egui::RichText::new("Starting pipeline…")
                                .small()
                                .color(MUTED),
                        );
                    }
                    ui.add_space(4.0);
                    if action_button(ui, "■  Stop sharing", LIVE_SOFT, LIVE, width).clicked() {
                        self.stop_streaming();
                    }
                } else {
                    field_label(ui, "Preset");
                    combo(ui, "preset", &self.preset).show_ui(ui, |ui| {
                        for p in PRESETS.iter() {
                            ui.selectable_value(&mut self.preset, p.name.to_string(), p.name);
                        }
                    });
                    field_label(ui, "Source");
                    combo(ui, "source", self.source.label()).show_ui(ui, |ui| {
                        ui.selectable_value(
                            &mut self.source,
                            SourceKind::Synthetic,
                            "synthetic (test pattern)",
                        );
                        ui.selectable_value(
                            &mut self.source,
                            SourceKind::Screen,
                            "screen (real display)",
                        );
                    });
                    field_label(ui, "Audio");
                    combo(ui, "audio", self.audio.label()).show_ui(ui, |ui| {
                        for label in AudioMode::all_labels() {
                            if let Ok(mode) = AudioMode::parse(label) {
                                ui.selectable_value(&mut self.audio, mode, label);
                            }
                        }
                    });
                    field_label(ui, "Encoder");
                    combo(ui, "encoder", self.encoder.label()).show_ui(ui, |ui| {
                        for label in EncoderKind::all_labels() {
                            if let Ok(kind) = EncoderKind::parse(label) {
                                ui.selectable_value(&mut self.encoder, kind, label);
                            }
                        }
                    });
                    ui.add_space(2.0);
                    ui.checkbox(
                        &mut self.show_cursor,
                        egui::RichText::new("Show mouse cursor").small(),
                    );
                    ui.add_space(4.0);
                    if action_button(ui, "▶  Go live", ACCENT, WHITE, width).clicked() {
                        self.start_streaming();
                    }
                    ui.label(
                        egui::RichText::new(
                            "Viewers can watch in a browser at the URL shown while live.",
                        )
                        .color(MUTED)
                        .small(),
                    );
                }
                if let Some(note) = &self.note {
                    ui.add_space(4.0);
                    ui.label(
                        egui::RichText::new(note.clone())
                            .color(egui::Color32::from_rgb(255, 200, 90))
                            .small(),
                    );
                }
                if let Some(err) = &self.error {
                    ui.add_space(4.0);
                    ui.label(egui::RichText::new(err.clone()).color(LIVE).small());
                }
            });
    }

    fn stream_list(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new("NEARBY STREAMS")
                    .color(MUTED)
                    .small()
                    .strong(),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                chip(ui, &self.tiles.len().to_string(), MUTED, RAISED);
            });
        });
        ui.add_space(2.0);
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                if self.tiles.is_empty() {
                    ui.add_space(10.0);
                    ui.label(egui::RichText::new("No streams found yet."));
                    ui.label(
                        egui::RichText::new(
                            "Start sharing above, or open streamcast on another device on this network.",
                        )
                        .color(MUTED)
                        .small(),
                    );
                    return;
                }
                let mut clicked: Option<usize> = None;
                for idx in 0..self.tiles.len() {
                    let selected = self.selected.as_deref() == Some(self.tiles[idx].id.as_str());
                    if stream_row(ui, &self.tiles[idx], selected) {
                        clicked = Some(idx);
                    }
                    ui.add_space(2.0);
                }
                if let Some(idx) = clicked {
                    self.select_and_watch(idx);
                }
            });
    }

    fn viewer(&mut self, ui: &mut egui::Ui) {
        let Some(idx) = self
            .selected
            .as_ref()
            .and_then(|id| self.tiles.iter().position(|t| &t.id == id))
        else {
            self.placeholder(ui);
            return;
        };
        let (name, id, group, port, is_self, watching, tex_id, fps, err, au, opus) = {
            let t = &self.tiles[idx];
            let (au, opus) = t
                .worker
                .as_ref()
                .map(|w| {
                    (
                        w.counters.au.load(Ordering::Relaxed),
                        w.counters.opus.load(Ordering::Relaxed),
                    )
                })
                .unwrap_or((0, 0));
            (
                t.name.clone(),
                t.id.clone(),
                t.group,
                t.port,
                t.is_self,
                t.worker.is_some(),
                t.texture.as_ref().map(|x| x.id()),
                t.fps,
                t.error.clone(),
                au,
                opus,
            )
        };

        let mut stop = false;
        let mut restart = false;
        ui.horizontal(|ui| {
            avatar(ui, &initial(&name), avatar_color(&id), 28.0);
            ui.label(egui::RichText::new(&name).strong().size(15.0));
            if is_self {
                chip(ui, "You", ACCENT, ACCENT_SOFT);
            }
            if watching {
                live_text(ui);
            }
            ui.label(
                egui::RichText::new(format!("{group}:{port}"))
                    .color(MUTED)
                    .small(),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if watching {
                    if ui.small_button("■  Stop").clicked() {
                        stop = true;
                    }
                } else if ui.small_button("▶  Watch").clicked() {
                    restart = true;
                }
            });
        });
        ui.add_space(6.0);

        let strip_h = 46.0;
        let video_h = (ui.available_height() - strip_h - 8.0).max(120.0);
        let (rect, _) = ui.allocate_exact_size(
            egui::vec2(ui.available_width(), video_h),
            egui::Sense::hover(),
        );
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, egui::CornerRadius::same(12), VIDEO_BG);
        match tex_id {
            Some(tex) => {
                let size = fit_16_9(rect.size());
                let img = egui::Rect::from_center_size(rect.center(), size);
                painter.image(
                    tex,
                    img,
                    egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                    WHITE,
                );
            }
            None if watching => {
                painter.text(
                    rect.center(),
                    egui::Align2::CENTER_CENTER,
                    "Waiting for video… (joins at the next keyframe)",
                    egui::FontId::proportional(14.0),
                    MUTED,
                );
            }
            None => {
                painter.text(
                    rect.center(),
                    egui::Align2::CENTER_CENTER,
                    "Not watching",
                    egui::FontId::proportional(14.0),
                    MUTED,
                );
            }
        }

        ui.add_space(6.0);
        ui.horizontal(|ui| {
            if watching {
                if action_button(ui, "■  Stop watching", LIVE_SOFT, LIVE, 150.0).clicked() {
                    stop = true;
                }
                ui.label(
                    egui::RichText::new(format!("{fps:.0} fps · {au} frames · {opus} audio"))
                        .small()
                        .color(MUTED),
                );
            } else {
                if action_button(ui, "▶  Watch", ACCENT, WHITE, 110.0).clicked() {
                    restart = true;
                }
                if let Some(err) = &err {
                    ui.label(egui::RichText::new(err.clone()).color(LIVE).small());
                }
            }
        });
        if stop {
            self.stop_watching();
        }
        if restart {
            self.watch(idx);
        }
    }

    fn placeholder(&self, ui: &mut egui::Ui) {
        let (rect, _) = ui.allocate_exact_size(ui.available_size(), egui::Sense::hover());
        let painter = ui.painter_at(rect);
        painter.text(
            rect.center() + egui::vec2(0.0, -34.0),
            egui::Align2::CENTER_CENTER,
            "▶",
            egui::FontId::proportional(42.0),
            MUTED,
        );
        let (title, color) = match &self.ended {
            Some(msg) => (msg.as_str(), LIVE),
            None => ("Select a stream to watch", TEXT),
        };
        painter.text(
            rect.center() + egui::vec2(0.0, 10.0),
            egui::Align2::CENTER_CENTER,
            title,
            egui::FontId::proportional(16.0),
            color,
        );
        painter.text(
            rect.center() + egui::vec2(0.0, 34.0),
            egui::Align2::CENTER_CENTER,
            "Nearby streamcast devices appear in the sidebar automatically.",
            egui::FontId::proportional(12.0),
            MUTED,
        );
    }
}

/// Fit a 16:9 rectangle inside `avail` (letterboxed).
fn fit_16_9(avail: egui::Vec2) -> egui::Vec2 {
    let w = avail.x.min(avail.y * 16.0 / 9.0);
    egui::vec2(w, w * 9.0 / 16.0)
}

impl Drop for App {
    fn drop(&mut self) {
        // Window close: give the pipeline thread a moment to finish
        // so its mDNS goodbye is flushed before the process exits.
        // (The Stop button path keeps the async detach: no UI freeze.)
        if let Some(p) = self.pipeline.take() {
            p.stop_and_wait(Duration::from_secs(2));
        }
        self.stop_streaming();
        for tile in &mut self.tiles {
            tile.stop_worker();
        }
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let upd_start = Instant::now();
        self.poll_server();
        self.poll_discovery();
        self.sync_self_tile();
        self.drain_tile_frames(ctx);
        // Repaint cadence: 16 ms only while watching (the video
        // tile needs frame-rate repaints; drain_tile_frames relies
        // on this loop). While merely publishing, stats/notes only
        // change a few times a second, so 250 ms is plenty — a
        // constant 16 ms request also keeps an occluded
        // (inactive-workspace) surface cycling through renders,
        // which correlates with compositor ping-timeout
        // "Application Not Responding" dialogs on workspace switch
        // under Hyprland/winit. Measured on Windows: the 60fps
        // repaint while streaming cost ~65% of a core (render +
        // present outside update()); minimizing the window — which
        // stops repaints entirely — dropped process CPU from
        // ~207% to ~142% of one core with identical pipeline work.
        // User input still repaints immediately (egui/winit), so
        // controls stay responsive at the slower cadence.
        let watching = self.tiles.iter().any(|t| t.worker.is_some());
        let delay_ms = if watching {
            16
        } else if self.running {
            250
        } else {
            500
        };
        ctx.request_repaint_after(Duration::from_millis(delay_ms));

        egui::TopBottomPanel::top("brand")
            .frame(
                egui::Frame::NONE
                    .fill(BG)
                    .inner_margin(egui::Margin::symmetric(16, 10)),
            )
            .show(ctx, |ui| {
                self.brand_bar(ui);
            });

        egui::SidePanel::left("sidebar")
            .resizable(false)
            .exact_width(320.0)
            .frame(
                egui::Frame::NONE
                    .fill(BG)
                    .inner_margin(egui::Margin::symmetric(14, 10)),
            )
            .show(ctx, |ui| {
                self.share_card(ui, ctx);
                ui.add_space(12.0);
                self.stream_list(ui);
            });

        egui::CentralPanel::default()
            .frame(
                egui::Frame::NONE
                    .fill(BG)
                    .inner_margin(egui::Margin::symmetric(16, 10)),
            )
            .show(ctx, |ui| {
                self.viewer(ui);
            });

        // About (license & credits) modal.
        let mut show_about = self.show_about;
        if show_about {
            egui::Window::new("About streamcast")
                .open(&mut show_about)
                .resizable(true)
                .default_width(560.0)
                .show(ctx, about_content);
        }
        self.show_about = show_about;
        // Periodic GUI-thread cost sample (10 s): update_ms_avg is
        // this thread's egui/layout/texture-upload wall time.
        self.ui_time_total += upd_start.elapsed();
        self.ui_updates += 1;
        if self.ui_last_log.elapsed() >= Duration::from_secs(10) {
            let n = self.ui_updates.max(1) as f64;
            tracing::debug!(
                "gui: update_ms_avg={:.2} updates={} running={} tiles={}",
                self.ui_time_total.as_secs_f64() * 1000.0 / n,
                self.ui_updates,
                self.running,
                self.tiles.len(),
            );
            self.ui_time_total = Duration::ZERO;
            self.ui_updates = 0;
            self.ui_last_log = Instant::now();
        }
    }
}

/// License & credits content for the About window (brand-bar button).
fn about_content(ui: &mut egui::Ui) {
    ui.label(egui::RichText::new("streamcast").strong().size(18.0));
    ui.label(egui::RichText::new(format!("Version {}", env!("CARGO_PKG_VERSION"))).color(MUTED));
    ui.label(
        egui::RichText::new(format!("Log file: {}", crate::log_file_path().display()))
            .small()
            .color(MUTED),
    );
    ui.add_space(4.0);
    ui.label("LAN screen streaming to browsers and native streamcast apps — no cloud, no internet needed.");
    ui.label("© 2026 Mohachi");
    ui.hyperlink_to(
        "github.com/mohachi/streamcast",
        "https://github.com/mohachi/streamcast",
    );
    ui.add_space(8.0);
    egui::CollapsingHeader::new("License (MIT)")
        .default_open(true)
        .show(ui, |ui| {
            egui::ScrollArea::vertical()
                .max_height(170.0)
                .show(ui, |ui| {
                    ui.add(
                        egui::Label::new(egui::RichText::new(LICENSE_TEXT).monospace().small())
                            .selectable(true),
                    );
                });
        });
    egui::CollapsingHeader::new("Credits & third-party licenses")
        .default_open(true)
        .show(ui, |ui| {
            egui::ScrollArea::vertical()
                .max_height(240.0)
                .show(ui, |ui| {
                    ui.add(
                        egui::Label::new(egui::RichText::new(THIRD_PARTY_TEXT).monospace().small())
                            .selectable(true),
                    );
                });
        });
    ui.add_space(6.0);
    ui.label(
        egui::RichText::new("streamcast is MIT licensed. libx264 is GPLv2 — see Credits above.")
            .small()
            .color(MUTED),
    );
}

/// Window/taskbar icon from the bundled app artwork (512px PNG).
fn load_window_icon() -> Option<Arc<egui::IconData>> {
    let img = image::load_from_memory(include_bytes!(
        "../assets/hicolor/512x512/apps/streamcast.png"
    ))
    .ok()?
    .to_rgba8();
    let (width, height) = img.dimensions();
    Some(Arc::new(egui::IconData {
        rgba: img.into_raw(),
        width,
        height,
    }))
}

/// Entry point used by `main.rs` (same signature as the old Iced host).
pub fn run(settings: Settings) -> anyhow::Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| anyhow::anyhow!("tokio runtime: {e}"))?;
    let mut viewport = egui::ViewportBuilder::default()
        .with_inner_size([1180.0, 760.0])
        .with_min_inner_size([720.0, 500.0]);
    if let Some(icon) = load_window_icon() {
        viewport = viewport.with_icon(icon);
    }
    let options = eframe::NativeOptions {
        viewport,
        // The wgpu/Vulkan path spams "suboptimal present" warnings
        // on some Windows Intel drivers (outdated Vulkan driver);
        // glow (OpenGL) is solid there. (Black-on-black text in
        // Windows Light mode was a theme-slot issue — see
        // apply_theme — not the renderer.)
        renderer: if cfg!(windows) {
            eframe::Renderer::Glow
        } else {
            eframe::Renderer::Wgpu
        },
        ..Default::default()
    };
    eframe::run_native(
        "streamcast",
        options,
        Box::new(move |cc| {
            apply_theme(&cc.egui_ctx);
            Ok(Box::new(App::new(settings, runtime)))
        }),
    )
    .map_err(|e| anyhow::anyhow!("eframe runtime error: {e}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap() -> StatsSnapshot {
        StatsSnapshot {
            running: true,
            viewers: 3,
            webrtc_viewers: 2,
            audio_packets: 1500,
            audio_bytes: 320_000,
            audio_enabled: true,
            encoder_label: "h264_vaapi".into(),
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
    fn stats_summary_includes_key_figures() {
        let lines = stats_summary(&snap());
        let joined = lines.join("\n");
        assert!(joined.contains("LIVE"), "{joined}");
        assert!(joined.contains("Viewers: 3"), "{joined}");
        assert!(joined.contains("1280x720"), "{joined}");
        assert!(joined.contains("880 encoded"), "{joined}");
        assert!(joined.contains("h264_vaapi"), "{joined}");
        assert!(joined.contains("1500 packets"), "{joined}");
    }

    #[test]
    fn tile_frame_size_matches_normalized_dims() {
        assert_eq!(FRAME_BYTES, TILE_W * TILE_H * 3);
        assert!(FFMPEG_VF.contains("640:360"));
    }

    #[test]
    fn fit_16_9_letterboxes_both_ways() {
        // Wide box: height-limited.
        let s = fit_16_9(egui::vec2(1000.0, 360.0));
        assert!(
            (s.x - 640.0).abs() < 0.01 && (s.y - 360.0).abs() < 0.01,
            "{s:?}"
        );
        // Tall box: width-limited.
        let s = fit_16_9(egui::vec2(640.0, 1000.0));
        assert!(
            (s.x - 640.0).abs() < 0.01 && (s.y - 360.0).abs() < 0.01,
            "{s:?}"
        );
    }

    #[test]
    fn avatar_color_is_stable_and_in_palette() {
        let c = avatar_color("streamcast-18f2c7");
        assert_eq!(c, avatar_color("streamcast-18f2c7"));
        assert!(AVATAR_COLORS.contains(&c));
    }
}
