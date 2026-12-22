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
use std::time::{SystemTime, UNIX_EPOCH};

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

    pub fn unregister(self) {
        let _ = self.daemon.unregister(&self.fullname);
        tracing::debug!("mDNS advertisement withdrawn ({})", self.fullname);
    }

    pub fn fullname(&self) -> &str {
        &self.fullname
    }
}

/// Browse for publishers on a background thread, forwarding parsed
/// events into the returned std channel. The thread owns a daemon
/// handle clone; dropping the channel ends browsing.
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
            while let Ok(ev) = events.recv() {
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
                        stream_from_txt(id.clone(), name, addrs, &props)
                            .map(DiscoveryEvent::Found)
                    }
                    ServiceEvent::ServiceRemoved(fullname, _ty) => {
                        Some(DiscoveryEvent::Removed(fullname))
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
    fn instance_id_stable_and_hex() {
        let a = instance_id();
        let b = instance_id();
        assert_eq!(a, b);
        assert_eq!(a.len(), 16);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
    }
}
