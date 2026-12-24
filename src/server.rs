//! Embedded web server: viewer page, health/stats JSON, join QR code,
//! and the `/ws` fan-out. One encoded JPEG is broadcast to every
//! connected viewer; lagging viewers drop frames (broadcast `Lagged`)
//! instead of delaying the stream.

use crate::config::Preset;
use crate::signaling::{ClientMsg, ServerMsg};
use crate::stats::Stats;
use crate::viewer::INDEX_HTML;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::header;
use axum::response::{Html, IntoResponse};
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::broadcast;

/// Frame fan-out hub. Capacity is deliberately tiny: a viewer that
/// cannot keep up skips frames rather than buffering seconds of video.
pub const HUB_CAPACITY: usize = 4;
/// Raw resized-frame hub for per-viewer MJPEG re-encodes at custom
/// quality (Phase 2). Even smaller: frames are big, only the newest
/// matters.
pub const RAW_HUB_CAPACITY: usize = 2;

#[derive(Clone)]
pub struct AppState {
    /// Default-quality JPEG bytes (encode-once for the common case).
    pub tx: broadcast::Sender<Arc<Vec<u8>>>,
    /// Resized RGBA frames, for viewers who asked for a custom
    /// JPEG quality via `set_quality`.
    pub raw_tx: broadcast::Sender<Arc<crate::pipeline::Frame>>,
    pub stats: Arc<Stats>,
    pub preset: Preset,
    pub pin: Option<String>,
    pub join_url: String,
    /// Viewers currently consuming the MJPEG path (pipeline skips
    /// JPEG encoding entirely when this is 0 — e.g. all viewers are
    /// on WebRTC, which was wasting ~half the encode budget).
    pub mjpeg_viewers: Arc<std::sync::atomic::AtomicUsize>,
    #[cfg(feature = "webrtc")]
    pub webrtc: Option<Arc<crate::webrtc_hub::WebrtcHub>>,
}

impl AppState {
    pub fn new(stats: Arc<Stats>, preset: Preset, pin: Option<String>, join_url: String) -> Self {
        let (tx, _) = broadcast::channel(HUB_CAPACITY);
        let (raw_tx, _) = broadcast::channel(RAW_HUB_CAPACITY);
        Self {
            tx,
            raw_tx,
            stats,
            preset,
            pin,
            join_url,
            mjpeg_viewers: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            #[cfg(feature = "webrtc")]
            webrtc: None,
        }
    }

    pub fn inc_mjpeg_viewers(&self) {
        self.mjpeg_viewers
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    pub fn dec_mjpeg_viewers(&self) {
        // Saturating: a missed pairing must not wrap to a huge count
        // (that would just re-enable JPEG encoding, the safe side).
        let mut cur = self
            .mjpeg_viewers
            .load(std::sync::atomic::Ordering::Relaxed);
        while cur > 0 {
            match self.mjpeg_viewers.compare_exchange_weak(
                cur,
                cur - 1,
                std::sync::atomic::Ordering::Relaxed,
                std::sync::atomic::Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(actual) => cur = actual,
            }
        }
    }
    pub fn mjpeg_viewer_count(&self) -> usize {
        self.mjpeg_viewers
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    #[cfg(feature = "webrtc")]
    pub fn with_webrtc(mut self, hub: Option<Arc<crate::webrtc_hub::WebrtcHub>>) -> Self {
        self.webrtc = hub;
        self
    }

    pub fn webrtc_ready(&self) -> bool {
        #[cfg(feature = "webrtc")]
        {
            self.webrtc.is_some()
        }
        #[cfg(not(feature = "webrtc"))]
        {
            false
        }
    }
    /// Phase 2: will WebRTC negotiation here include an audio track?
    pub fn audio_ready(&self) -> bool {
        #[cfg(feature = "webrtc")]
        {
            self.webrtc
                .as_ref()
                .map(|h| h.is_audio_enabled())
                .unwrap_or(false)
        }
        #[cfg(not(feature = "webrtc"))]
        {
            false
        }
    }
    /// Publish one encoded frame to all viewers. Returns listener count.
    pub fn publish(&self, frame: Vec<u8>) -> usize {
        self.tx.send(Arc::new(frame)).unwrap_or(0)
    }
    /// Publish one resized raw frame (per-viewer JPEG path).
    pub fn publish_frame(&self, frame: Arc<crate::pipeline::Frame>) -> usize {
        self.raw_tx.send(frame).unwrap_or(0)
    }
    pub fn viewer_count(&self) -> usize {
        self.tx.receiver_count()
    }
}

/// PIN gate (pure). No PIN configured => everyone on the LAN may view.
pub fn pin_ok(configured: &Option<String>, provided: Option<&str>) -> bool {
    match configured {
        None => true,
        Some(want) => provided.map(|p| p == want.as_str()).unwrap_or(false),
    }
}

pub fn build_router(state: AppState) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/health", get(health))
        .route("/stats", get(stats_json))
        .route("/qr.svg", get(qr_svg))
        .route("/ws", get(ws_upgrade))
        .with_state(state)
}

async fn index() -> Html<&'static str> {
    Html(INDEX_HTML)
}

async fn health(State(s): State<AppState>) -> Json<Value> {
    let snap = s.stats.snapshot();
    Json(json!({
        "status": if snap.running { "live" } else { "idle" },
        "viewers": snap.viewers,
        "width": snap.width, "height": snap.height,
        "fps": snap.fps, "bitrate_kbps": snap.bitrate_kbps,
        "transport": "mjpeg-ws",
        "webrtc_ready": s.webrtc_ready(),
        "webrtc_viewers": snap.webrtc_viewers,
        "audio_ready": s.audio_ready(),
        "audio_enabled": snap.audio_enabled,
        "audio_packets": snap.audio_packets,
        "encoder": snap.encoder_label,
    }))
}

async fn stats_json(State(s): State<AppState>) -> Json<Value> {
    let snap = s.stats.snapshot();
    Json(json!({
        "running": snap.running,
        "viewers": snap.viewers,
        "width": snap.width, "height": snap.height,
        "target_fps": snap.target_fps, "fps": snap.fps,
        "bitrate_kbps": snap.bitrate_kbps,
        "frames_captured": snap.frames_captured,
        "frames_encoded": snap.frames_encoded,
        "frames_dropped": snap.frames_dropped,
        "uptime_secs": snap.uptime_secs,
        "encode_ms": snap.encode_ms,
        "frame_age_ms": snap.frame_age_ms,
        "webrtc_ready": s.webrtc_ready(),
        "webrtc_viewers": snap.webrtc_viewers,
        "audio_ready": s.audio_ready(),
        "audio_enabled": snap.audio_enabled,
        "audio_packets": snap.audio_packets,
        "audio_bytes": snap.audio_bytes,
        "encoder": snap.encoder_label,
    }))
}

async fn qr_svg(State(s): State<AppState>) -> impl IntoResponse {
    match qrcode::QrCode::new(s.join_url.as_bytes()) {
        Ok(code) => {
            let svg = code.render::<qrcode::render::svg::Color>().build();
            ([(header::CONTENT_TYPE, "image/svg+xml")], svg).into_response()
        }
        Err(_) => axum::http::StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

async fn ws_upgrade(
    ws: WebSocketUpgrade,
    State(s): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    if !pin_ok(&s.pin, q.get("pin").map(String::as_str)) {
        return axum::http::StatusCode::UNAUTHORIZED.into_response();
    }
    ws.on_upgrade(move |socket| handle_socket(socket, s))
        .into_response()
}

static NEXT_VIEWER_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

async fn handle_socket(socket: WebSocket, state: AppState) {
    use futures_util::{SinkExt, StreamExt};
    let (mut sender, mut receiver) = socket.split();
    let mut rx = state.tx.subscribe();
    let mut raw_rx = state.raw_tx.subscribe();
    state.stats.viewer_connected();
    let viewer_id = NEXT_VIEWER_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    // MJPEG binary frames flow until this viewer negotiates WebRTC;
    // then we stop wasting bandwidth on JPEGs it no longer displays.
    let mut mjpeg_on = true;
    let mut webrtc_active = false;
    state.inc_mjpeg_viewers();
    let mut mjpeg_counted = true;
    // Phase 2 per-viewer MJPEG quality: None = shared default-quality
    // JPEG hub; Some(q) = re-encode raw frames at q for this viewer.
    let mut mjpeg_quality: Option<u8> = None;

    let hello = ServerMsg::Hello {
        viewers: state.stats.snapshot().viewers,
        width: state.preset.width,
        height: state.preset.height,
        fps: state.preset.fps,
        transport: if state.webrtc_ready() {
            "mjpeg-ws+webrtc".to_string()
        } else {
            "mjpeg-ws".to_string()
        },
        webrtc_ready: state.webrtc_ready(),
        audio_ready: state.audio_ready(),
    };
    let _ = sender
        .send(Message::Text(serde_json::to_string(&hello).unwrap().into()))
        .await;

    loop {
        tokio::select! {
            biased;
            incoming = receiver.next() => {
                match incoming {
                    Some(Ok(Message::Text(text))) => {
                        match serde_json::from_str::<ClientMsg>(text.as_str()) {
                            Ok(ClientMsg::Ping) => {
                                let _ = sender.send(Message::Text(serde_json::to_string(&ServerMsg::Pong).unwrap().into())).await;
                            }
                            Ok(ClientMsg::RequestStats) => {
                                let snap = state.stats.snapshot();
                                let msg = ServerMsg::Stats {
                                    viewers: snap.viewers, fps: snap.fps,
                                    width: snap.width, height: snap.height,
                                    bitrate_kbps: snap.bitrate_kbps,
                                    frames_dropped: snap.frames_dropped,
                                    uptime_secs: snap.uptime_secs,
                                    encode_ms: snap.encode_ms,
                                    frame_age_ms: snap.frame_age_ms,
                                    audio_packets: snap.audio_packets,
                                };
                                let _ = sender.send(Message::Text(serde_json::to_string(&msg).unwrap().into())).await;
                            }
                            Ok(ClientMsg::WebrtcOffer { sdp }) => {
                                #[cfg(feature = "webrtc")]
                                {
                                    match &state.webrtc {
                                        Some(hub) => {
                                            match hub.handle_offer(viewer_id, sdp).await {
                                                Ok(answer_sdp) => {
                                                    mjpeg_on = false;
                                                    webrtc_active = true;
                                                    if mjpeg_counted {
                                                        state.dec_mjpeg_viewers();
                                                        mjpeg_counted = false;
                                                    }
                                                    let msg = ServerMsg::WebrtcAnswer { sdp: answer_sdp };
                                                    let _ = sender.send(Message::Text(serde_json::to_string(&msg).unwrap().into())).await;
                                                }
                                                Err(e) => {
                                                    let msg = ServerMsg::Error { message: format!("webrtc handshake failed: {e} (MJPEG continues)") };
                                                    let _ = sender.send(Message::Text(serde_json::to_string(&msg).unwrap().into())).await;
                                                }
                                            }
                                        }
                                        None => {
                                            let msg = ServerMsg::Error { message: "webrtc not available on this server (MJPEG continues)".into() };
                                            let _ = sender.send(Message::Text(serde_json::to_string(&msg).unwrap().into())).await;
                                        }
                                    }
                                }
                                #[cfg(not(feature = "webrtc"))]
                                {
                                    let _ = sdp;
                                    let msg = ServerMsg::Error { message: "webrtc disabled in this build (MJPEG continues)".into() };
                                    let _ = sender.send(Message::Text(serde_json::to_string(&msg).unwrap().into())).await;
                                }
                            }
                            Ok(ClientMsg::IceCandidate { candidate, sdp_mid, sdp_mline_index }) => {
                                #[cfg(feature = "webrtc")]
                                if let Some(hub) = &state.webrtc {
                                    if let Err(e) = hub
                                        .add_ice_candidate(viewer_id, candidate, sdp_mid, sdp_mline_index)
                                        .await
                                    {
                                        tracing::debug!("add_ice_candidate viewer {viewer_id}: {e}");
                                    }
                                }
                                #[cfg(not(feature = "webrtc"))]
                                {
                                    let _ = (candidate, sdp_mid, sdp_mline_index);
                                }
                            }
                            Ok(ClientMsg::FallbackMjpeg) => {
                                mjpeg_on = true;
                                if !mjpeg_counted {
                                    state.inc_mjpeg_viewers();
                                    mjpeg_counted = true;
                                }
                                if webrtc_active {
                                    webrtc_active = false;
                                    #[cfg(feature = "webrtc")]
                                    if let Some(hub) = &state.webrtc {
                                        hub.remove_viewer(viewer_id).await;
                                    }
                                }
                            }
                            Ok(ClientMsg::WebrtcAnswer { .. }) => {
                                // We are the answerer; clients never send answers.
                            }
                            Ok(ClientMsg::SetQuality { quality }) => {
                                // Phase 2 per-viewer quality: MJPEG viewers
                                // get a private re-encode at this quality;
                                // WebRTC viewers switch encode tier (<60 =
                                // half-res low tier, encoded on demand).
                                mjpeg_quality = Some(quality.clamp(1, 100));
                                #[cfg(feature = "webrtc")]
                                if let Some(hub) = &state.webrtc {
                                    hub.set_viewer_quality(viewer_id, quality);
                                }
                            }
                            Err(_) => {
                                let msg = ServerMsg::Error { message: "unparsable message (expected JSON with \"type\")".into() };
                                let _ = sender.send(Message::Text(serde_json::to_string(&msg).unwrap().into())).await;
                            }
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Ok(_)) => { /* ignore binary/ping frames from viewer */ }
                    Some(Err(_)) => break,
                }
            }
            // Default-quality viewers: shared encode-once JPEG hub.
            frame = rx.recv(), if mjpeg_quality.is_none() => {
                match frame {
                    Ok(bytes) => {
                        if mjpeg_on
                            && sender.send(Message::Binary((*bytes).clone().into())).await.is_err()
                        {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        // Drop stale frames, stay live — never buffer.
                        state.stats.inc_dropped(n);
                        continue;
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            // Custom-quality viewers (Phase 2): private JPEG re-encode
            // of the newest raw frame at the requested quality. This
            // blocks a tokio worker for ~encode time; acceptable on
            // the MJPEG fallback path (viewers who opt into custom
            // quality are few, and the runtime is multi-threaded).
            raw = raw_rx.recv(), if mjpeg_quality.is_some() => {
                match raw {
                    Ok(frame) => {
                        if mjpeg_on {
                            if let Ok(bytes) =
                                crate::encode::jpeg_encode(&frame, mjpeg_quality.unwrap_or(75))
                            {
                                if sender.send(Message::Binary(bytes.into())).await.is_err() {
                                    break;
                                }
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        state.stats.inc_dropped(n);
                        continue;
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    }
    if mjpeg_counted {
        state.dec_mjpeg_viewers();
    }
    #[cfg(feature = "webrtc")]
    if let Some(hub) = &state.webrtc {
        hub.remove_viewer(viewer_id).await;
    }
    state.stats.viewer_disconnected();
    tracing::debug!(
        "viewer disconnected ({} remain)",
        state.stats.snapshot().viewers
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pin_gate_matrix() {
        assert!(pin_ok(&None, None));
        assert!(pin_ok(&None, Some("anything")));
        assert!(pin_ok(&Some("1234".into()), Some("1234")));
        assert!(!pin_ok(&Some("1234".into()), Some("0000")));
        assert!(!pin_ok(&Some("1234".into()), None));
        assert!(!pin_ok(&Some("1234".into()), Some("")));
    }

    #[test]
    fn hub_publish_reaches_subscriber() {
        let state = AppState::new(
            Arc::new(Stats::new()),
            crate::config::PRESETS[3],
            None,
            "http://127.0.0.1:8080".into(),
        );
        let mut rx = state.tx.subscribe();
        assert_eq!(state.publish(vec![1, 2, 3]), 1);
        let got = rx.try_recv().expect("frame");
        assert_eq!(*got, vec![1, 2, 3]);
        assert_eq!(state.viewer_count(), 1);
    }

    #[test]
    fn raw_hub_publish_reaches_subscriber() {
        let state = AppState::new(
            Arc::new(Stats::new()),
            crate::config::PRESETS[3],
            None,
            "http://127.0.0.1:8080".into(),
        );
        let mut rx = state.raw_tx.subscribe();
        let frame = Arc::new(crate::pipeline::Frame::solid(64, 48, [1, 2, 3, 255]));
        assert_eq!(state.publish_frame(Arc::clone(&frame)), 1);
        let got = rx.try_recv().expect("raw frame");
        assert_eq!((got.width, got.height), (64, 48));
    }

    #[test]
    fn hub_lagging_subscriber_drops_not_buffers() {
        let state = AppState::new(
            Arc::new(Stats::new()),
            crate::config::PRESETS[3],
            None,
            "http://127.0.0.1:8080".into(),
        );
        let mut rx = state.tx.subscribe();
        // Overflow the tiny hub buffer without reading.
        for i in 0..(HUB_CAPACITY + 3) {
            state.publish(vec![i as u8]);
        }
        match rx.try_recv() {
            Err(broadcast::error::TryRecvError::Lagged(_)) => {}
            other => panic!("expected Lagged (drop, don't buffer), got {other:?}"),
        }
    }
}
