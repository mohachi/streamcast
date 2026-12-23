//! egui desktop shell (Phase 3C): share this screen and watch a
//! grid of LAN streams (own preview + discovered publishers).
//!
//! Publishing reuses the pipeline wiring from the old Iced host
//! (`spawn_pipeline` + Axum viewer server on a tokio runtime owned
//! by the app). Remote viewing goes through `StreamcastCore`:
//! mDNS discovery lists publishers; each watched tile gets a
//! multicast receiver session plus a decode worker thread pair
//! (ffmpeg subprocess: Annex-B in on stdin, fixed-size
//! 640x360 rgb24 frames out on stdout — separate writer/reader
//! threads so a full pipe can never deadlock the tile).

use streamcast::config::{AudioMode, EncoderKind, Preset, Settings, SourceKind, PRESETS, SETTINGS_PATH};
use streamcast::core_api::StreamcastCore;
use streamcast::discovery::{self, DiscoveredStream};
use streamcast::receiver::ReceivedUnit;
use streamcast::runtime::{spawn_pipeline, PipelineHandle, PipelineOpts};
use streamcast::server::{build_router, AppState};
use streamcast::stats::{Stats, StatsSnapshot};
use eframe::egui::{self, ColorImage, TextureHandle};
use std::io::{Read, Write};
use std::net::Ipv4Addr;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

/// Normalized tile frame size (ffmpeg scale+pad target).
const TILE_W: usize = 640;
const TILE_H: usize = 360;
const FRAME_BYTES: usize = TILE_W * TILE_H * 3;
const FFMPEG_VF: &str =
    "scale=640:360:force_original_aspect_ratio=decrease,pad=640:360:(ow-iw)/2:(oh-ih)/2";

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
            if s.encoder_label.is_empty() { "(starting…)" } else { &s.encoder_label },
            if s.audio_enabled {
                format!(" · Audio: {} packets ({} KB)", s.audio_packets, s.audio_bytes / 1024)
            } else {
                " · Audio: off".to_string()
            }
        ),
        format!("Uptime: {} s", s.uptime_secs),
    ]
}

// ---------------------------------------------------------------------------
// Per-tile decode worker (ffmpeg subprocess, 2 threads: writer + reader)
// ---------------------------------------------------------------------------

#[derive(Default)]
struct TileCounters {
    au: AtomicU64,
    opus: AtomicU64,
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
}

impl TileWorker {
    fn spawn(core: Arc<StreamcastCore>, id: &str, group: Ipv4Addr, port: u16) -> Result<Self, String> {
        core.start_receive_for(id, group, port, StreamcastCore::lan_ip())?;
        let mut child = Command::new("ffmpeg")
            .args([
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
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| {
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
                .name(format!("tile-writer-{id}"))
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
            std::thread::Builder::new()
                .name(format!("tile-reader-{id}"))
                .spawn(move || {
                    let mut buf = vec![0u8; FRAME_BYTES];
                    while !stop.load(Ordering::Relaxed) {
                        match stdout.read_exact(&mut buf) {
                            Ok(()) => {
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
    /// the tile frozen on its last frame until discovery expiry).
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
    /// synthesize the "You" self-preview tile — same-process mDNS
    /// browse does not deliver our own advertisement).
    #[cfg(all(feature = "webrtc", feature = "multicast"))]
    pub_hub: Option<Arc<streamcast::webrtc_hub::WebrtcHub>>,
    join_url: String,
    note: Option<String>,
    error: Option<String>,
    // LAN viewing state.
    core: Arc<StreamcastCore>,
    tiles: Vec<Tile>,
    own_name: String,
    lan_ip: String,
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
            core,
            tiles: Vec::new(),
            own_name,
            lan_ip,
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
        }
    }

    /// Keep a "You" tile for our own publication in sync with the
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
                    }
                }
            }
        }
    }

    fn toggle_watch(&mut self, idx: usize) {
        if self.tiles[idx].worker.is_some() {
            self.tiles[idx].stop_worker();
            self.tiles[idx].texture = None;
            self.tiles[idx].fps = 0.0;
            return;
        }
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

    fn drain_tile_frames(&mut self, ctx: &egui::Context) {
        for tile in &mut self.tiles {
            let Some(worker) = &tile.worker else { continue };
            let mut latest: Option<Vec<u8>> = None;
            loop {
                match worker.frame_rx.try_recv() {
                    Ok(frame) => latest = Some(frame),
                    Err(_) => break,
                }
            }
            if let Some(frame) = latest {
                tile.last_frame_at = Some(Instant::now());
                let image = ColorImage::from_rgb([TILE_W, TILE_H], &frame);
                match &mut tile.texture {
                    Some(tex) => tex.set(image, egui::TextureOptions::default()),
                    None => {
                        tile.texture = Some(ctx.load_texture(
                            format!("tile-{}", tile.id),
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
                    .map_or(true, |t| t.elapsed() > Duration::from_secs(5))
            {
                tile.texture = None;
                tile.fps = 0.0;
            }
        }
    }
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
        self.poll_server();
        self.poll_discovery();
        self.sync_self_tile();
        self.drain_tile_frames(ctx);
        // Repaint cadence: fast only while something moves
        // (publishing / watching). A constant 16 ms request also
        // keeps an occluded (inactive-workspace) surface cycling
        // through renders, which correlates with compositor
        // ping-timeout "Application Not Responding" dialogs on
        // workspace switch under Hyprland/winit.
        let active = self.running || self.tiles.iter().any(|t| t.worker.is_some());
        ctx.request_repaint_after(Duration::from_millis(if active { 16 } else { 500 }));

        let snapshot = self.stats.as_ref().map(|s| s.snapshot());

        egui::TopBottomPanel::top("top").show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.heading("streamcast");
                if self.running {
                    ui.label(
                        egui::RichText::new("● LIVE — sharing your screen")
                            .color(egui::Color32::from_rgb(80, 220, 120))
                            .strong(),
                    );
                } else {
                    ui.label(
                        egui::RichText::new("● idle")
                            .color(egui::Color32::GRAY),
                    );
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(format!("{} · {}", self.own_name, self.lan_ip));
                });
            });
        });

        egui::TopBottomPanel::bottom("bottom").show(ctx, |ui| {
            ui.label(
                egui::RichText::new(
                    "Tip: Watch shows a stream here at low latency over your LAN — no install or cloud involved. \
                     Your own stream appears as “You” while you are sharing. Audio playback follows in a later build.",
                )
                .color(egui::Color32::GRAY)
                .small(),
            );
        });

        egui::SidePanel::left("control")
            .default_width(270.0)
            .show(ctx, |ui| {
                ui.heading("Share my screen");
                ui.add_space(6.0);
                if self.running {
                    ui.label(format!("Preset: {}", self.preset));
                    ui.label(format!("Source: {}", self.source.label()));
                    ui.label(format!("Audio: {}", self.audio.label()));
                    ui.label(format!("Encoder: {}", self.encoder.label()));
                    ui.label(format!(
                        "Cursor: {}",
                        if self.show_cursor { "shown" } else { "hidden" }
                    ));
                } else {
                    egui::ComboBox::from_label("Preset")
                        .selected_text(self.preset.clone())
                        .show_ui(ui, |ui| {
                            for p in PRESETS.iter() {
                                ui.selectable_value(&mut self.preset, p.name.to_string(), p.name);
                            }
                        });
                    egui::ComboBox::from_label("Source")
                        .selected_text(self.source.label().to_string())
                        .show_ui(ui, |ui| {
                            ui.selectable_value(&mut self.source, SourceKind::Synthetic, "synthetic (test pattern)");
                            ui.selectable_value(&mut self.source, SourceKind::Screen, "screen (real display)");
                        });
                    egui::ComboBox::from_label("Audio")
                        .selected_text(self.audio.label().to_string())
                        .show_ui(ui, |ui| {
                            for label in AudioMode::all_labels() {
                                if let Ok(mode) = AudioMode::parse(label) {
                                    ui.selectable_value(&mut self.audio, mode, label);
                                }
                            }
                        });
                    egui::ComboBox::from_label("Encoder")
                        .selected_text(self.encoder.label().to_string())
                        .show_ui(ui, |ui| {
                            for label in EncoderKind::all_labels() {
                                if let Ok(kind) = EncoderKind::parse(label) {
                                    ui.selectable_value(&mut self.encoder, kind, label);
                                }
                            }
                        });
                    ui.add(egui::Checkbox::new(&mut self.show_cursor, "Show mouse cursor"));
                }
                ui.add_space(10.0);
                let btn = if self.running { "⏹  Stop sharing" } else { "▶  Start sharing" };
                if ui
                    .add(egui::Button::new(egui::RichText::new(btn).strong()).min_size(egui::vec2(220.0, 36.0)))
                    .clicked()
                {
                    if self.running {
                        self.stop_streaming();
                    } else {
                        self.start_streaming();
                    }
                }
                ui.add_space(8.0);
                if self.running {
                    ui.label("Browser viewers: open this URL on the LAN");
                    ui.horizontal(|ui| {
                        ui.monospace(&self.join_url);
                        if ui.button("Copy").clicked() {
                            ctx.copy_text(self.join_url.clone());
                        }
                    });
                    if let Some(snap) = &snapshot {
                        egui::CollapsingHeader::new("Stream stats")
                            .default_open(true)
                            .show(ui, |ui| {
                                for line in stats_summary(snap) {
                                    ui.label(line);
                                }
                            });
                    } else {
                        ui.label("Starting pipeline…");
                    }
                } else {
                    ui.label(
                        egui::RichText::new(
                            "Viewers can also watch in a browser at the URL shown while live — no install needed.",
                        )
                        .color(egui::Color32::GRAY)
                        .small(),
                    );
                }
                if let Some(note) = &self.note {
                    ui.add_space(6.0);
                    ui.label(egui::RichText::new(note.clone()).color(egui::Color32::from_rgb(255, 200, 90)));
                }
                if let Some(err) = &self.error {
                    ui.add_space(6.0);
                    ui.label(egui::RichText::new(err.clone()).color(egui::Color32::from_rgb(255, 110, 110)));
                }
            });

        egui::CentralPanel::default().show(ctx, |ui| {
            ui.heading("Streams on your network");
            ui.label(
                egui::RichText::new(format!(
                    "{} found — streamcast apps on this LAN appear automatically.",
                    self.tiles.len()
                ))
                .color(egui::Color32::GRAY)
                .small(),
            );
            ui.add_space(8.0);
            if self.tiles.is_empty() {
                ui.group(|ui| {
                    ui.label("No streams found yet.");
                    ui.label(
                        egui::RichText::new(
                            "Start sharing above, or open streamcast on another device on this network — it will show up here within a few seconds.",
                        )
                        .color(egui::Color32::GRAY),
                    );
                });
                return;
            }
            let cols = if ui.available_width() > 720.0 { 2 } else { 1 };
            let mut clicked: Option<usize> = None;
            egui::ScrollArea::vertical().show(ui, |ui| {
                egui::Grid::new("tiles")
                    .num_columns(cols)
                    .spacing([12.0, 12.0])
                    .show(ui, |ui| {
                        for (idx, tile) in self.tiles.iter().enumerate() {
                            ui.group(|ui| {
                                ui.set_width(330.0);
                                ui.horizontal(|ui| {
                                    let icon = if tile.is_self { "🟢" } else { "▶" };
                                    ui.label(format!("{icon} {}", tile.name));
                                    if tile.is_self {
                                        ui.label(egui::RichText::new("You").strong().color(egui::Color32::from_rgb(120, 200, 255)));
                                    }
                                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                        let watching = tile.worker.is_some();
                                        let label = if watching { "Stop" } else { "Watch" };
                                        if ui.small_button(label).clicked() {
                                            clicked = Some(idx);
                                        }
                                    });
                                });
                                ui.label(
                                    egui::RichText::new(format!("{}:{}", tile.group, tile.port))
                                        .color(egui::Color32::GRAY)
                                        .small(),
                                );
                                if let Some(err) = &tile.error {
                                    ui.label(egui::RichText::new(err.clone()).color(egui::Color32::from_rgb(255, 110, 110)));
                                }
                                if tile.worker.is_some() {
                                    if let Some(tex) = &tile.texture {
                                        ui.add(egui::Image::new((tex.id(), egui::vec2(312.0, 176.0))));
                                    } else {
                                        ui.label("Waiting for video… (joins at the next keyframe)");
                                    }
                                    let (au, opus) = tile
                                        .worker
                                        .as_ref()
                                        .map(|w| {
                                            (
                                                w.counters.au.load(Ordering::Relaxed),
                                                w.counters.opus.load(Ordering::Relaxed),
                                            )
                                        })
                                        .unwrap_or((0, 0));
                                    ui.label(
                                        egui::RichText::new(format!(
                                            "{:.0} fps · {} video frames · {} audio packets",
                                            tile.fps, au, opus
                                        ))
                                        .color(egui::Color32::GRAY)
                                        .small(),
                                    );
                                } else {
                                    ui.label(
                                        egui::RichText::new("Not watching — press Watch to view here.")
                                            .color(egui::Color32::GRAY),
                                    );
                                }
                            });
                        }
                    });
            });
            if let Some(idx) = clicked {
                self.toggle_watch(idx);
            }
        });
    }
}

/// Entry point used by `main.rs` (same signature as the old Iced host).
pub fn run(settings: Settings) -> anyhow::Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| anyhow::anyhow!("tokio runtime: {e}"))?;
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1180.0, 760.0])
            .with_min_inner_size([720.0, 500.0]),
        ..Default::default()
    };
    eframe::run_native(
        "streamcast",
        options,
        Box::new(move |_cc| Ok(Box::new(App::new(settings, runtime)))),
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
}
