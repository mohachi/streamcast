//! End-to-end: real Axum server on an ephemeral port + real WebSocket
//! client + the synthetic capture pipeline. No display needed.

use futures_util::{SinkExt, StreamExt};
use std::sync::Arc;
use std::time::Duration;
use streamcast::config::{Preset, SourceKind, PRESETS};
use streamcast::runtime::{spawn_pipeline, PipelineHandle, PipelineOpts};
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
        Some(spawn_pipeline(
            state.clone(),
            preset,
            SourceKind::Synthetic,
            PipelineOpts::default(),
        ))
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
    assert!(
        health.contains("\"transport\":\"mjpeg-ws\""),
        "{health:.400}"
    );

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
    ws.send(WsMsg::Text(r#"{"type":"ping"}"#.into()))
        .await
        .unwrap();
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

    // Server saw the viewer and encoded frames. The JPEG above comes
    // from the per-viewer path; the x264 frames_encoded counter runs
    // on the pipeline thread and can lag the received frame by a tick
    // under load, so poll briefly instead of asserting immediately.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let snap = h.stats.snapshot();
        if snap.viewers >= 1 && snap.frames_encoded >= 1 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "counters did not advance within 5s: viewers={} frames_encoded={}",
            snap.viewers,
            snap.frames_encoded
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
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

/// Full WebRTC loopback: browser-style client PC negotiates through the
/// WS signaling against the synthetic pipeline and must receive RTP.
#[cfg(feature = "webrtc")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn webrtc_viewer_receives_rtp_from_synthetic_source() {
    use std::sync::atomic::{AtomicU64, Ordering};
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .try_init();
    use webrtc::peer_connection::{
        PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler, RTCIceGatheringState,
    };

    // --- server with pipeline + webrtc hub ---
    let stats = Arc::new(Stats::new());
    let hub = streamcast::webrtc_hub::WebrtcHub::new(
        tokio::runtime::Handle::current(),
        Arc::clone(&stats),
        false,
    )
    .expect("webrtc hub");
    let hub_for_assert = Arc::clone(&hub);
    let state = AppState::new(
        Arc::clone(&stats),
        PRESETS[3],
        None,
        "http://127.0.0.1:0/".into(),
    )
    .with_webrtc(Some(hub));
    let _pipeline = spawn_pipeline(
        state.clone(),
        PRESETS[3],
        SourceKind::Synthetic,
        PipelineOpts::default(),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_task = tokio::spawn(async move {
        axum::serve(listener, build_router(state)).await.unwrap();
    });

    // --- signaling socket (also carries MJPEG until webrtc negotiates) ---
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws"))
        .await
        .expect("ws connect");
    let hello = tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .expect("hello timeout")
        .unwrap()
        .unwrap();
    assert!(
        hello.to_string().contains("\"webrtc_ready\":true"),
        "hello: {hello}"
    );

    // --- client peer connection ---
    #[derive(Clone)]
    struct ClientHandler {
        gather_tx: webrtc::runtime::Sender<()>,
        packets: Arc<AtomicU64>,
        bytes: Arc<AtomicU64>,
    }
    #[async_trait::async_trait]
    impl PeerConnectionEventHandler for ClientHandler {
        async fn on_ice_gathering_state_change(&self, s: RTCIceGatheringState) {
            if s == RTCIceGatheringState::Complete {
                let _ = self.gather_tx.try_send(());
            }
        }
        async fn on_track(&self, track: Arc<dyn webrtc::media_stream::track_remote::TrackRemote>) {
            let packets = Arc::clone(&self.packets);
            let bytes = Arc::clone(&self.bytes);
            tokio::spawn(async move {
                use webrtc::media_stream::track_remote::TrackRemoteEvent;
                while let Some(evt) = track.poll().await {
                    if let TrackRemoteEvent::OnRtpPacket(pkt) = evt {
                        packets.fetch_add(1, Ordering::Relaxed);
                        bytes.fetch_add(pkt.payload.len() as u64, Ordering::Relaxed);
                    }
                }
            });
        }
    }

    let packets = Arc::new(AtomicU64::new(0));
    let bytes = Arc::new(AtomicU64::new(0));
    let (gather_tx, mut gather_rx) = webrtc::runtime::channel::<()>(1);
    let handler = Arc::new(ClientHandler {
        gather_tx,
        packets: Arc::clone(&packets),
        bytes: Arc::clone(&bytes),
    });

    let mut engine = rtc::peer_connection::configuration::media_engine::MediaEngine::default();
    engine.register_default_codecs().expect("codecs");
    let registry =
        rtc::peer_connection::configuration::interceptor_registry::register_default_interceptors(
            rtc::interceptor::Registry::new(),
            &mut engine,
        )
        .expect("interceptors");
    let config = rtc::peer_connection::configuration::RTCConfigurationBuilder::new().build();
    let pc: Arc<dyn PeerConnection> = Arc::new(
        PeerConnectionBuilder::new()
            .with_configuration(config)
            .with_media_engine(engine)
            .with_interceptor_registry(registry)
            .with_handler(handler)
            .with_runtime(webrtc::runtime::default_runtime().expect("runtime"))
            .with_udp_addrs(vec!["127.0.0.1:0".to_string()])
            .build()
            .await
            .expect("client pc"),
    );

    pc.add_transceiver_from_kind(
        rtc::rtp_transceiver::rtp_sender::RtpCodecKind::Video,
        Some(rtc::rtp_transceiver::RTCRtpTransceiverInit {
            direction: rtc::rtp_transceiver::RTCRtpTransceiverDirection::Recvonly,
            ..Default::default()
        }),
    )
    .await
    .expect("transceiver");

    let offer = pc.create_offer(None).await.expect("create offer");
    pc.set_local_description(offer).await.expect("set local");
    tokio::time::timeout(Duration::from_secs(5), gather_rx.recv())
        .await
        .expect("gather timeout");
    let local = pc.local_description().await.expect("local desc");

    // --- exchange signaling over WS ---
    ws.send(WsMsg::Text(
        serde_json::json!({ "type": "webrtc_offer", "sdp": local.sdp })
            .to_string()
            .into(),
    ))
    .await
    .expect("send offer");

    let answer_sdp = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            match ws.next().await {
                Some(Ok(WsMsg::Text(t))) => {
                    let v: serde_json::Value = serde_json::from_str(&t).unwrap_or_default();
                    if v.get("type").and_then(|x| x.as_str()) == Some("webrtc_answer") {
                        return v["sdp"].as_str().unwrap_or_default().to_string();
                    }
                    if v.get("type").and_then(|x| x.as_str()) == Some("error") {
                        panic!("server error during webrtc handshake: {t}");
                    }
                }
                Some(Ok(_)) => continue, // MJPEG binary frames may interleave
                other => panic!("ws ended during handshake: {other:?}"),
            }
        }
    })
    .await
    .expect("answer within 15s");
    assert!(
        answer_sdp.contains("m=video"),
        "answer has video: {answer_sdp:.200}"
    );

    pc.set_remote_description(
        rtc::peer_connection::sdp::RTCSessionDescription::answer(answer_sdp).expect("parse answer"),
    )
    .await
    .expect("set remote answer");

    // --- RTP must flow ---
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while bytes.load(Ordering::Relaxed) <= 1000 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "no RTP packets received within 20s (bytes={}) server_stats={:?} hub_viewers={}",
            bytes.load(Ordering::Relaxed),
            stats.snapshot(),
            hub_for_assert.viewer_count()
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let npk = packets.load(Ordering::Relaxed);
    let nbytes = bytes.load(Ordering::Relaxed);
    assert!(npk > 0 && nbytes > 1000, "packets={npk} bytes={nbytes}");
    assert!(
        stats.snapshot().webrtc_viewers >= 1,
        "server counted webrtc viewer"
    );

    let _ = pc.close().await;
    drop(_pipeline);
    server_task.abort();
}

/// Phase 2 per-viewer MJPEG quality: two viewers on the same shared
/// pipeline request q10 and q95; their received JPEG sizes must
/// differ substantially (private re-encode from the raw hub).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn per_viewer_mjpeg_quality_changes_frame_size() {
    let h = start_server(None, true, PRESETS[3]).await;

    async fn collect_sizes(url: &str, quality: u8, want: usize) -> Vec<usize> {
        let (mut ws, _) = tokio_tungstenite::connect_async(url)
            .await
            .expect("ws connect");
        // Consume hello first (it may interleave with binary frames).
        let _ = tokio::time::timeout(Duration::from_secs(5), ws.next()).await;
        ws.send(WsMsg::Text(
            serde_json::json!({ "type": "set_quality", "quality": quality })
                .to_string()
                .into(),
        ))
        .await
        .expect("send set_quality");
        let mut sizes = Vec::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        while sizes.len() < want {
            assert!(
                tokio::time::Instant::now() < deadline,
                "only {} frames for q{}",
                sizes.len(),
                quality
            );
            match tokio::time::timeout(Duration::from_secs(5), ws.next()).await {
                Ok(Some(Ok(WsMsg::Binary(b)))) => sizes.push(b.len()),
                Ok(Some(Ok(_))) => continue,
                other => panic!("ws ended collecting q{quality}: {other:?}"),
            }
        }
        sizes
    }

    let (lo, hi) = tokio::join!(
        collect_sizes(&h.ws_url, 10, 8),
        collect_sizes(&h.ws_url, 95, 8),
    );
    let avg = |v: &[usize]| v.iter().sum::<usize>() as f64 / v.len().max(1) as f64;
    let (lo_avg, hi_avg) = (avg(&lo), avg(&hi));
    assert!(
        lo_avg < hi_avg * 0.6,
        "q10 avg {lo_avg:.0}B should be <60% of q95 avg {hi_avg:.0}B (lo={lo:?} hi={hi:?})"
    );
}

/// Phase 2 WebRTC audio+video loopback: synthetic tone audio +
/// synthetic video, client offers both transceivers, both RTP kinds
/// must arrive and the answer must carry m=audio and m=video.
#[cfg(all(feature = "webrtc", feature = "x264"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn webrtc_viewer_receives_audio_and_video() {
    use std::sync::atomic::{AtomicU64, Ordering};
    use webrtc::peer_connection::{
        PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler, RTCIceGatheringState,
    };

    let stats = Arc::new(Stats::new());
    let hub = streamcast::webrtc_hub::WebrtcHub::new(
        tokio::runtime::Handle::current(),
        Arc::clone(&stats),
        true, // audio enabled
    )
    .expect("webrtc hub");
    let state = AppState::new(
        Arc::clone(&stats),
        PRESETS[3],
        None,
        "http://127.0.0.1:0/".into(),
    )
    .with_webrtc(Some(hub));
    let _pipeline = spawn_pipeline(
        state.clone(),
        PRESETS[3],
        SourceKind::Synthetic,
        PipelineOpts {
            audio: streamcast::config::AudioMode::Synthetic,
            encoder: streamcast::config::EncoderKind::Software,
            ..Default::default()
        },
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_task = tokio::spawn(async move {
        axum::serve(listener, build_router(state)).await.unwrap();
    });

    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws"))
        .await
        .expect("ws connect");
    let hello = tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .expect("hello timeout")
        .unwrap()
        .unwrap();
    assert!(
        hello.to_string().contains("\"audio_ready\":true"),
        "hello: {hello}"
    );
    assert!(
        hello.to_string().contains("\"webrtc_ready\":true"),
        "hello: {hello}"
    );

    #[derive(Clone)]
    struct AVHandler {
        gather_tx: webrtc::runtime::Sender<()>,
        audio_bytes: Arc<AtomicU64>,
        video_bytes: Arc<AtomicU64>,
    }
    #[async_trait::async_trait]
    impl PeerConnectionEventHandler for AVHandler {
        async fn on_ice_gathering_state_change(&self, s: RTCIceGatheringState) {
            if s == RTCIceGatheringState::Complete {
                let _ = self.gather_tx.try_send(());
            }
        }
        async fn on_track(&self, track: Arc<dyn webrtc::media_stream::track_remote::TrackRemote>) {
            let counter = match track.kind().await {
                rtc::rtp_transceiver::rtp_sender::RtpCodecKind::Audio => {
                    Arc::clone(&self.audio_bytes)
                }
                _ => Arc::clone(&self.video_bytes),
            };
            tokio::spawn(async move {
                use webrtc::media_stream::track_remote::TrackRemoteEvent;
                while let Some(evt) = track.poll().await {
                    if let TrackRemoteEvent::OnRtpPacket(pkt) = evt {
                        counter.fetch_add(pkt.payload.len() as u64, Ordering::Relaxed);
                    }
                }
            });
        }
    }

    let audio_bytes = Arc::new(AtomicU64::new(0));
    let video_bytes = Arc::new(AtomicU64::new(0));
    let (gather_tx, mut gather_rx) = webrtc::runtime::channel::<()>(1);
    let handler = Arc::new(AVHandler {
        gather_tx,
        audio_bytes: Arc::clone(&audio_bytes),
        video_bytes: Arc::clone(&video_bytes),
    });

    let mut engine = rtc::peer_connection::configuration::media_engine::MediaEngine::default();
    engine.register_default_codecs().expect("codecs");
    let registry =
        rtc::peer_connection::configuration::interceptor_registry::register_default_interceptors(
            rtc::interceptor::Registry::new(),
            &mut engine,
        )
        .expect("interceptors");
    let config = rtc::peer_connection::configuration::RTCConfigurationBuilder::new().build();
    let pc: Arc<dyn PeerConnection> = Arc::new(
        PeerConnectionBuilder::new()
            .with_configuration(config)
            .with_media_engine(engine)
            .with_interceptor_registry(registry)
            .with_handler(handler)
            .with_runtime(webrtc::runtime::default_runtime().expect("runtime"))
            .with_udp_addrs(vec!["127.0.0.1:0".to_string()])
            .build()
            .await
            .expect("client pc"),
    );

    for kind in [
        rtc::rtp_transceiver::rtp_sender::RtpCodecKind::Video,
        rtc::rtp_transceiver::rtp_sender::RtpCodecKind::Audio,
    ] {
        pc.add_transceiver_from_kind(
            kind,
            Some(rtc::rtp_transceiver::RTCRtpTransceiverInit {
                direction: rtc::rtp_transceiver::RTCRtpTransceiverDirection::Recvonly,
                ..Default::default()
            }),
        )
        .await
        .expect("transceiver");
    }

    let offer = pc.create_offer(None).await.expect("create offer");
    pc.set_local_description(offer).await.expect("set local");
    tokio::time::timeout(Duration::from_secs(5), gather_rx.recv())
        .await
        .expect("gather timeout");
    let local = pc.local_description().await.expect("local desc");

    ws.send(WsMsg::Text(
        serde_json::json!({ "type": "webrtc_offer", "sdp": local.sdp })
            .to_string()
            .into(),
    ))
    .await
    .expect("send offer");

    let answer_sdp = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            match ws.next().await {
                Some(Ok(WsMsg::Text(t))) => {
                    let v: serde_json::Value = serde_json::from_str(&t).unwrap_or_default();
                    if v.get("type").and_then(|x| x.as_str()) == Some("webrtc_answer") {
                        return v["sdp"].as_str().unwrap_or_default().to_string();
                    }
                    if v.get("type").and_then(|x| x.as_str()) == Some("error") {
                        panic!("server error during webrtc handshake: {t}");
                    }
                }
                Some(Ok(_)) => continue,
                other => panic!("ws ended during handshake: {other:?}"),
            }
        }
    })
    .await
    .expect("answer within 15s");
    assert!(
        answer_sdp.contains("m=video"),
        "answer video: {answer_sdp:.200}"
    );
    assert!(
        answer_sdp.contains("m=audio"),
        "answer must carry audio: {answer_sdp:.400}"
    );
    assert!(
        answer_sdp.to_lowercase().contains("opus"),
        "answer opus: {answer_sdp:.400}"
    );

    pc.set_remote_description(
        rtc::peer_connection::sdp::RTCSessionDescription::answer(answer_sdp).expect("parse answer"),
    )
    .await
    .expect("set remote answer");

    // Both kinds must flow (tone audio is tiny packets: threshold low
    // for audio, still proves a real RTP audio stream).
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while audio_bytes.load(Ordering::Relaxed) <= 200 || video_bytes.load(Ordering::Relaxed) <= 1000
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "media did not flow: audio={}B video={}B stats={:?}",
            audio_bytes.load(Ordering::Relaxed),
            video_bytes.load(Ordering::Relaxed),
            stats.snapshot()
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert!(
        stats.snapshot().audio_packets > 0,
        "server counted audio packets"
    );
    assert!(stats.snapshot().audio_enabled, "audio marked enabled");

    let _ = pc.close().await;
    drop(_pipeline);
    server_task.abort();
}

/// Phase 3A: hub multicast tap → same-host multicast receiver →
/// reassembled access units. Exercises the full native-transport
/// path (packetize once → pacer → UDP multicast → depacketize)
/// without any WebRTC viewer. Same-host loopback delivery; the
/// test skips gracefully when multicast sockets are unavailable.
#[cfg(all(feature = "webrtc", feature = "multicast"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hub_multicast_loopback_delivers_access_units() {
    use std::net::Ipv4Addr;
    use std::time::Instant;
    use streamcast::config::EncoderKind;
    use streamcast::h264::make_video_encoder;
    use streamcast::receiver::{spawn_receiver, ReceivedUnit};

    let stats = Arc::new(Stats::new());
    let hub =
        streamcast::webrtc_hub::WebrtcHub::new(tokio::runtime::Handle::current(), stats, false)
            .expect("webrtc hub");
    let group = Ipv4Addr::new(239, 192, 77, 77);
    let port = 45_678u16;
    if let Err(e) = hub.start_multicast(
        streamcast::multicast::MulticastConfig { group, port },
        Ipv4Addr::LOCALHOST,
    ) {
        eprintln!("multicast unavailable in this environment, skipping: {e}");
        return;
    }
    assert!(hub.multicast_active());
    let (tx, mut rx) = tokio::sync::mpsc::channel(256);
    let handle = match spawn_receiver(
        &tokio::runtime::Handle::current(),
        group,
        port,
        Ipv4Addr::LOCALHOST,
        tx,
    ) {
        Ok(h) => h,
        Err(e) => {
            eprintln!("multicast receiver unavailable, skipping: {e}");
            return;
        }
    };

    // Software-encode a few synthetic frames and publish them the
    // same way the pipeline does (no WebRTC viewers attached).
    let (enc, note) = make_video_encoder(EncoderKind::Software, 320, 240, 320, 240, 30, 500, false);
    let mut enc = enc.expect("software encoder");
    let _ = note;
    let t0 = Instant::now();
    for i in 0..12u32 {
        let mut rgba = vec![0u8; 320 * 240 * 4];
        for (j, px) in rgba.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let v = ((j as u32) * 7 + i * 131) % 251;
            px[0] = v as u8;
            px[1] = (255 - v) as u8;
            px[2] = ((j / 320) % 251) as u8;
            px[3] = 255;
        }
        let ts = t0 + Duration::from_millis((i * 33) as u64);
        let aus = enc.encode(&rgba, i == 0, ts).expect("encode");
        for (ats, au) in aus {
            hub.publish_access_unit(&au, ats, Duration::from_millis(33));
        }
    }

    // Reassembled AUs must arrive over multicast loopback and
    // contain Annex-B start codes + an SPS NAL (type 7 = 0x67) —
    // sealing the full path packetize → pacer → multicast tap →
    // depacketize. The receiver can join mid-GOP, so accept the
    // SPS in any of the first few AUs and dump prefixes on failure.
    let mut saw_sps = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while tokio::time::Instant::now() < deadline && !saw_sps {
        match tokio::time::timeout(Duration::from_secs(5), rx.recv()).await {
            Ok(Some(ReceivedUnit::VideoAu { annexb, .. })) => {
                assert!(
                    annexb.len() > 20,
                    "AU suspiciously small: {}B",
                    annexb.len()
                );
                assert!(
                    annexb.windows(4).any(|w| w == [0, 0, 0, 1]),
                    "AU must contain Annex-B start codes"
                );
                saw_sps = annexb.windows(5).any(|w| w == [0, 0, 0, 1, 0x67]);
            }
            Ok(Some(ReceivedUnit::AudioOpus { .. })) => continue,
            Ok(None) => panic!("receiver channel closed before any AU"),
            Err(_) => panic!("no multicast AU within timeout (saw_sps={saw_sps})"),
        }
    }
    assert!(saw_sps, "no SPS NAL seen in multicast AUs");
    handle.abort();
}
