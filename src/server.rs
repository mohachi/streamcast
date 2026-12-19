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

#[derive(Clone)]
pub struct AppState {
    pub tx: broadcast::Sender<Arc<Vec<u8>>>,
    pub stats: Arc<Stats>,
    pub preset: Preset,
    pub pin: Option<String>,
    pub join_url: String,
    #[cfg(feature = "webrtc")]
    pub webrtc: Option<Arc<crate::webrtc_hub::WebrtcHub>>,
}

impl AppState {
    pub fn new(stats: Arc<Stats>, preset: Preset, pin: Option<String>, join_url: String) -> Self {
        let (tx, _) = broadcast::channel(HUB_CAPACITY);
        Self {
            tx,
            stats,
            preset,
            pin,
            join_url,
            #[cfg(feature = "webrtc")]
            webrtc: None,
        }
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
    /// Publish one encoded frame to all viewers. Returns listener count.
    pub fn publish(&self, frame: Vec<u8>) -> usize {
        self.tx.send(Arc::new(frame)).unwrap_or(0)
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
    state.stats.viewer_connected();
    let viewer_id = NEXT_VIEWER_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    // MJPEG binary frames flow until this viewer negotiates WebRTC;
    // then we stop wasting bandwidth on JPEGs it no longer displays.
    let mut mjpeg_on = true;
    let mut webrtc_active = false;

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
                            Ok(ClientMsg::IceCandidate { candidate }) => {
                                #[cfg(feature = "webrtc")]
                                if let Some(hub) = &state.webrtc {
                                    if let Err(e) = hub.add_ice_candidate(viewer_id, candidate).await {
                                        tracing::debug!("add_ice_candidate viewer {viewer_id}: {e}");
                                    }
                                }
                                #[cfg(not(feature = "webrtc"))]
                                let _ = candidate;
                            }
                            Ok(ClientMsg::FallbackMjpeg) => {
                                mjpeg_on = true;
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
                            Ok(ClientMsg::SetQuality { .. }) => {
                                // Per-viewer quality lands with WebRTC; today the
                                // shared encode serves everyone identically.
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
            frame = rx.recv() => {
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
        }
    }
    #[cfg(feature = "webrtc")]
    if let Some(hub) = &state.webrtc {
        hub.remove_viewer(viewer_id).await;
    }
    state.stats.viewer_disconnected();
    tracing::debug!("viewer disconnected ({} remain)", state.stats.snapshot().viewers);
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
        let state = AppState::new(Arc::new(Stats::new()), crate::config::PRESETS[3], None, "http://127.0.0.1:8080".into());
        let mut rx = state.tx.subscribe();
        assert_eq!(state.publish(vec![1, 2, 3]), 1);
        let got = rx.try_recv().expect("frame");
        assert_eq!(*got, vec![1, 2, 3]);
        assert_eq!(state.viewer_count(), 1);
    }

    #[test]
    fn hub_lagging_subscriber_drops_not_buffers() {
        let state = AppState::new(Arc::new(Stats::new()), crate::config::PRESETS[3], None, "http://127.0.0.1:8080".into());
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
