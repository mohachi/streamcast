//! WebRTC fan-out (SFU-style, LAN edition).
//!
//! One H.264 access unit from the pipeline is packetized **once**
//! (rtc H.264 payloader) and the resulting RTP packets are broadcast
//! to per-viewer tasks, each rewriting the SSRC and writing to its
//! own `TrackLocalStaticRTP` on its own PeerConnection (webrtc-rs
//! 0.21 tracks hold a single binding, so per-viewer tracks are the
//! supported fan-out shape — same pattern as webrtc's broadcast
//! example). Encoding happens once regardless of viewer count.
//!
//! Signaling is non-trickle on our side: we wait for ICE gathering to
//! complete (≤3 s) and return a full answer SDP. Browser trickle
//! candidates are accepted via `add_ice_candidate`.
//!
//! Requires feature `webrtc`.

use crate::stats::Stats;
use rtc::interceptor::Registry;
use rtc::media_stream::MediaStreamTrack;
use rtc::peer_connection::configuration::RTCConfigurationBuilder;
use rtc::peer_connection::configuration::interceptor_registry::register_default_interceptors;
use rtc::peer_connection::configuration::media_engine::{MediaEngine, MIME_TYPE_H264};
use rtc::peer_connection::transport::RTCIceCandidateInit;
use rtc::rtp::packetizer::Packetizer;
use rtc::rtp::Packet;
use rtc::rtp_transceiver::rtp_sender::{
    RTCPFeedback, RTCRtpCodec, RTCRtpCodecParameters, RTCRtpCodingParameters,
    RTCRtpEncodingParameters, RtpCodecKind,
};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::broadcast;
use webrtc::media_stream::track_local::static_rtp::TrackLocalStaticRTP;
use webrtc::media_stream::track_local::TrackLocal;
use webrtc::peer_connection::{
    PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler, RTCIceGatheringState,
    RTCPeerConnectionState,
};
use webrtc::rtp_transceiver::RtpSender;
use webrtc::runtime::{channel, default_runtime, Runtime, Sender};

pub const H264_PAYLOAD_TYPE: u8 = 102;
const PUBLISHER_SSRC: u32 = 0x5354_524D; // "STRM"
const PACKET_BROADCAST_CAPACITY: usize = 1024;

pub fn h264_codec() -> RTCRtpCodec {
    RTCRtpCodec {
        mime_type: MIME_TYPE_H264.to_owned(),
        clock_rate: 90000,
        channels: 0,
        sdp_fmtp_line: "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f"
            .to_owned(),
        rtcp_feedback: vec![
            RTCPFeedback { typ: "nack".to_owned(), parameter: String::new() },
            RTCPFeedback { typ: "nack".to_owned(), parameter: "pli".to_owned() },
            RTCPFeedback { typ: "ccm".to_owned(), parameter: "fir".to_owned() },
            RTCPFeedback { typ: "goog-remb".to_owned(), parameter: String::new() },
        ],
    }
}

#[derive(Clone)]
struct ViewerHandler {
    gather_tx: Sender<()>,
}

#[async_trait::async_trait]
impl PeerConnectionEventHandler for ViewerHandler {
    async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
        if state == RTCIceGatheringState::Complete {
            let _ = self.gather_tx.try_send(());
        }
    }
    async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
        if matches!(
            state,
            RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed
        ) {
            tracing::debug!("webrtc viewer pc state: {state:?}");
        }
    }
}

struct ViewerEntry {
    pc: Arc<dyn PeerConnection>,
    task: tokio::task::JoinHandle<()>,
}

pub struct WebrtcHub {
    handle: tokio::runtime::Handle,
    runtime: Arc<dyn Runtime>,
    packetizer: std::sync::Mutex<Box<dyn Packetizer>>,
    packets: broadcast::Sender<Arc<Packet>>,
    viewers: std::sync::Mutex<HashMap<u64, ViewerEntry>>,
    keyframe_requested: AtomicBool,
    ssrc_counter: AtomicU64,
    stats: Arc<Stats>,
}

impl WebrtcHub {
    pub fn new(handle: tokio::runtime::Handle, stats: Arc<Stats>) -> Result<Arc<Self>, String> {
        let runtime = default_runtime().ok_or("webrtc: no runtime feature available")?;
        let payloader = h264_codec()
            .payloader()
            .map_err(|e| format!("h264 payloader: {e}"))?;
        let sequencer: Box<dyn rtc::rtp::sequence::Sequencer> =
            Box::new(rtc::rtp::sequence::new_random_sequencer());
        let packetizer: Box<dyn Packetizer> = Box::new(rtc::rtp::packetizer::new_packetizer(
            Instant::now(),
            1200,
            H264_PAYLOAD_TYPE,
            PUBLISHER_SSRC,
            payloader,
            sequencer,
            90000,
        ));
        let (packets, _) = broadcast::channel(PACKET_BROADCAST_CAPACITY);
        Ok(Arc::new(Self {
            handle,
            runtime,
            packetizer: std::sync::Mutex::new(packetizer),
            packets,
            viewers: std::sync::Mutex::new(HashMap::new()),
            keyframe_requested: AtomicBool::new(true),
            ssrc_counter: AtomicU64::new(1),
            stats,
        }))
    }

    pub fn viewer_count(&self) -> usize {
        self.viewers.lock().unwrap().len()
    }

    pub fn request_keyframe(&self) {
        self.keyframe_requested.store(true, Ordering::Relaxed);
    }
    pub fn take_keyframe_request(&self) -> bool {
        self.keyframe_requested.swap(false, Ordering::Relaxed)
    }

    /// Packetize one Annex-B access unit and broadcast the RTP packets.
    /// Synchronous; called from the pipeline thread.
    pub fn publish_access_unit(&self, annexb: &[u8], timestamp: Instant, duration: Duration) {
        if annexb.is_empty() || self.packets.receiver_count() == 0 {
            return;
        }
        let samples = (duration.as_secs_f64() * 90000.0).max(1.0) as u32;
        let packets = {
            let mut pk = self.packetizer.lock().unwrap();
            match pk.packetize(timestamp, &axum::body::Bytes::copy_from_slice(annexb), samples) {
                Ok(p) => p,
                Err(e) => {
                    tracing::debug!("h264 packetize failed: {e}");
                    return;
                }
            }
        };
        for mut pkt in packets {
            pkt.header.payload_type = H264_PAYLOAD_TYPE;
            let _ = self.packets.send(Arc::new(pkt));
        }
    }

    fn next_ssrc(&self) -> u32 {
        let n = self.ssrc_counter.fetch_add(1, Ordering::Relaxed);
        let time_mix = (std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0))
            >> 17;
        (0x5100_0000u32)
            .wrapping_add((n as u32).wrapping_mul(2654435761))
            .wrapping_add(time_mix as u32)
            .max(1)
    }

    /// Handle a browser offer: create PC, answer (non-trickle, waits
    /// for ICE gathering ≤3 s), start forwarding. Returns answer SDP.
    pub async fn handle_offer(&self, viewer_id: u64, sdp: String) -> Result<String, String> {
        // Re-offer from same viewer: replace old PC.
        if self.viewers.lock().unwrap().contains_key(&viewer_id) {
            self.remove_viewer(viewer_id).await;
        }

        let mut engine = MediaEngine::default();
        engine
            .register_codec(
                RTCRtpCodecParameters {
                    rtp_codec: h264_codec(),
                    payload_type: H264_PAYLOAD_TYPE,
                    ..Default::default()
                },
                RtpCodecKind::Video,
            )
            .map_err(|e| format!("register codec: {e}"))?;
        let registry =
            register_default_interceptors(Registry::new(), &mut engine).map_err(|e| format!("interceptors: {e}"))?;

        let (gather_tx, mut gather_rx) = channel::<()>(1);
        let handler = Arc::new(ViewerHandler { gather_tx });
        let config = RTCConfigurationBuilder::new().build();

        let pc: Arc<dyn PeerConnection> = Arc::new(
            PeerConnectionBuilder::new()
                .with_configuration(config)
                .with_media_engine(engine)
                .with_interceptor_registry(registry)
                .with_handler(handler)
                .with_runtime(Arc::clone(&self.runtime))
                .with_udp_addrs(vec!["0.0.0.0:0".to_string()])
                .build()
                .await
                .map_err(|e| format!("build pc: {e}"))?,
        );

        let ssrc = self.next_ssrc();
        let track = Arc::new(TrackLocalStaticRTP::new(MediaStreamTrack::new(
            "streamcast".to_owned(),
            "streamcast-video".to_owned(),
            "streamcast screen".to_owned(),
            RtpCodecKind::Video,
            vec![RTCRtpEncodingParameters {
                rtp_coding_parameters: RTCRtpCodingParameters {
                    ssrc: Some(ssrc),
                    ..Default::default()
                },
                codec: h264_codec(),
                ..Default::default()
            }],
        )));

        let sender = pc
            .add_track(Arc::clone(&track) as Arc<dyn TrackLocal>)
            .await
            .map_err(|e| format!("add track: {e}"))?;

        let offer = rtc::peer_connection::sdp::RTCSessionDescription::offer(sdp)
            .map_err(|e| format!("parse offer: {e}"))?;
        pc.set_remote_description(offer)
            .await
            .map_err(|e| format!("set remote: {e}"))?;
        let answer = pc.create_answer(None).await.map_err(|e| format!("create answer: {e}"))?;
        pc.set_local_description(answer)
            .await
            .map_err(|e| format!("set local: {e}"))?;

        // Non-trickle answer: wait (briefly) for gathering to finish so
        // the answer SDP carries our candidates.
        let _ = tokio::time::timeout(Duration::from_secs(3), gather_rx.recv()).await;

        let local = pc
            .local_description()
            .await
            .ok_or_else(|| "no local description after answer".to_string())?;

        // The negotiated payload type is per-viewer (it follows the
        // client's offer). Packets must carry it or the sender leg
        // rejects them ("unsupported codec type by this transceiver").
        let negotiated_pt = sender
            .get_parameters()
            .await
            .ok()
            .and_then(|params| {
                params
                    .rtp_parameters
                    .codecs
                    .iter()
                    .find(|c| c.rtp_codec.mime_type.eq_ignore_ascii_case("video/h264"))
                    .map(|c| c.payload_type)
            })
            .unwrap_or(H264_PAYLOAD_TYPE);
        tracing::debug!("viewer {viewer_id} negotiated H264 PT={negotiated_pt}");

        // Forward broadcast packets to this viewer's track.
        let mut rx = self.packets.subscribe();
        let fwd_track = Arc::clone(&track);
        let task = self.handle.spawn(async move {
            loop {
                match rx.recv().await {
                    Ok(pkt) => {
                        let mut p = (*pkt).clone();
                        p.header.ssrc = ssrc;
                        p.header.payload_type = negotiated_pt;
                        if fwd_track.write_rtp(p).await.is_err() {
                            continue; // transient (e.g. not yet bound): keep trying
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        });

        self.viewers
            .lock()
            .unwrap()
            .insert(viewer_id, ViewerEntry { pc, task });
        self.stats.webrtc_viewer_connected();
        self.request_keyframe();
        tracing::info!("webrtc viewer {viewer_id} connected (ssrc {ssrc})");
        Ok(local.sdp)
    }

    pub async fn add_ice_candidate(&self, viewer_id: u64, candidate: String) -> Result<(), String> {
        let pc = {
            let map = self.viewers.lock().unwrap();
            map.get(&viewer_id).map(|e| Arc::clone(&e.pc))
        };
        let Some(pc) = pc else {
            return Err("unknown viewer".into());
        };
        if candidate.trim().is_empty() {
            return Ok(()); // end-of-candidates marker
        }
        pc.add_ice_candidate(RTCIceCandidateInit {
            candidate,
            sdp_mid: Some("0".to_owned()),
            sdp_mline_index: Some(0),
            ..Default::default()
        })
        .await
        .map_err(|e| format!("add_ice_candidate: {e}"))
    }

    pub async fn remove_viewer(&self, viewer_id: u64) {
        let entry = self.viewers.lock().unwrap().remove(&viewer_id);
        if let Some(entry) = entry {
            entry.task.abort();
            let _ = tokio::time::timeout(Duration::from_secs(2), entry.pc.close()).await;
            self.stats.webrtc_viewer_disconnected();
            tracing::debug!("webrtc viewer {viewer_id} removed");
        }
    }
}
