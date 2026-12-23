//! LAN discovery via mDNS-SD (RFC 6762/6763): publishers
//! advertise `_streamcast._udp.local.` with TXT records carrying
//! the instance id, multicast destination, and browser URL;
//! viewers browse and learn where to join without any manual
//! address entry. Requires feature `multicast`.
//!
//! On Android the platform blocks multicast reception unless a
//! `WifiManager.MulticastLock` is held — the Android shell holds
//! one while discovery/viewing is active (same lock also covers
//! the stream multicast group). On iOS, receiving mDNS requires
//! the Local Network permission; delivery failures degrade to
//! manual WebRTC URL entry (the GUI always shows the join URL).

use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};
use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const SERVICE_TYPE: &str = "_streamcast._udp.local.";

/// One discovered (or self) publisher.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredStream {
    /// Stable per-process instance id (hex), also in the service
    /// instance name. Used to ignore our own advertisement.
    pub instance_id: String,
    /// Human-readable publisher name (hostname-based).
    pub name: String,
    pub addresses: Vec<Ipv4Addr>,
    pub multicast_ip: Ipv4Addr,
    pub multicast_port: u16,
    /// Browser viewer URL (http://lan-ip:port) when the publisher
    /// also serves WebRTC.
    pub webrtc_url: Option<String>,
}

#[derive(Debug, Clone)]
pub enum DiscoveryEvent {
    Found(DiscoveredStream),
    Removed(String), // instance_id
}

/// This process's stable instance id (random per run).
pub fn instance_id() -> &'static str {
    static ID: OnceLock<String> = OnceLock::new();
    ID.get_or_init(|| {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        let mixed = nanos ^ (std::process::id() as u64).wrapping_mul(0x9E37_79B9);
        format!("{mixed:016x}")
    })
}

/// Hostname for advertisements (env HOSTNAME, else a generic label).
pub fn host_label() -> String {
    std::env::var("HOSTNAME")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "streamcast".to_string())
}

/// Human-readable publisher name, e.g. `myhost-a1b2c3`.
pub fn advertised_name() -> String {
    let id = instance_id();
    format!("{}-{}", host_label(), &id[..6])
}

/// Parse TXT properties (as returned by resolution) into a stream.
pub fn stream_from_txt(
    instance_id: String,
    name: String,
    addresses: Vec<Ipv4Addr>,
    props: &HashMap<String, String>,
) -> Option<DiscoveredStream> {
    let mcast = props.get("mcast")?;
    let (ip_str, port_str) = mcast.rsplit_once(':')?;
    let multicast_ip: Ipv4Addr = ip_str.parse().ok()?;
    let multicast_port: u16 = port_str.parse().ok()?;
    Some(DiscoveredStream {
        instance_id,
        name,
        addresses,
        multicast_ip,
        multicast_port,
        webrtc_url: props.get("webrtc").cloned(),
    })
}

/// Live advertisement handle. Dropping without `unregister` still
/// lets the TTL expire the record; call `unregister` on clean
/// shutdown so peers stop seeing us immediately.
pub struct Advertiser {
    daemon: ServiceDaemon,
    fullname: String,
}

impl Advertiser {
    /// Register this publisher. `lan_ip` is the address browsers
    /// and peers should use; `port` is the service (multicast)
    /// port placed in the SRV record.
    pub fn advertise(
        name: &str,
        multicast_ip: Ipv4Addr,
        multicast_port: u16,
        webrtc_url: Option<&str>,
        lan_ip: Ipv4Addr,
    ) -> Result<Self, String> {
        let daemon =
            ServiceDaemon::new().map_err(|e| format!("mDNS daemon init failed: {e}"))?;
        let host_name = format!("{}.local.", host_label());
        let mut txt: HashMap<String, String> = HashMap::new();
        txt.insert("id".into(), instance_id().to_string());
        txt.insert("name".into(), name.to_string());
        txt.insert(
            "mcast".into(),
            format!("{multicast_ip}:{multicast_port}"),
        );
        txt.insert("v".into(), "1".into());
        if let Some(url) = webrtc_url {
            txt.insert("webrtc".into(), url.to_string());
        }
        let info = ServiceInfo::new(
            SERVICE_TYPE,
            name,
            &host_name,
            lan_ip.to_string().as_str(),
            multicast_port,
            txt,
        )
        .map_err(|e| format!("mDNS service info: {e}"))?;
        daemon
            .register(info)
            .map_err(|e| format!("mDNS register failed: {e}"))?;
        let fullname = format!("{name}.{SERVICE_TYPE}");
        tracing::info!("mDNS advertising '{name}' (mcast {multicast_ip}:{multicast_port})");
        Ok(Self { daemon, fullname })
    }

    /// Withdraw the advertisement and WAIT for the goodbye records
    /// to be sent (unregister is async; without this the process
    /// could exit first and peers keep the stale entry until TTL).
    pub fn unregister(self) {
        match self.daemon.unregister(&self.fullname) {
            Ok(status) => {
                let done = status.recv_timeout(Duration::from_secs(2));
                tracing::debug!(
                    "mDNS advertisement withdrawn ({}, {done:?})",
                    self.fullname
                );
            }
            Err(e) => tracing::debug!("mDNS unregister failed ({}): {e}", self.fullname),
        }
    }

    pub fn fullname(&self) -> &str {
        &self.fullname
    }
}

/// How long a discovered stream may go without a (re-)resolve
/// before we synthesize a removal for it. Graceful exits arrive
/// promptly as goodbye records; this only covers crashes/kills
/// that never withdraw.
///
/// Crucially, mdns-sd does NOT re-emit `ServiceResolved` for a live
/// service on its own, so the browser is re-subscribed every
/// [`REFRESH_EVERY`] (a fresh browse re-resolves everything still
/// alive from the cache/network). Without that refresh the expiry
/// fired on healthy streams at exactly resolve+`STALE_AFTER` and
/// viewers "stopped" every ~2.5 minutes. `STALE_AFTER` must stay
/// well above `REFRESH_EVERY` (two missed refreshes before expiry).
pub const STALE_AFTER: Duration = Duration::from_secs(150);

/// Browser re-subscription period (see [`STALE_AFTER`]).
pub const REFRESH_EVERY: Duration = Duration::from_secs(60);

/// Maps mDNS fullnames to TXT instance ids and tracks last-seen
/// times. Shells key streams by instance id, but `ServiceRemoved`
/// carries only the fullname (e.g.
/// `myhost-a1b2c3._streamcast._udp.local.`) — without this mapping
/// removals never match a tile/entry and exited streams stack up
/// in every shell forever.
#[derive(Default)]
struct DiscoveryTracker {
    fullname_to_id: HashMap<String, String>,
    last_seen: HashMap<String, Instant>,
}

impl DiscoveryTracker {
    fn resolved(&mut self, fullname: String, id: String, now: Instant) {
        self.fullname_to_id.insert(fullname, id.clone());
        self.last_seen.insert(id, now);
    }

    /// Returns the instance id for a removed fullname: the mapped
    /// id when known, else the fullname itself (legacy fallback).
    fn removed(&mut self, fullname: &str) -> String {
        match self.fullname_to_id.remove(fullname) {
            Some(id) => {
                self.last_seen.remove(&id);
                id
            }
            None => fullname.to_string(),
        }
    }

    /// Instance ids unseen for longer than `stale` (removed from
    /// tracking); the caller emits `Removed` for each.
    fn expire(&mut self, now: Instant, stale: Duration) -> Vec<String> {
        let expired: Vec<String> = self
            .last_seen
            .iter()
            .filter(|(_, t)| now.duration_since(**t) > stale)
            .map(|(id, _)| id.clone())
            .collect();
        for id in &expired {
            self.last_seen.remove(id);
        }
        if !expired.is_empty() {
            self.fullname_to_id.retain(|_, id| !expired.contains(id));
        }
        expired
    }
}

/// Browse for publishers on a background thread, forwarding parsed
/// events into the returned std channel. The thread owns the daemon
/// (it re-subscribes periodically to refresh liveness); dropping the
/// channel ends browsing.
pub fn browse() -> Result<
    (
        std::sync::mpsc::Receiver<DiscoveryEvent>,
        std::thread::JoinHandle<()>,
    ),
    String,
> {
    let daemon = ServiceDaemon::new().map_err(|e| format!("mDNS daemon init failed: {e}"))?;
    let events = daemon
        .browse(SERVICE_TYPE)
        .map_err(|e| format!("mDNS browse failed: {e}"))?;
    let (tx, rx) = std::sync::mpsc::channel();
    let handle = std::thread::Builder::new()
        .name("mdns-browse".into())
        .spawn(move || {
            let mut events = events;
            let mut tracker = DiscoveryTracker::default();
            let mut last_refresh = Instant::now();
            loop {
                // 1 s tick even with no mDNS traffic, so the refresh
                // and staleness expiry run for crashed publishers too.
                let ev = match events.recv_timeout(Duration::from_secs(1)) {
                    Ok(ev) => ev,
                    Err(mdns_sd::RecvTimeoutError::Timeout) => {
                        // Re-subscribe periodically: a fresh browse
                        // re-resolves everything still alive (cached
                        // records or fresh answers), refreshing
                        // last-seen; dead services stay silent.
                        if last_refresh.elapsed() >= REFRESH_EVERY {
                            match daemon.browse(SERVICE_TYPE) {
                                Ok(fresh) => {
                                    events = fresh;
                                    last_refresh = Instant::now();
                                }
                                Err(e) => {
                                    tracing::debug!("mDNS re-browse failed: {e}");
                                }
                            }
                        }
                        for id in tracker.expire(Instant::now(), STALE_AFTER) {
                            tracing::debug!("mDNS stream {id} stale (no re-resolve); expiring");
                            if tx.send(DiscoveryEvent::Removed(id)).is_err() {
                                return;
                            }
                        }
                        continue;
                    }
                    Err(mdns_sd::RecvTimeoutError::Disconnected) => break,
                };
                let out = match ev {
                    ServiceEvent::ServiceResolved(resolved) => {
                        let props: HashMap<String, String> = resolved
                            .txt_properties
                            .iter()
                            .map(|p| (p.key().to_string(), p.val_str().to_string()))
                            .collect();
                        let id = props
                            .get("id")
                            .cloned()
                            .unwrap_or_else(|| resolved.get_fullname().to_string());
                        let name = props
                            .get("name")
                            .cloned()
                            .unwrap_or_else(|| resolved.get_fullname().to_string());
                        let addrs: Vec<Ipv4Addr> =
                            resolved.get_addresses_v4().iter().copied().collect();
                        tracker.resolved(
                            resolved.get_fullname().to_string(),
                            id.clone(),
                            Instant::now(),
                        );
                        stream_from_txt(id, name, addrs, &props).map(DiscoveryEvent::Found)
                    }
                    // mdns-sd constructs this as (type_domain,
                    // instance_fullname) in practice, despite the
                    // doc comment's ordering hint: taking the first
                    // field as the fullname meant removals carried
                    // "_streamcast._udp.local." and matched no id.
                    ServiceEvent::ServiceRemoved(_ty, fullname) => {
                        Some(DiscoveryEvent::Removed(tracker.removed(&fullname)))
                    }
                    _ => None,
                };
                if let Some(out) = out {
                    if tx.send(out).is_err() {
                        break;
                    }
                }
            }
        })
        .map_err(|e| format!("spawn browse thread: {e}"))?;
    Ok((rx, handle))
}

/// Is `stream` our own advertisement (same process instance)?
pub fn is_self(stream: &DiscoveredStream) -> bool {
    stream.instance_id == instance_id()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_from_txt_parses_mcast_and_webrtc() {
        let mut props = HashMap::new();
        props.insert("mcast".into(), "239.192.3.44:23456".into());
        props.insert("webrtc".into(), "http://192.168.1.5:8080".into());
        let s = stream_from_txt(
            "abc123".into(),
            "myhost-a1b2c3".into(),
            vec![Ipv4Addr::new(192, 168, 1, 5)],
            &props,
        )
        .unwrap();
        assert_eq!(s.instance_id, "abc123");
        assert_eq!(s.multicast_ip, Ipv4Addr::new(239, 192, 3, 44));
        assert_eq!(s.multicast_port, 23456);
        assert_eq!(s.webrtc_url.as_deref(), Some("http://192.168.1.5:8080"));
    }

    #[test]
    fn stream_from_txt_rejects_missing_mcast() {
        let props = HashMap::new();
        assert!(stream_from_txt("x".into(), "n".into(), vec![], &props).is_none());
        let mut bad = HashMap::new();
        bad.insert("mcast".into(), "not-an-addr".into());
        assert!(stream_from_txt("x".into(), "n".into(), vec![], &bad).is_none());
    }

    #[test]
    fn tracker_maps_removed_fullname_to_instance_id() {
        let mut t = DiscoveryTracker::default();
        let now = Instant::now();
        t.resolved(
            "myhost-a1b2c3._streamcast._udp.local.".into(),
            "a1b2c3deadbeef".into(),
            now,
        );
        // Removal carries only the fullname; shells key by id.
        assert_eq!(
            t.removed("myhost-a1b2c3._streamcast._udp.local."),
            "a1b2c3deadbeef"
        );
        // Unknown fullname falls back to itself.
        assert_eq!(t.removed("unknown._streamcast._udp.local."), "unknown._streamcast._udp.local.");
    }

    #[test]
    fn tracker_expires_stale_but_not_fresh_streams() {
        let mut t = DiscoveryTracker::default();
        let now = Instant::now();
        t.resolved("old._streamcast._udp.local.".into(), "old".into(), now);
        t.resolved(
            "new._streamcast._udp.local.".into(),
            "new".into(),
            now + Duration::from_secs(100),
        );
        let expired = t.expire(now + Duration::from_secs(151), Duration::from_secs(150));
        assert_eq!(expired, vec!["old".to_string()]);
        // Expiry also drops the fullname mapping (no later stale hit).
        assert_eq!(t.removed("old._streamcast._udp.local."), "old._streamcast._udp.local.");
        // Fresh stream still maps correctly afterwards.
        assert_eq!(t.removed("new._streamcast._udp.local."), "new");
    }

    #[test]
    fn instance_id_stable_and_hex() {
        let a = instance_id();
        let b = instance_id();
        assert_eq!(a, b);
        assert_eq!(a.len(), 16);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
    }
}
