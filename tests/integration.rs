//! End-to-end: real Axum server on an ephemeral port + real WebSocket
//! client + the synthetic capture pipeline. No display needed.

use futures_util::{SinkExt, StreamExt};
use std::sync::Arc;
use std::time::Duration;
use streamcast::config::{Preset, SourceKind, PRESETS};
use streamcast::runtime::{spawn_pipeline, PipelineHandle};
use streamcast::server::{build_router, AppState};
use streamcast::stats::Stats;
use tokio_tungstenite::tungstenite::Message as WsMsg;

struct Harness {
    base: String,
    ws_url: String,
    _server: tokio::task::JoinHandle<()>,
    _pipeline: Option<PipelineHandle>,
    stats: Arc<Stats>,
}

async fn start_server(pin: Option<String>, with_pipeline: bool, preset: Preset) -> Harness {
    let stats = Arc::new(Stats::new());
    let state = AppState::new(
        Arc::clone(&stats),
        preset,
        pin,
        "http://127.0.0.1:0/".into(),
    );
    let _ = &state;
    let pipeline = if with_pipeline {
        Some(spawn_pipeline(state.clone(), preset, SourceKind::Synthetic))
    } else {
        None
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, build_router(state)).await.unwrap();
    });
    Harness {
        base: format!("http://{addr}"),
        ws_url: format!("ws://{addr}/ws"),
        _server: server,
        _pipeline: pipeline,
        stats,
    }
}

async fn http_get(base: &str, path: &str) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let addr = base.trim_start_matches("http://");
    let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
    let req = format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
    s.write_all(req.as_bytes()).await.unwrap();
    let mut buf = String::new();
    s.read_to_string(&mut buf).await.unwrap();
    buf
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn viewer_page_health_and_qr_served() {
    let h = start_server(None, false, PRESETS[3]).await;

    let page = http_get(&h.base, "/").await;
    assert!(page.contains("streamcast"), "viewer page: {page:.200}");
    assert!(page.contains("new WebSocket"));

    let health = http_get(&h.base, "/health").await;
    assert!(health.contains("200"), "{health:.200}");
    assert!(health.contains("\"transport\":\"mjpeg-ws\""), "{health:.400}");

    let stats = http_get(&h.base, "/stats").await;
    assert!(stats.contains("\"frames_encoded\""), "{stats:.400}");

    let qr = http_get(&h.base, "/qr.svg").await;
    assert!(qr.contains("200") && qr.contains("<svg"), "{qr:.200}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ws_viewer_gets_hello_pong_and_real_jpeg_frames() {
    let h = start_server(None, true, PRESETS[3]).await;

    let (mut ws, _) = tokio_tungstenite::connect_async(&h.ws_url)
        .await
        .expect("ws connect");

    // First text message must be the hello with stream geometry.
    let hello = tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .expect("hello within 5s")
        .expect("ws item")
        .expect("ws ok");
    let hello_text = match hello {
        WsMsg::Text(t) => t.to_string(),
        other => panic!("expected hello text, got {other:?}"),
    };
    assert!(hello_text.contains("\"type\":\"hello\""), "{hello_text}");
    assert!(hello_text.contains("\"width\":1280"), "{hello_text}");

    // Ping -> Pong.
    ws.send(WsMsg::Text(r#"{"type":"ping"}"#.into())).await.unwrap();
    let pong = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match ws.next().await {
                Some(Ok(WsMsg::Text(t))) if t.contains("pong") => return t.to_string(),
                Some(Ok(_)) => continue, // binary frames may interleave
                other => panic!("unexpected while awaiting pong: {other:?}"),
            }
        }
    })
    .await
    .expect("pong within 5s");
    assert!(pong.contains("pong"));

    // A real JPEG frame (synthetic pattern) arrives over the socket.
    let frame = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match ws.next().await {
                Some(Ok(WsMsg::Binary(b))) => return b,
                Some(Ok(_)) => continue,
                other => panic!("unexpected while awaiting frame: {other:?}"),
            }
        }
    })
    .await
    .expect("frame within 5s");
    assert_eq!(&frame[0..2], &[0xFF, 0xD8], "JPEG SOI");
    assert!(frame.len() > 1000, "frame too small: {}B", frame.len());

    // Server saw the viewer and encoded frames.
    assert!(h.stats.snapshot().viewers >= 1, "viewer counted");
    assert!(h.stats.snapshot().frames_encoded >= 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pin_required_for_ws_when_configured() {
    let h = start_server(Some("4242".into()), false, PRESETS[3]).await;

    // No PIN -> handshake rejected.
    let rejected = tokio_tungstenite::connect_async(&h.ws_url).await;
    assert!(rejected.is_err(), "ws without pin must be rejected");

    // Wrong PIN -> rejected.
    let wrong = tokio_tungstenite::connect_async(format!("{}?pin=0000", h.ws_url)).await;
    assert!(wrong.is_err(), "ws with wrong pin must be rejected");

    // Correct PIN -> connects and gets hello.
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("{}?pin=4242", h.ws_url))
        .await
        .expect("ws with correct pin connects");
    let hello = tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .expect("hello timeout")
        .unwrap()
        .unwrap();
    assert!(hello.to_string().contains("hello"));
}
