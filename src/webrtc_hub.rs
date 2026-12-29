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

use crate::audio::{FRAME_SAMPLES, SAMPLE_RATE};
use crate::stats::Stats;
use rtc::interceptor::Registry;
use rtc::media_stream::MediaStreamTrack;
use rtc::peer_connection::configuration::interceptor_registry::register_default_interceptors;
use rtc::peer_connection::configuration::media_engine::{
    MediaEngine, MIME_TYPE_H264, MIME_TYPE_OPUS,
};
use rtc::peer_connection::configuration::RTCConfigurationBuilder;
use rtc::peer_connection::transport::RTCIceCandidateInit;
use rtc::rtp::packetizer::Packetizer;
use rtc::rtp::Packet;
use rtc::rtp_transceiver::rtp_sender::{
    RTCPFeedback, RTCRtpCodec, RTCRtpCodecParameters, RTCRtpCodingParameters,
    RTCRtpEncodingParameters, RtpCodecKind,
};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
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
pub const OPUS_PAYLOAD_TYPE: u8 = 111;
const PUBLISHER_SSRC: u32 = 0x5354_524D; // "STRM"
const PACKET_BROADCAST_CAPACITY: usize = 1024;
/// Per-viewer quality (0..100, from `set_quality`) below this value
/// routes that viewer's video through the low tier (half resolution,
/// quarter bitrate, encoded on demand only while someone wants it).
pub const LOW_TIER_MAX_QUALITY: u8 = 60;
/// Default per-viewer quality before any `set_quality`: full tier.
pub const DEFAULT_VIEWER_QUALITY: u8 = 75;

/// Sender pacing (hub level, per tier): packets are released to
/// the broadcast channel at `captured_at + lead` instead of the
/// instant the encoder hands them over. Encoder output arrives
/// in bursts (VAAPI/ffmpeg batching, bursty capture delivery),
/// and bursty arrivals bias Chrome's clock-skew estimator, which
/// shows up as steadily growing behind-live lag (~+1.5 ms/s
/// measured on Ethernet, audio on or off). Pacing on the
/// *absolute* capture clock (each AU's true `captured_at`)
/// spaces departures evenly: a packet arriving early is held up
/// to its due time, a packet already overdue is sent
/// immediately. Absolute (not chained relative to the previous
/// packet's departure) scheduling cannot accumulate phase error
/// — a chained pacer integrates arrival jitter into a
/// random-walking departure phase and was measured (Chrome,
/// 1080p60) to push frames past the jitter buffer into
/// drop/freeze episodes after ~15 s.
///
/// The lead adapts to the measured capture->publish delay
/// (encode trail): `clamp(ewma_delay + slack, MIN, MAX)`. A fixed
/// lead only engages when it exceeds the encode trail, which at
/// 1080p60 VAAPI is already >50 ms.
const PACER_MIN_LEAD: Duration = Duration::from_millis(50);
const PACER_MAX_LEAD: Duration = Duration::from_millis(150);
const PACER_DELAY_SLACK: Duration = Duration::from_millis(30);
const PACER_QUEUE: usize = 4096;

/// Adaptive pacing lead for a measured capture->publish delay.
fn pacer_lead(delay_ewma: Duration) -> Duration {
    (delay_ewma + PACER_DELAY_SLACK).clamp(PACER_MIN_LEAD, PACER_MAX_LEAD)
}

/// One pacer task per tier: drains (packet, captured_at) pairs
/// from the pipeline thread and emits each packet to `out` at its
/// due time. FIFO order is preserved; packets of one AU share a
/// captured_at and go out together. Logs smoothing activity at
/// debug (the burstiness instrumentation): with no batching
/// almost nothing is held; encoder bursts show up as held
/// packets with ms-scale holds.
async fn pacer_loop(
    mut rx: tokio::sync::mpsc::Receiver<(Arc<Packet>, Instant)>,
    out: broadcast::Sender<Arc<Packet>>,
    label: &'static str,
    // Optional multicast tap: paced packets are also forwarded
    // toward the LAN multicast sender (bounded, drop-on-full).
    tap: Option<tokio::sync::mpsc::Sender<Arc<Packet>>>,
) {
    // A/B kill-switch for drift investigations:
    // STREAMCAST_NO_PACER=1 disables pacing entirely.
    let disabled = std::env::var_os("STREAMCAST_NO_PACER").is_some();
    let (mut window_start, mut total, mut held, mut held_ms, mut max_hold_ms) =
        (Instant::now(), 0u64, 0u64, 0u64, 0u64);
    let mut delay_ewma = Duration::ZERO;
    while let Some((pkt, captured_at)) = rx.recv().await {
        total += 1;
        if !disabled {
            let now = Instant::now();
            let publish_delay = now.saturating_duration_since(captured_at);
            delay_ewma = delay_ewma.mul_f64(0.99) + publish_delay.mul_f64(0.01);
            let due = captured_at + pacer_lead(delay_ewma);
            if due > now {
                held += 1;
                let hold_ms = due.duration_since(now).as_millis() as u64;
                held_ms += hold_ms;
                max_hold_ms = max_hold_ms.max(hold_ms);
                tokio::time::sleep(due.duration_since(now)).await;
            }
        }
        let _ = out.send(Arc::clone(&pkt));
        if let Some(tap) = &tap {
            let _ = tap.try_send(pkt);
        }
        if total >= 1024 && window_start.elapsed() >= Duration::from_secs(10) {
            tracing::debug!(
                "hub pacer {label}: {total} pkts/10s, held {:.0}% (avg {:.1}ms, max {max_hold_ms}ms)",
                if total > 0 { held as f64 / total as f64 * 100.0 } else { 0.0 },
                if held > 0 { held_ms as f64 / held as f64 } else { 0.0 },
            );
            window_start = Instant::now();
            total = 0;
            held = 0;
            held_ms = 0;
            max_hold_ms = 0;
        }
    }
}

pub fn h264_codec() -> RTCRtpCodec {
    RTCRtpCodec {
        mime_type: MIME_TYPE_H264.to_owned(),
        clock_rate: 90000,
        channels: 0,
        sdp_fmtp_line: "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f"
            .to_owned(),
        rtcp_feedback: vec![
            RTCPFeedback {
                typ: "nack".to_owned(),
                parameter: String::new(),
            },
            RTCPFeedback {
                typ: "nack".to_owned(),
                parameter: "pli".to_owned(),
            },
            RTCPFeedback {
                typ: "ccm".to_owned(),
                parameter: "fir".to_owned(),
            },
            RTCPFeedback {
                typ: "goog-remb".to_owned(),
                parameter: String::new(),
            },
        ],
    }
}

pub fn opus_codec() -> RTCRtpCodec {
    RTCRtpCodec {
        mime_type: MIME_TYPE_OPUS.to_owned(),
        clock_rate: SAMPLE_RATE,
        channels: crate::audio::CHANNELS as u16,
        sdp_fmtp_line: "minptime=10;useinbandfec=1;stereo=1".to_owned(),
        rtcp_feedback: vec![],
    }
}

fn make_packetizer(
    codec: &RTCRtpCodec,
    payload_type: u8,
    ssrc: u32,
    clock_rate: u32,
) -> Result<Box<dyn Packetizer>, String> {
    let payloader = codec
        .payloader()
        .map_err(|e| format!("{} payloader: {e}", codec.mime_type))?;
    let sequencer: Box<dyn rtc::rtp::sequence::Sequencer> =
        Box::new(rtc::rtp::sequence::new_random_sequencer());
    Ok(Box::new(rtc::rtp::packetizer::new_packetizer(
        Instant::now(),
        1200,
        payload_type,
        ssrc,
        payloader,
        sequencer,
        clock_rate,
    )))
}

/// Payload type this sender negotiated for `mime` (follows the
/// client's offer), or `fallback` when not (yet) negotiable.
async fn negotiated_pt_for(sender: &Arc<dyn RtpSender>, mime: &str, fallback: u8) -> u8 {
    sender
        .get_parameters()
        .await
        .ok()
        .and_then(|params| {
            params
                .rtp_parameters
                .codecs
                .iter()
                .find(|c| c.rtp_codec.mime_type.eq_ignore_ascii_case(mime))
                .map(|c| c.payload_type)
        })
        .unwrap_or(fallback)
}

#[derive(Clone)]
struct ViewerHandler {
    gather_tx: Sender<()>,
    keyframe_requested: Arc<AtomicBool>,
}

#[async_trait::async_trait]
impl PeerConnectionEventHandler for ViewerHandler {
    async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
        if state == RTCIceGatheringState::Complete {
            let _ = self.gather_tx.try_send(());
        }
    }
    async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
        if state == RTCPeerConnectionState::Connected {
            // The pipeline may have published the join IDR before this
            // track was bound (write_rtp failures are dropped), which
            // leaves the viewer staring at P-frames until the next GOP
            // keyframe (~2 s freeze). Force a fresh IDR now that
            // packets can actually flow.
            self.keyframe_requested.store(true, Ordering::Relaxed);
            tracing::debug!("webrtc viewer connected, keyframe requested");
        }
        if matches!(
            state,
            RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed
        ) {
            tracing::debug!("webrtc viewer pc state: {state:?}");
        }
    }
}

/// Sender media-clock watchdog: compares the summed RTP durations
/// being published (the media timeline the receiver sees) against
/// elapsed wall time. A growing positive difference means the
/// sender's timestamps run fast vs wall clock — exactly the
/// signature of the residual ~+1.6 ms/s phone drift at 720p30.
/// Logged every 10 s at debug.
#[derive(Default)]
struct MediaClock {
    started: Option<Instant>,
    media: Duration,
    last_log: Option<Instant>,
}

impl MediaClock {
    fn record(&mut self, duration: Duration, now: Instant, label: &'static str) {
        let started = *self.started.get_or_insert(now);
        self.media += duration;
        let due_log = match self.last_log {
            None => now.duration_since(started) >= Duration::from_secs(10),
            Some(t) => now.duration_since(t) >= Duration::from_secs(10),
        };
        if due_log {
            self.last_log = Some(now);
            let wall = now.duration_since(started);
            let diff_ms = self.media.as_secs_f64() * 1000.0 - wall.as_secs_f64() * 1000.0;
            let skew = if wall.as_secs_f64() > 0.0 {
                diff_ms / wall.as_secs_f64()
            } else {
                0.0
            };
            tracing::debug!(
                "media clock {label}: wall {:.1}s media {:.1}s diff {diff_ms:+.1}ms skew {skew:+.2}ms/s",
                wall.as_secs_f64(),
                self.media.as_secs_f64()
            );
        }
    }
}

struct ViewerEntry {
    pc: Arc<dyn PeerConnection>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    /// This viewer's requested quality 0..100 (60+ = full tier).
    quality: Arc<AtomicU8>,
}

pub struct WebrtcHub {
    handle: tokio::runtime::Handle,
    runtime: Arc<dyn Runtime>,
    packetizer: std::sync::Mutex<Box<dyn Packetizer>>,
    low_packetizer: std::sync::Mutex<Box<dyn Packetizer>>,
    audio_packetizer: std::sync::Mutex<Box<dyn Packetizer>>,
    packets: broadcast::Sender<Arc<Packet>>,
    low_packets: broadcast::Sender<Arc<Packet>>,
    audio_packets: broadcast::Sender<Arc<Packet>>,
    /// Pipeline-thread -> pacer-task queues, carrying each
    /// packet's capture timestamp for absolute-time pacing.
    paced_tx: tokio::sync::mpsc::Sender<(Arc<Packet>, Instant)>,
    low_paced_tx: tokio::sync::mpsc::Sender<(Arc<Packet>, Instant)>,
    audio_paced_tx: tokio::sync::mpsc::Sender<(Arc<Packet>, Instant)>,
    audio_enabled: bool,
    /// Multicast tap queue (paced packets → LAN multicast sender
    /// task). The receiver half is taken once by `start_multicast`.
    #[cfg(feature = "multicast")]
    multicast_rx: std::sync::Mutex<Option<tokio::sync::mpsc::Receiver<Arc<Packet>>>>,
    #[cfg(feature = "multicast")]
    multicast_on: AtomicBool,
    #[cfg(feature = "multicast")]
    multicast_cfg: std::sync::Mutex<Option<crate::multicast::MulticastConfig>>,
    media_clock: std::sync::Mutex<MediaClock>,
    low_media_clock: std::sync::Mutex<MediaClock>,
    viewers: std::sync::Mutex<HashMap<u64, ViewerEntry>>,
    keyframe_requested: Arc<AtomicBool>,
    low_keyframe_requested: AtomicBool,
    ssrc_counter: AtomicU64,
    stats: Arc<Stats>,
}

impl WebrtcHub {
    pub fn new(
        handle: tokio::runtime::Handle,
        stats: Arc<Stats>,
        audio_enabled: bool,
    ) -> Result<Arc<Self>, String> {
        let runtime = default_runtime().ok_or("webrtc: no runtime feature available")?;
        let packetizer = std::sync::Mutex::new(make_packetizer(
            &h264_codec(),
            H264_PAYLOAD_TYPE,
            PUBLISHER_SSRC,
            90000,
        )?);
        let low_packetizer = std::sync::Mutex::new(make_packetizer(
            &h264_codec(),
            H264_PAYLOAD_TYPE,
            PUBLISHER_SSRC,
            90000,
        )?);
        let audio_packetizer = std::sync::Mutex::new(make_packetizer(
            &opus_codec(),
            OPUS_PAYLOAD_TYPE,
            PUBLISHER_SSRC,
            SAMPLE_RATE,
        )?);
        let (packets, _) = broadcast::channel(PACKET_BROADCAST_CAPACITY);
        let (low_packets, _) = broadcast::channel(PACKET_BROADCAST_CAPACITY);
        let (audio_packets, _) = broadcast::channel(PACKET_BROADCAST_CAPACITY);
        // One pacer task per tier, pacing hub departures on the
        // capture clock (see PACER_LEAD). Tasks live until every
        // paced_tx clone drops (hub drop closes the channels).
        // Multicast tap channel (hi + audio pacers feed it; the
        // low tier is a WebRTC-only optimization and is not tapped).
        #[cfg(feature = "multicast")]
        let (multicast_tx, multicast_rx) = tokio::sync::mpsc::channel(PACER_QUEUE);
        #[cfg(feature = "multicast")]
        let hi_tap = Some(multicast_tx.clone());
        #[cfg(feature = "multicast")]
        let audio_tap = Some(multicast_tx.clone());
        #[cfg(not(feature = "multicast"))]
        let (hi_tap, audio_tap) = (None, None);
        let (paced_tx, paced_rx) = tokio::sync::mpsc::channel(PACER_QUEUE);
        handle.spawn(pacer_loop(paced_rx, packets.clone(), "video-hi", hi_tap));
        let (low_paced_tx, low_paced_rx) = tokio::sync::mpsc::channel(PACER_QUEUE);
        handle.spawn(pacer_loop(
            low_paced_rx,
            low_packets.clone(),
            "video-lo",
            None,
        ));
        let (audio_paced_tx, audio_paced_rx) = tokio::sync::mpsc::channel(PACER_QUEUE);
        handle.spawn(pacer_loop(
            audio_paced_rx,
            audio_packets.clone(),
            "audio",
            audio_tap,
        ));
        Ok(Arc::new(Self {
            handle,
            runtime,
            packetizer,
            low_packetizer,
            audio_packetizer,
            packets,
            low_packets,
            audio_packets,
            paced_tx,
            low_paced_tx,
            audio_paced_tx,
            audio_enabled,
            #[cfg(feature = "multicast")]
            multicast_rx: std::sync::Mutex::new(Some(multicast_rx)),
            #[cfg(feature = "multicast")]
            multicast_on: AtomicBool::new(false),
            #[cfg(feature = "multicast")]
            multicast_cfg: std::sync::Mutex::new(None),
            media_clock: std::sync::Mutex::new(MediaClock::default()),
            low_media_clock: std::sync::Mutex::new(MediaClock::default()),
            viewers: std::sync::Mutex::new(HashMap::new()),
            keyframe_requested: Arc::new(AtomicBool::new(true)),
            low_keyframe_requested: AtomicBool::new(true),
            ssrc_counter: AtomicU64::new(1),
            stats,
        }))
    }

    pub fn is_audio_enabled(&self) -> bool {
        self.audio_enabled
    }

    pub fn stats(&self) -> &Arc<Stats> {
        &self.stats
    }

    /// Whether the multicast tap is running (publisher should
    /// encode even with zero WebRTC viewers).
    #[cfg(feature = "multicast")]
    pub fn multicast_active(&self) -> bool {
        self.multicast_on.load(Ordering::Relaxed)
    }

    /// The group:port the multicast tap is spraying to, once
    /// started (shells use this to synthesize a self-preview
    /// tile without relying on same-process mDNS delivery).
    #[cfg(feature = "multicast")]
    pub fn multicast_cfg(&self) -> Option<crate::multicast::MulticastConfig> {
        *self.multicast_cfg.lock().unwrap()
    }

    /// Start spraying paced RTP packets to a multicast group.
    /// Takes the tap receiver exactly once; later calls are no-ops
    /// returning Err. Encoding continues even if opening the
    /// sender socket fails (WebRTC viewers are unaffected) — the
    /// caller logs and carries on without multicast.
    #[cfg(feature = "multicast")]
    pub fn start_multicast(
        &self,
        cfg: crate::multicast::MulticastConfig,
        interface: std::net::Ipv4Addr,
    ) -> Result<(), String> {
        let rx = self
            .multicast_rx
            .lock()
            .unwrap()
            .take()
            .ok_or_else(|| "multicast already started".to_string())?;
        crate::multicast::spawn_sender(&self.handle, rx, cfg, interface)
            .map_err(|e| format!("multicast sender: {e}"))?;
        *self.multicast_cfg.lock().unwrap() = Some(cfg);
        self.multicast_on.store(true, Ordering::Relaxed);
        tracing::info!(
            "multicast publishing to {}:{} (iface {})",
            cfg.group,
            cfg.port,
            interface
        );
        Ok(())
    }

    pub fn viewer_count(&self) -> usize {
        self.viewers.lock().unwrap().len()
    }

    /// Viewers currently on the low tier (pipeline encodes it only
    /// while this is > 0).
    pub fn low_viewer_count(&self) -> usize {
        self.viewers
            .lock()
            .unwrap()
            .values()
            .filter(|e| e.quality.load(Ordering::Relaxed) < LOW_TIER_MAX_QUALITY)
            .count()
    }

    /// Per-viewer quality from `set_quality` (1..100): updates the
    /// tier the forwarder reads and forces keyframes on both tiers
    /// so a mid-stream switch lands on a decodable frame instantly.
    pub fn set_viewer_quality(&self, viewer_id: u64, quality: u8) {
        let q = quality.clamp(1, 100);
        if let Some(entry) = self.viewers.lock().unwrap().get(&viewer_id) {
            entry.quality.store(q, Ordering::Relaxed);
            self.request_keyframe();
            tracing::debug!("viewer {viewer_id} quality -> {q}");
        }
    }

    pub fn request_keyframe(&self) {
        self.keyframe_requested.store(true, Ordering::Relaxed);
        self.low_keyframe_requested.store(true, Ordering::Relaxed);
    }
    pub fn take_keyframe_request(&self) -> bool {
        self.keyframe_requested.swap(false, Ordering::Relaxed)
    }
    pub fn take_low_keyframe_request(&self) -> bool {
        self.low_keyframe_requested.swap(false, Ordering::Relaxed)
    }

    /// Packetize one Annex-B access unit and hand the RTP packets
    /// (with their capture timestamp) to the pacer. Synchronous;
    /// called from the pipeline thread — never blocks (try_send).
    pub fn publish_access_unit(&self, annexb: &[u8], timestamp: Instant, duration: Duration) {
        #[cfg(not(feature = "multicast"))]
        let no_consumers = self.packets.receiver_count() == 0;
        #[cfg(feature = "multicast")]
        let no_consumers = self.packets.receiver_count() == 0 && !self.multicast_active();
        if annexb.is_empty() || no_consumers {
            return;
        }
        let samples = (duration.as_secs_f64() * 90000.0).max(1.0) as u32;
        let packets = {
            let mut pk = self.packetizer.lock().unwrap();
            match pk.packetize(
                timestamp,
                &axum::body::Bytes::copy_from_slice(annexb),
                samples,
            ) {
                Ok(p) => p,
                Err(e) => {
                    tracing::debug!("h264 packetize failed: {e}");
                    return;
                }
            }
        };
        self.media_clock
            .lock()
            .unwrap()
            .record(duration, Instant::now(), "video-hi");
        for mut pkt in packets {
            pkt.header.payload_type = H264_PAYLOAD_TYPE;
            if self.paced_tx.try_send((Arc::new(pkt), timestamp)).is_err() {
                tracing::debug!("h264 pacer queue full/closed: packet dropped");
            }
        }
    }

    /// Packetize one low-tier Annex-B access unit (same shape, its
    /// own packetizer/sequence space).
    pub fn publish_low_access_unit(&self, annexb: &[u8], timestamp: Instant, duration: Duration) {
        if annexb.is_empty() || self.low_packets.receiver_count() == 0 {
            return;
        }
        let samples = (duration.as_secs_f64() * 90000.0).max(1.0) as u32;
        let packets = {
            let mut pk = self.low_packetizer.lock().unwrap();
            match pk.packetize(
                timestamp,
                &axum::body::Bytes::copy_from_slice(annexb),
                samples,
            ) {
                Ok(p) => p,
                Err(e) => {
                    tracing::debug!("h264 low packetize failed: {e}");
                    return;
                }
            }
        };
        self.low_media_clock
            .lock()
            .unwrap()
            .record(duration, Instant::now(), "video-lo");
        for mut pkt in packets {
            pkt.header.payload_type = H264_PAYLOAD_TYPE;
            if self
                .low_paced_tx
                .try_send((Arc::new(pkt), timestamp))
                .is_err()
            {
                tracing::debug!("h264 low pacer queue full/closed: packet dropped");
            }
        }
    }

    /// Packetize one Opus packet (20 ms @48 kHz) and hand it to
    /// the audio pacer. `timestamp` is the publish wall time (the
    /// audio thread encodes in realtime, so this is within ~1 ms
    /// of the block's capture time).
    pub fn publish_audio_packet(&self, opus: &[u8], timestamp: Instant) {
        #[cfg(not(feature = "multicast"))]
        let no_consumers = self.audio_packets.receiver_count() == 0;
        #[cfg(feature = "multicast")]
        let no_consumers = self.audio_packets.receiver_count() == 0 && !self.multicast_active();
        if opus.is_empty() || no_consumers {
            return;
        }
        let packets = {
            let mut pk = self.audio_packetizer.lock().unwrap();
            match pk.packetize(
                timestamp,
                &axum::body::Bytes::copy_from_slice(opus),
                FRAME_SAMPLES as u32,
            ) {
                Ok(p) => p,
                Err(e) => {
                    tracing::debug!("opus packetize failed: {e}");
                    return;
                }
            }
        };
        for mut pkt in packets {
            pkt.header.payload_type = OPUS_PAYLOAD_TYPE;
            if self
                .audio_paced_tx
                .try_send((Arc::new(pkt), timestamp))
                .is_err()
            {
                tracing::debug!("opus pacer queue full/closed: packet dropped");
            }
        }
        self.stats.record_audio_packet(opus.len());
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
        let offer_t0 = Instant::now();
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
                },
                RtpCodecKind::Video,
            )
            .map_err(|e| format!("register codec: {e}"))?;
        if self.audio_enabled {
            engine
                .register_codec(
                    RTCRtpCodecParameters {
                        rtp_codec: opus_codec(),
                        payload_type: OPUS_PAYLOAD_TYPE,
                    },
                    RtpCodecKind::Audio,
                )
                .map_err(|e| format!("register opus codec: {e}"))?;
        }
        let registry = register_default_interceptors(Registry::new(), &mut engine)
            .map_err(|e| format!("interceptors: {e}"))?;

        let (gather_tx, mut gather_rx) = channel::<()>(1);
        let handler = Arc::new(ViewerHandler {
            gather_tx,
            keyframe_requested: Arc::clone(&self.keyframe_requested),
        });
        let config = RTCConfigurationBuilder::new().build();

        let pc: Arc<dyn PeerConnection> = Arc::new(
            PeerConnectionBuilder::new()
                .with_configuration(config)
                .with_media_engine(engine)
                .with_interceptor_registry(registry)
                .with_handler(handler)
                .with_runtime(Arc::clone(&self.runtime))
                // Wildcard expansion skips loopback interfaces, so bind
                // 127.0.0.1 explicitly: same-host viewers (browser on this
                // machine, tests) need a loopback candidate pair, and
                // Windows rejects cross pairs (LAN socket -> 127 dest and
                // vice versa) under its strong-host model. Remote viewers
                // simply ignore the unreachable loopback candidate.
                .with_udp_addrs(vec!["0.0.0.0:0".to_string(), "127.0.0.1:0".to_string()])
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

        // Phase 2 audio track on the SAME stream id, so browsers group
        // audio+video into one MediaStream (single <video> element).
        let (audio_track, audio_sender, audio_ssrc) = if self.audio_enabled {
            let assrc = self.next_ssrc();
            let atrack = Arc::new(TrackLocalStaticRTP::new(MediaStreamTrack::new(
                "streamcast".to_owned(),
                "streamcast-audio".to_owned(),
                "streamcast audio".to_owned(),
                RtpCodecKind::Audio,
                vec![RTCRtpEncodingParameters {
                    rtp_coding_parameters: RTCRtpCodingParameters {
                        ssrc: Some(assrc),
                        ..Default::default()
                    },
                    codec: opus_codec(),
                    ..Default::default()
                }],
            )));
            let asender = pc
                .add_track(Arc::clone(&atrack) as Arc<dyn TrackLocal>)
                .await
                .map_err(|e| format!("add audio track: {e}"))?;
            (Some(atrack), Some(asender), assrc)
        } else {
            (None, None, 0)
        };

        let offer = rtc::peer_connection::sdp::RTCSessionDescription::offer(sdp)
            .map_err(|e| format!("parse offer: {e}"))?;
        pc.set_remote_description(offer)
            .await
            .map_err(|e| format!("set remote: {e}"))?;
        let answer = pc
            .create_answer(None)
            .await
            .map_err(|e| format!("create answer: {e}"))?;
        pc.set_local_description(answer)
            .await
            .map_err(|e| format!("set local: {e}"))?;

        // Non-trickle answer: wait (briefly) for gathering to finish so
        // the answer SDP carries our candidates.
        let gather_t0 = Instant::now();
        let gathered = tokio::time::timeout(Duration::from_secs(3), gather_rx.recv()).await;
        tracing::debug!(
            "viewer {viewer_id} ice gathering wait: {:?} (complete={})",
            gather_t0.elapsed(),
            gathered.is_ok()
        );

        let local = pc
            .local_description()
            .await
            .ok_or_else(|| "no local description after answer".to_string())?;

        // The negotiated payload type is per-viewer (it follows the
        // client's offer). Packets must carry it or the sender leg
        // rejects them ("unsupported codec type by this transceiver").
        let negotiated_pt = negotiated_pt_for(&sender, "video/h264", H264_PAYLOAD_TYPE).await;
        tracing::debug!("viewer {viewer_id} negotiated H264 PT={negotiated_pt}");

        // Per-viewer quality tier, read by the video forwarder on
        // every packet so `set_quality` switches tiers live.
        let quality = Arc::new(AtomicU8::new(DEFAULT_VIEWER_QUALITY));
        let mut tasks = Vec::new();

        // Forward broadcast packets to this viewer's video track,
        // from the high or low channel per current tier.
        {
            let mut rx = self.packets.subscribe();
            let mut low_rx = self.low_packets.subscribe();
            let fwd_track = Arc::clone(&track);
            let fwd_quality = Arc::clone(&quality);
            tasks.push(self.handle.spawn(async move {
                loop {
                    let low = fwd_quality.load(Ordering::Relaxed) < LOW_TIER_MAX_QUALITY;
                    let res = if low {
                        low_rx.recv().await
                    } else {
                        rx.recv().await
                    };
                    match res {
                        Ok(pkt) => {
                            let mut p = (*pkt).clone();
                            p.header.ssrc = ssrc;
                            p.header.payload_type = negotiated_pt;
                            // Retry briefly: packets published before
                            // ICE/DTLS binds the track fail here, and
                            // dropping the join IDR would freeze the
                            // viewer until the next GOP. Retrying keeps
                            // the AU intact; giving up after ~1 s drops
                            // to the normal Lagged path.
                            for _ in 0..200 {
                                match fwd_track.write_rtp(p.clone()).await {
                                    Ok(()) => break,
                                    Err(_) => tokio::time::sleep(Duration::from_millis(5)).await,
                                }
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            }));
        }

        // Audio forwarder (same rewrite pattern, own SSRC/PT).
        if let (Some(atrack), Some(asender)) = (&audio_track, &audio_sender) {
            let audio_pt = negotiated_pt_for(asender, "audio/opus", OPUS_PAYLOAD_TYPE).await;
            tracing::debug!("viewer {viewer_id} negotiated Opus PT={audio_pt}");
            let mut arx = self.audio_packets.subscribe();
            let fwd_atrack = Arc::clone(atrack);
            tasks.push(self.handle.spawn(async move {
                loop {
                    match arx.recv().await {
                        Ok(pkt) => {
                            let mut p = (*pkt).clone();
                            p.header.ssrc = audio_ssrc;
                            p.header.payload_type = audio_pt;
                            for _ in 0..200 {
                                match fwd_atrack.write_rtp(p.clone()).await {
                                    Ok(()) => break,
                                    Err(_) => tokio::time::sleep(Duration::from_millis(5)).await,
                                }
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            }));
        }

        self.viewers
            .lock()
            .unwrap()
            .insert(viewer_id, ViewerEntry { pc, tasks, quality });
        self.stats.webrtc_viewer_connected();
        self.request_keyframe();
        tracing::info!(
            "webrtc viewer {viewer_id} connected (ssrc {ssrc}) offer->answer+setup {:?}",
            offer_t0.elapsed()
        );
        Ok(local.sdp)
    }

    pub async fn add_ice_candidate(
        &self,
        viewer_id: u64,
        candidate: String,
        sdp_mid: Option<String>,
        sdp_mline_index: Option<u16>,
    ) -> Result<(), String> {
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
        // Phase 2: candidates carry their m-line (video "0", audio
        // "1"); legacy viewers that omit both default to video.
        let (mid, idx) = match (sdp_mid, sdp_mline_index) {
            (Some(m), Some(i)) => (Some(m), Some(i)),
            (Some(m), None) => (Some(m), None),
            (None, Some(i)) => (None, Some(i)),
            (None, None) => (Some("0".to_owned()), Some(0)),
        };
        pc.add_ice_candidate(RTCIceCandidateInit {
            candidate,
            sdp_mid: mid,
            sdp_mline_index: idx,
            ..Default::default()
        })
        .await
        .map_err(|e| format!("add_ice_candidate: {e}"))
    }

    pub async fn remove_viewer(&self, viewer_id: u64) {
        let entry = self.viewers.lock().unwrap().remove(&viewer_id);
        if let Some(entry) = entry {
            for task in entry.tasks {
                task.abort();
            }
            let _ = tokio::time::timeout(Duration::from_secs(2), entry.pc.close()).await;
            self.stats.webrtc_viewer_disconnected();
            tracing::debug!("webrtc viewer {viewer_id} removed");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_clock_accumulates_media_ahead_of_wall() {
        let mut mc = MediaClock::default();
        let t0 = Instant::now();
        // 400 frames: media advances 33.4ms/frame, wall 33.3ms/frame.
        for i in 0..400u64 {
            mc.record(
                Duration::from_micros(33_400),
                t0 + Duration::from_micros(33_300 * i),
                "test",
            );
        }
        assert_eq!(mc.media.as_millis(), 400 * 33 + 160); // 13_360ms
        assert_eq!(mc.started, Some(t0));
        assert!(mc.last_log.is_some(), "10s watchdog log should have fired");
    }

    #[test]
    fn pacer_lead_clamps_between_min_and_max() {
        assert_eq!(pacer_lead(Duration::ZERO), PACER_MIN_LEAD);
        assert_eq!(pacer_lead(Duration::from_millis(10)), PACER_MIN_LEAD);
        assert_eq!(
            pacer_lead(Duration::from_millis(40)),
            Duration::from_millis(70)
        );
        assert_eq!(pacer_lead(Duration::from_secs(5)), PACER_MAX_LEAD);
    }

    fn ts_pkt(ts: u32) -> Arc<Packet> {
        Arc::new(Packet {
            header: rtc::rtp::Header {
                timestamp: ts,
                ..Default::default()
            },
            payload: axum::body::Bytes::from_static(b"x"),
        })
    }

    /// Burst input (three frames captured 20 ms apart but handed to
    /// the pacer all at once, as VAAPI batching does) must come out
    /// spaced on the capture schedule (+ lead), in order; an
    /// overdue packet behind them goes out immediately after.
    #[tokio::test]
    async fn pacer_loop_spaces_burst_on_capture_schedule() {
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        let (out, _) = broadcast::channel(16);
        let mut sub = out.subscribe();
        tokio::spawn(pacer_loop(rx, out, "test", None));

        let t0 = Instant::now();
        let send_t0 = Instant::now();
        for (ts, off_ms) in [(0u32, 0u64), (9000, 100), (18000, 200)] {
            tx.send((ts_pkt(ts), t0 + Duration::from_millis(off_ms)))
                .await
                .unwrap();
        }
        // Overdue by far: must not sit in the queue behind its due time.
        tx.send((ts_pkt(90000), t0 - Duration::from_secs(5)))
            .await
            .unwrap();

        let recv_times: Vec<Instant> = {
            let mut v = Vec::new();
            for _ in 0..4 {
                let pkt = tokio::time::timeout(Duration::from_secs(2), sub.recv())
                    .await
                    .expect("paced packet within 2s")
                    .expect("broadcast open");
                assert_eq!(pkt.header.timestamp % 1800, 0);
                v.push(Instant::now());
            }
            v
        };
        // Order preserved (RTP timestamps set above; the 4th is the overdue 90000).
        // First packet held for ~the lead (50ms), then 100ms spacing.
        // Margins are wide: coarse timers and scheduling delays on
        // loaded CI runners (notably Windows) can shift wakeups and
        // receives by tens of ms, collapsing a tighter spacing assert.
        assert!(
            recv_times[0].duration_since(send_t0) >= Duration::from_millis(35),
            "first packet released too early: {:?}",
            recv_times[0].duration_since(send_t0)
        );
        assert!(
            recv_times[1].duration_since(recv_times[0]) >= Duration::from_millis(40),
            "burst not spaced: second packet followed first immediately"
        );
        assert!(
            recv_times[2].duration_since(recv_times[1]) >= Duration::from_millis(40),
            "burst not spaced: third packet followed second immediately"
        );
        assert!(
            recv_times[3].duration_since(recv_times[2]) < Duration::from_millis(80),
            "overdue packet was held instead of sent immediately"
        );
    }

    /// Steady-state packets arriving after their due time pass
    /// through with no added delay beyond processing.
    #[tokio::test]
    async fn pacer_loop_overdue_packets_pass_immediately() {
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        let (out, _) = broadcast::channel(16);
        let mut sub = out.subscribe();
        tokio::spawn(pacer_loop(rx, out, "test", None));

        let t0 = Instant::now() - Duration::from_secs(1);
        let send_t0 = Instant::now();
        for ts in [0u32, 1800, 3600] {
            tx.send((ts_pkt(ts), t0)).await.unwrap();
        }
        for _ in 0..3 {
            tokio::time::timeout(Duration::from_secs(2), sub.recv())
                .await
                .expect("overdue packet within 2s")
                .expect("broadcast open");
        }
        assert!(
            send_t0.elapsed() < Duration::from_millis(100),
            "overdue packets were delayed: {:?}",
            send_t0.elapsed()
        );
    }
}
