//! LAN multicast transport (Phase 3A): the publisher's already-
//! packetized RTP stream (video H.264 + Opus audio) is sprayed to
//! a per-stream group in 239.192.0.0/14 with TTL=1, so native
//! app instances can view without any signaling or WebRTC stack.
//! The sender taps the hub's paced packet bus — departures are
//! therefore already smoothed on the capture clock, and encoding
//! stays exactly-once regardless of how many transports consume
//! the stream (WebRTC viewers, multicast viewers, or both).
//!
//! Requires feature `multicast`. The sender half additionally
//! needs feature `webrtc` (it consumes `rtc::rtp::Packet`s from
//! the hub); the receiver-side socket helpers are standalone.

use std::net::{Ipv4Addr, SocketAddrV4};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

/// Per-stream multicast destination. The publisher picks one at
/// stream start and advertises it via mDNS discovery; receivers
/// join exactly this group:port.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MulticastConfig {
    pub group: Ipv4Addr,
    pub port: u16,
}

impl MulticastConfig {
    /// Random group in 239.192.0.0/14 (administrative scope) and a
    /// random high port. Collisions across independent publishers
    /// are unlikely and harmless: receivers demux by SSRC and a
    /// colliding stream simply appears as a second publisher on
    /// the same socket (last-join-wins per SSRC in practice).
    pub fn alloc_random() -> Self {
        let seed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0)
            ^ (std::process::id() as u64) << 32;
        // splitmix64
        let mut z = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        let r = z ^ (z >> 31);
        let group = Ipv4Addr::new(
            239,
            192 + (r % 4) as u8,
            (r >> 8) as u8 % 7,
            (r >> 16) as u8,
        );
        // Keep the third octet small-ish by construction above (mod 7
        // is just entropy variety; any value in the /14 is legal).
        let port = 20_000 + (r >> 24) as u16 % 20_000;
        Self { group, port }
    }

    pub fn addr(self) -> SocketAddrV4 {
        SocketAddrV4::new(self.group, self.port)
    }
}

/// One parsed RTP datagram (fixed header + payload). Extensions,
/// CSRC list, and padding are handled for robustness even though
/// our own sender emits none of them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RtpDatagram {
    pub payload_type: u8,
    pub marker: bool,
    pub sequence_number: u16,
    pub timestamp: u32,
    pub ssrc: u32,
    pub payload: Vec<u8>,
}

/// Serialize an RTP packet (no CSRCs/extensions/padding — the
/// shape our packetizer produces) into a single datagram buffer.
#[cfg(feature = "webrtc")]
pub fn marshal_packet(pkt: &rtc::rtp::Packet) -> Vec<u8> {
    let h = &pkt.header;
    let mut buf = Vec::with_capacity(12 + pkt.payload.len());
    // Byte 0: V=2,P=0,X=0,CC=0. Byte 1: marker bit + payload type.
    buf.push(0x80);
    buf.push(if h.marker { 0x80 } else { 0 } | (h.payload_type & 0x7F));
    buf.extend_from_slice(&h.sequence_number.to_be_bytes());
    buf.extend_from_slice(&h.timestamp.to_be_bytes());
    buf.extend_from_slice(&h.ssrc.to_be_bytes());
    buf.extend_from_slice(&pkt.payload);
    buf
}

/// Parse one RTP datagram. Returns None on malformed input.
pub fn parse_packet(data: &[u8]) -> Option<RtpDatagram> {
    if data.len() < 12 {
        return None;
    }
    let b0 = data[0];
    if b0 >> 6 != 2 {
        return None; // version must be 2
    }
    let padding = b0 & 0x20 != 0;
    let extension = b0 & 0x10 != 0;
    let cc = (b0 & 0x0F) as usize;
    let marker = data[1] & 0x80 != 0;
    let payload_type = data[1] & 0x7F;
    let sequence_number = u16::from_be_bytes([data[2], data[3]]);
    let timestamp = u32::from_be_bytes([data[4], data[5], data[6], data[7]]);
    let ssrc = u32::from_be_bytes([data[8], data[9], data[10], data[11]]);
    let mut off = 12 + cc * 4;
    if off > data.len() {
        return None;
    }
    if extension {
        if off + 4 > data.len() {
            return None;
        }
        let ext_words = u16::from_be_bytes([data[off + 2], data[off + 3]]) as usize;
        off += 4 + ext_words * 4;
        if off > data.len() {
            return None;
        }
    }
    let mut end = data.len();
    if padding {
        if end == off {
            return None;
        }
        let pad = data[end - 1] as usize;
        if pad == 0 || pad > end - off {
            return None;
        }
        end -= pad;
    }
    Some(RtpDatagram {
        payload_type,
        marker,
        sequence_number,
        timestamp,
        ssrc,
        payload: data[off..end].to_vec(),
    })
}

/// Build a UDP socket bound for multicast sending on `iface`
/// (0.0.0.0 = default interface). TTL is pinned to 1 (LAN-local).
#[cfg(feature = "webrtc")]
fn sender_socket(interface: Ipv4Addr) -> std::io::Result<std::net::UdpSocket> {
    let socket = socket2::Socket::new(
        socket2::Domain::IPV4,
        socket2::Type::DGRAM,
        Some(socket2::Protocol::UDP),
    )?;
    socket.set_nonblocking(true)?;
    socket.set_multicast_if_v4(&interface)?;
    socket.set_multicast_ttl_v4(1)?;
    // Loopback delivery ON: two instances on the same host (the
    // Phase 3A test setup) must hear each other. Receivers filter
    // out their own stream by instance id at the session layer.
    socket.set_multicast_loop_v4(true)?;
    socket.bind(&socket2::SockAddr::from(SocketAddrV4::new(
        Ipv4Addr::UNSPECIFIED,
        0,
    )))?;
    Ok(std::net::UdpSocket::from(socket))
}

/// Spawn the multicast sender task: consumes paced RTP packets
/// from the hub bus and writes each as one datagram to the group.
/// Send errors drop the packet (debug-logged) — multicast loss is
/// normal and must never stall the pipeline (bounded channel,
/// try_send upstream).
#[cfg(feature = "webrtc")]
pub fn spawn_sender(
    handle: &tokio::runtime::Handle,
    mut rx: tokio::sync::mpsc::Receiver<Arc<rtc::rtp::Packet>>,
    cfg: MulticastConfig,
    interface: Ipv4Addr,
) -> Result<tokio::task::JoinHandle<()>, String> {
    let sock = sender_socket(interface).map_err(|e| format!("multicast sender socket: {e}"))?;
    sock.connect(cfg.addr())
        .map_err(|e| format!("multicast connect {}: {e}", cfg.addr()))?;
    // NOTE: tokio's from_std panics outside runtime context (this
    // is called from the pipeline thread), so convert inside the task.
    Ok(handle.spawn(async move {
        let sock = match tokio::net::UdpSocket::from_std(sock) {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!("multicast sender: tokio socket conversion failed: {e}");
                return;
            }
        };
        let mut sent: u64 = 0;
        let mut dropped: u64 = 0;
        while let Some(pkt) = rx.recv().await {
            let bytes = marshal_packet(&pkt);
            match sock.send(&bytes).await {
                Ok(_) => sent += 1,
                Err(e) => {
                    dropped += 1;
                    if dropped <= 3 || dropped.is_multiple_of(1000) {
                        tracing::debug!("multicast send failed ({dropped} so far): {e}");
                    }
                }
            }
        }
        tracing::debug!("multicast sender stopped ({sent} sent, {dropped} dropped)");
    }))
}

/// Create a UDP socket joined to `group`:`port` on `interface`
/// (plus loopback when possible, for same-host receivers).
/// Used by the receiver sessions in `crate::receiver`.
pub fn joined_socket(
    group: Ipv4Addr,
    port: u16,
    interface: Ipv4Addr,
) -> std::io::Result<std::net::UdpSocket> {
    let socket = socket2::Socket::new(
        socket2::Domain::IPV4,
        socket2::Type::DGRAM,
        Some(socket2::Protocol::UDP),
    )?;
    socket.set_reuse_address(true)?;
    #[cfg(unix)]
    socket.set_reuse_port(true)?;
    // Large receive buffer: 1080p60 keyframe bursts are hundreds
    // of KB sent back-to-back; at the ~208 KB system default the
    // kernel drops the tail whenever the receiver task is busy
    // (e.g. decoding on a weak phone SoC), killing whole AUs.
    // Best-effort: the OS caps this at rmem_max.
    let _ = socket.set_recv_buffer_size(8 * 1024 * 1024);
    socket.bind(&socket2::SockAddr::from(SocketAddrV4::new(
        Ipv4Addr::UNSPECIFIED,
        port,
    )))?;
    socket.join_multicast_v4(&group, &interface)?;
    // Same-host instances: also join via loopback so a publisher
    // and receiver on this machine hear each other. Harmless if
    // the platform rejects it.
    let _ = socket.join_multicast_v4(&group, &Ipv4Addr::LOCALHOST);
    socket.set_nonblocking(true)?;
    Ok(std::net::UdpSocket::from(socket))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alloc_random_in_range() {
        for _ in 0..16 {
            let c = MulticastConfig::alloc_random();
            assert!(c.group.octets()[0] == 239);
            assert!((192..=195).contains(&c.group.octets()[1]), "{c:?}");
            assert!((20_000..40_000).contains(&c.port), "{c:?}");
        }
    }

    #[test]
    fn parse_roundtrips_manual_marshal() {
        // Hand-built datagram: PT=102, marker, seq=0x1234, ts, ssrc, payload.
        let mut d = Vec::new();
        d.push(0x80); // V=2,P=0,X=0,CC=0
        d.push(0x80 | 102); // marker + PT=102
        d.extend_from_slice(&0x1234u16.to_be_bytes());
        d.extend_from_slice(&0xDEAD_BEEFu32.to_be_bytes());
        d.extend_from_slice(&0x5354_524Du32.to_be_bytes());
        d.extend_from_slice(b"payload");
        let p = parse_packet(&d).unwrap();
        assert_eq!(p.payload_type, 102);
        assert!(p.marker);
        assert_eq!(p.sequence_number, 0x1234);
        assert_eq!(p.timestamp, 0xDEAD_BEEF);
        assert_eq!(p.ssrc, 0x5354_524D);
        assert_eq!(p.payload, b"payload");
    }

    #[test]
    fn parse_handles_extension_and_padding() {
        let mut d = Vec::new();
        d.push(0x80 | 0x20 | 0x10); // padding + extension, cc=0
        d.push(111);
        d.extend_from_slice(&7u16.to_be_bytes());
        d.extend_from_slice(&99u32.to_be_bytes());
        d.extend_from_slice(&1u32.to_be_bytes());
        d.extend_from_slice(&0xBEDEu16.to_be_bytes());
        d.extend_from_slice(&1u16.to_be_bytes()); // 1 word of extension
        d.extend_from_slice(&0x0102_0304u32.to_be_bytes());
        d.extend_from_slice(b"opus");
        d.extend_from_slice(&[0, 0, 3]); // 3 padding bytes incl. count
        let p = parse_packet(&d).unwrap();
        assert_eq!(p.payload_type, 111);
        assert_eq!(p.payload, b"opus");
    }

    #[test]
    fn parse_rejects_garbage() {
        assert!(parse_packet(&[]).is_none());
        assert!(parse_packet(&[0u8; 11]).is_none());
        assert!(parse_packet(&[0x00u8; 12]).is_none()); // version 0
    }

    #[test]
    fn alloc_is_fast_and_bounded() {
        let t0 = std::time::Instant::now();
        for _ in 0..1000 {
            let _ = MulticastConfig::alloc_random();
        }
        assert!(t0.elapsed() < std::time::Duration::from_millis(50));
    }
}
