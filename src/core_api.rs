//! UI-agnostic core API (Phase 3D): the object every shell
//! (JNI/Android now, egui desktop and Swift/iOS later) drives.
//!
//! Responsibilities: own the tokio runtime + WebRTC hub +
//! stats; accept externally-encoded access units (platform
//! encoders: Android MediaCodec, iOS VideoToolbox) and fan them
//! to WebRTC viewers and the multicast group through the same
//! packetize-once/pacer bus the desktop pipeline uses; run
//! multicast receiver sessions delivered as pull-based units;
//! and mDNS discovery (advertise + browse).
//!
//! Requires features `webrtc` + `multicast`.

use crate::discovery::{self, Advertiser, DiscoveredStream, DiscoveryEvent};
use crate::multicast::MulticastConfig;
use crate::receiver::{spawn_receiver, ReceivedUnit};
use crate::stats::Stats;
use crate::webrtc_hub::WebrtcHub;
use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub struct StreamcastCore {
    runtime: tokio::runtime::Runtime,
    hub: Arc<WebrtcHub>,
    #[allow(dead_code)]
    stats: Arc<Stats>,
    /// Foreign (platform) monotonic ms → std Instant anchor for
    /// pacer due-time math, plus the previous feed timestamp for
    /// per-AU duration derivation.
    feed_anchor: Mutex<Option<(i64, Instant)>>,
    prev_feed_ts: Mutex<Option<i64>>,
    receiver_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// Usage-summary guard for the single-session receiver (dropped
    /// — and logged — by `stop_receive`).
    receiver_usage: Mutex<Option<crate::resource_log::ResourceEvent>>,
    unit_rx: Mutex<Option<tokio::sync::mpsc::Receiver<ReceivedUnit>>>,
    pending_unit: Mutex<Option<ReceivedUnit>>,
    /// Multi-stream sessions (egui grid shell): one receiver per
    /// discovered instance id, pulled non-blockingly via
    /// `poll_unit_for`. The single-session JNI API above is kept
    /// for the Android shell.
    sessions: Mutex<HashMap<String, ReceiveSession>>,
    discovery_rx: Mutex<Option<std::sync::mpsc::Receiver<DiscoveryEvent>>>,
    #[allow(dead_code)]
    browse_thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    advertiser: Mutex<Option<Advertiser>>,
    removed_ids: Mutex<Vec<String>>,
}

impl StreamcastCore {
    /// Create a core with its own multi-thread runtime and hub.
    /// `audio_enabled` controls whether the hub negotiates an
    /// Opus track for browser viewers.
    pub fn new(audio_enabled: bool) -> Self {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("core tokio runtime");
        let stats = Arc::new(Stats::new());
        let hub = WebrtcHub::new(runtime.handle().clone(), Arc::clone(&stats), audio_enabled)
            .expect("webrtc hub");
        Self {
            runtime,
            hub,
            stats,
            feed_anchor: Mutex::new(None),
            prev_feed_ts: Mutex::new(None),
            receiver_task: Mutex::new(None),
            receiver_usage: Mutex::new(None),
            unit_rx: Mutex::new(None),
            pending_unit: Mutex::new(None),
            sessions: Mutex::new(HashMap::new()),
            discovery_rx: Mutex::new(None),
            browse_thread: Mutex::new(None),
            advertiser: Mutex::new(None),
            removed_ids: Mutex::new(Vec::new()),
        }
    }

    pub fn hub(&self) -> &Arc<WebrtcHub> {
        &self.hub
    }

    pub fn runtime_handle(&self) -> &tokio::runtime::Handle {
        self.runtime.handle()
    }

    /// This device's LAN IPv4 (for multicast interface selection).
    pub fn lan_ip() -> Ipv4Addr {
        match crate::net::detect_lan_ip() {
            std::net::IpAddr::V4(v4) => v4,
            std::net::IpAddr::V6(_) => Ipv4Addr::UNSPECIFIED,
        }
    }

    /// Allocate a multicast destination for this publisher.
    pub fn alloc_multicast() -> MulticastConfig {
        MulticastConfig::alloc_random()
    }

    /// Start spraying paced RTP to `cfg` on `interface`.
    pub fn start_publish_multicast(
        &self,
        cfg: MulticastConfig,
        interface: Ipv4Addr,
    ) -> Result<(), String> {
        self.hub.start_multicast(cfg, interface)
    }

    pub fn multicast_active(&self) -> bool {
        self.hub.multicast_active()
    }

    fn map_ts(&self, ts_ms: i64) -> Instant {
        let mut anchor = self.feed_anchor.lock().unwrap();
        match *anchor {
            None => {
                let now = Instant::now();
                *anchor = Some((ts_ms, now));
                now
            }
            Some((base_ts, base_inst)) => {
                let delta = ts_ms.saturating_sub(base_ts);
                if delta >= 0 {
                    base_inst + Duration::from_millis(delta as u64)
                } else {
                    base_inst - Duration::from_millis((-delta) as u64)
                }
            }
        }
    }

    fn feed_duration(&self, ts_ms: i64) -> Duration {
        let mut prev = self.prev_feed_ts.lock().unwrap();
        let dur = match *prev {
            Some(p) => {
                let d = ts_ms.saturating_sub(p);
                if d <= 0 {
                    Duration::from_millis(33)
                } else {
                    Duration::from_millis(d as u64)
                        .clamp(Duration::from_millis(1), Duration::from_millis(250))
                }
            }
            None => Duration::from_millis(33),
        };
        *prev = Some(ts_ms);
        dur
    }

    /// Feed one externally-encoded Annex-B access unit.
    /// `ts_ms` is the platform encoder's monotonic timestamp.
    pub fn feed_video_au(&self, annexb: &[u8], ts_ms: i64) {
        if annexb.is_empty() {
            return;
        }
        let captured = self.map_ts(ts_ms);
        let duration = self.feed_duration(ts_ms);
        self.hub.publish_access_unit(annexb, captured, duration);
    }

    /// Feed one Opus frame (only used when the hub was created
    /// with audio enabled).
    pub fn feed_audio_opus(&self, opus: &[u8], ts_ms: i64) {
        if opus.is_empty() {
            return;
        }
        let captured = self.map_ts(ts_ms);
        self.hub.publish_audio_packet(opus, captured);
    }

    /// Start (or restart) a multicast receiver session.
    pub fn start_receive(
        &self,
        group: Ipv4Addr,
        port: u16,
        interface: Ipv4Addr,
    ) -> Result<(), String> {
        self.stop_receive();
        let (tx, rx) = tokio::sync::mpsc::channel(256);
        let task = spawn_receiver(self.runtime_handle(), group, port, interface, tx)?;
        *self.unit_rx.lock().unwrap() = Some(rx);
        *self.pending_unit.lock().unwrap() = None;
        *self.receiver_task.lock().unwrap() = Some(task);
        *self.receiver_usage.lock().unwrap() =
            Some(crate::resource_log::ResourceEvent::new("watching stream"));
        Ok(())
    }

    pub fn stop_receive(&self) {
        if let Some(t) = self.receiver_task.lock().unwrap().take() {
            t.abort();
        }
        let _ = self.unit_rx.lock().unwrap().take();
        let _ = self.pending_unit.lock().unwrap().take();
        // Dropping the guard emits this session's usage summary.
        let usage = self.receiver_usage.lock().unwrap().take();
        drop(usage);
    }

    /// Blocking-pull the next received unit (call from a worker
    /// thread, never the UI thread). Returns None on timeout.
    /// The unit is stashed internally; retrieve its parts with
    /// `take_pending_*`.
    pub fn next_unit(&self, timeout_ms: i64) -> Option<AppliedUnit> {
        let mut rx_guard = self.unit_rx.lock().unwrap();
        let rx = rx_guard.as_mut()?;
        let unit = self.runtime.block_on(async move {
            tokio::time::timeout(Duration::from_millis(timeout_ms.max(0) as u64), rx.recv())
                .await
                .ok()
                .flatten()
        })?;
        drop(rx_guard);
        let applied = match &unit {
            ReceivedUnit::VideoAu { rtp_timestamp, .. } => AppliedUnit::Video {
                rtp_timestamp: *rtp_timestamp,
            },
            ReceivedUnit::AudioOpus { rtp_timestamp, .. } => AppliedUnit::Audio {
                rtp_timestamp: *rtp_timestamp,
            },
        };
        *self.pending_unit.lock().unwrap() = Some(unit);
        Some(applied)
    }

    /// Start (or restart) a named multi-stream receiver session.
    pub fn start_receive_for(
        &self,
        id: &str,
        group: Ipv4Addr,
        port: u16,
        interface: Ipv4Addr,
    ) -> Result<(), String> {
        self.stop_receive_for(id);
        let (tx, rx) = tokio::sync::mpsc::channel(256);
        let task = spawn_receiver(self.runtime_handle(), group, port, interface, tx)?;
        let usage = crate::resource_log::ResourceEvent::new(format!("watching {id}"));
        self.sessions
            .lock()
            .unwrap()
            .insert(id.to_string(), ReceiveSession { task, rx, usage });
        Ok(())
    }

    pub fn stop_receive_for(&self, id: &str) {
        if let Some(s) = self.sessions.lock().unwrap().remove(id) {
            s.task.abort();
        }
    }

    pub fn is_receiving_for(&self, id: &str) -> bool {
        self.sessions.lock().unwrap().contains_key(id)
    }

    /// Non-blocking pull of one unit from a named session
    /// (UI-thread friendly; call repeatedly per frame).
    pub fn poll_unit_for(&self, id: &str) -> Option<ReceivedUnit> {
        let mut sessions = self.sessions.lock().unwrap();
        let s = sessions.get_mut(id)?;
        s.rx.try_recv().ok()
    }

    /// Take the payload bytes of the unit stashed by `next_unit`.
    pub fn take_pending_bytes(&self) -> Vec<u8> {
        match self.pending_unit.lock().unwrap().take() {
            Some(ReceivedUnit::VideoAu { annexb, .. }) => annexb,
            Some(ReceivedUnit::AudioOpus { opus, .. }) => opus,
            None => Vec::new(),
        }
    }

    /// Start mDNS browsing (idempotent).
    pub fn start_discovery(&self) -> Result<(), String> {
        if self.discovery_rx.lock().unwrap().is_some() {
            return Ok(());
        }
        let (rx, thread) = discovery::browse()?;
        *self.discovery_rx.lock().unwrap() = Some(rx);
        *self.browse_thread.lock().unwrap() = Some(thread);
        Ok(())
    }

    /// Drain pending discovery events: (found streams incl. self,
    /// removed instance ids/fullnames since last poll).
    pub fn poll_discovery(&self) -> (Vec<DiscoveredStream>, Vec<String>) {
        let mut found = Vec::new();
        let mut removed = Vec::new();
        if let Some(rx) = self.discovery_rx.lock().unwrap().as_ref() {
            loop {
                match rx.try_recv() {
                    Ok(DiscoveryEvent::Found(s)) => found.push(s),
                    Ok(DiscoveryEvent::Removed(id)) => removed.push(id),
                    Err(_) => break,
                }
            }
        }
        removed.extend(self.removed_ids.lock().unwrap().drain(..));
        (found, removed)
    }

    /// Advertise this publisher (replaces any prior advertisement).
    pub fn advertise(
        &self,
        name: &str,
        cfg: MulticastConfig,
        webrtc_url: Option<&str>,
        lan_ip: Ipv4Addr,
    ) -> Result<(), String> {
        self.stop_advertise();
        let adv = Advertiser::advertise(name, cfg.group, cfg.port, webrtc_url, lan_ip)?;
        *self.advertiser.lock().unwrap() = Some(adv);
        Ok(())
    }

    pub fn stop_advertise(&self) {
        if let Some(adv) = self.advertiser.lock().unwrap().take() {
            adv.unregister();
        }
    }

    /// Compact JSON stats for shells/logs.
    pub fn stats_json(&self) -> String {
        self.hub.snapshot_stats_json()
    }

    /// This instance's discovery identity.
    pub fn instance_id(&self) -> &'static str {
        discovery::instance_id()
    }

    pub fn advertised_name(&self) -> String {
        discovery::advertised_name()
    }
}

struct ReceiveSession {
    task: tokio::task::JoinHandle<()>,
    rx: tokio::sync::mpsc::Receiver<ReceivedUnit>,
    /// Dropped (with its usage summary) when the session ends.
    #[allow(dead_code)]
    usage: crate::resource_log::ResourceEvent,
}

/// What `next_unit` delivered (payload fetched separately).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppliedUnit {
    Video { rtp_timestamp: u32 },
    Audio { rtp_timestamp: u32 },
}

impl AppliedUnit {
    pub fn is_video(&self) -> bool {
        matches!(self, AppliedUnit::Video { .. })
    }
    pub fn rtp_timestamp(&self) -> u32 {
        match self {
            AppliedUnit::Video { rtp_timestamp } | AppliedUnit::Audio { rtp_timestamp } => {
                *rtp_timestamp
            }
        }
    }
}

/// Helper used by JNI/shells to build poll JSON without serde_json
/// on the hot path. (Kept tiny and allocation-light.)
pub fn discovery_to_json(found: &[DiscoveredStream], removed: &[String]) -> String {
    let mut out = String::from("{\"found\":[");
    for (i, s) in found.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&format!(
            "{{\"id\":\"{}\",\"name\":\"{}\",\"mcast\":\"{}:{}\",\"webrtc\":{},\"self\":{}}}",
            escape_json(&s.instance_id),
            escape_json(&s.name),
            s.multicast_ip,
            s.multicast_port,
            s.webrtc_url
                .as_ref()
                .map(|u| format!("\"{}\"", escape_json(u)))
                .unwrap_or_else(|| "null".into()),
            discovery::is_self(s),
        ));
    }
    out.push_str("],\"removed\":[");
    for (i, id) in removed.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&format!("\"{}\"", escape_json(id)));
    }
    out.push_str("]}");
    out
}

fn escape_json(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// Snapshot helper on the hub (stats fields the shells display).
impl WebrtcHub {
    pub fn snapshot_stats_json(&self) -> String {
        let snap = self.stats().snapshot();
        format!(
            "{{\"viewers\":{},\"audio_packets\":{},\"audio_enabled\":{},\"encoder\":\"{}\",\"multicast_active\":{}}}",
            snap.viewers,
            snap.audio_packets,
            snap.audio_enabled,
            escape_json(&snap.encoder_label),
            self.multicast_active(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovery_json_escapes_and_shapes() {
        let s = DiscoveredStream {
            instance_id: "ab\"c".into(),
            name: "my host".into(),
            addresses: vec![Ipv4Addr::new(192, 168, 1, 2)],
            multicast_ip: Ipv4Addr::new(239, 192, 0, 1),
            multicast_port: 30000,
            webrtc_url: Some("http://192.168.1.2:8080".into()),
        };
        let j = discovery_to_json(&[s], &["gone1".into()]);
        assert!(j.contains(r#""id":"ab\"c""#), "{j}");
        assert!(j.contains("\"mcast\":\"239.192.0.1:30000\""), "{j}");
        assert!(j.contains("\"removed\":[\"gone1\"]"), "{j}");
    }

    #[test]
    fn core_feed_anchor_maps_monotonic_ms() {
        let core = StreamcastCore::new(false);
        let a = core.map_ts(1_000_000);
        let b = core.map_ts(1_000_033);
        assert_eq!(b.duration_since(a), Duration::from_millis(33));
        let dur = core.feed_duration(1_000_033);
        // first explicit duration call after an anchor-only map:
        // prev was None → default 33ms; second call derives from ts.
        assert_eq!(dur, Duration::from_millis(33));
        let dur2 = core.feed_duration(1_000_066);
        assert_eq!(dur2, Duration::from_millis(33));
    }

    #[test]
    fn multi_receive_start_poll_stop() {
        let core = StreamcastCore::new(false);
        let cfg = MulticastConfig::alloc_random();
        assert!(!core.is_receiving_for("peer-a"));
        core.start_receive_for("peer-a", cfg.group, cfg.port, Ipv4Addr::UNSPECIFIED)
            .expect("start_receive_for");
        assert!(core.is_receiving_for("peer-a"));
        // No traffic on this group: poll is a clean None.
        assert!(core.poll_unit_for("peer-a").is_none());
        assert!(core.poll_unit_for("unknown").is_none());
        core.stop_receive_for("peer-a");
        assert!(!core.is_receiving_for("peer-a"));
    }

    #[test]
    fn core_allocates_multicast_in_range() {
        let c = StreamcastCore::alloc_multicast();
        assert_eq!(c.group.octets()[0], 239);
        assert!((192..=195).contains(&c.group.octets()[1]));
    }
}
