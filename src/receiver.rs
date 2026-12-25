//! Multicast receiver: joins a publisher's group, depacketizes
//! RTP into access units (H.264) / Opus frames, and hands them to
//! the caller through a bounded channel. Decoding/rendering is a
//! separate layer behind `VideoDecoder` (desktop software decode
//! for Phase 3A; platform decoders — MediaCodec/VideoToolbox —
//! swap in for the mobile shells without changing this transport).

use crate::multicast::{joined_socket, parse_packet, RtpDatagram};
use crate::webrtc_hub::{H264_PAYLOAD_TYPE, OPUS_PAYLOAD_TYPE};
use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::time::Duration;

/// One reassembled media unit from a multicast stream.
#[derive(Debug, Clone)]
pub enum ReceivedUnit {
    /// Complete Annex-B access unit (start codes included).
    VideoAu { annexb: Vec<u8>, rtp_timestamp: u32 },
    /// One Opus packet (20 ms @ 48 kHz).
    AudioOpus { opus: Vec<u8>, rtp_timestamp: u32 },
}

/// A decoded video frame, ready for a UI texture/surface.
#[derive(Debug, Clone)]
pub struct DecodedFrame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// Decoder abstraction: Annex-B AU in, RGBA frame out (None while
/// the decoder warms up / on a dropped reference chain).
pub trait VideoDecoder: Send + 'static {
    fn decode(&mut self, annexb: &[u8]) -> Option<DecodedFrame>;
}

#[derive(Default)]
struct StreamState {
    au: Vec<u8>,
    fu_in_progress: bool,
    last_seq: Option<u16>,
}

/// Stateful H.264/Opus RTP depacketizer for one multicast group.
/// Multiple SSRCs (video + audio, or a colliding publisher) are
/// tracked independently.
#[derive(Default)]
pub struct Reassembler {
    streams: HashMap<u32, StreamState>,
}

impl Reassembler {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed one datagram; returns a completed unit when one ends.
    pub fn push(&mut self, dgram: &RtpDatagram) -> Option<ReceivedUnit> {
        if dgram.payload_type == OPUS_PAYLOAD_TYPE {
            return Some(ReceivedUnit::AudioOpus {
                opus: dgram.payload.clone(),
                rtp_timestamp: dgram.timestamp,
            });
        }
        if dgram.payload_type != H264_PAYLOAD_TYPE {
            return None;
        }
        let st = self.streams.entry(dgram.ssrc).or_default();
        // Sequence-gap detection: a lost packet mid-FU-A corrupts
        // the partial AU — discard it rather than emit garbage.
        if let Some(last) = st.last_seq {
            let gap = dgram.sequence_number.wrapping_sub(last);
            if gap > 1 && st.fu_in_progress {
                st.au.clear();
                st.fu_in_progress = false;
            }
        }
        st.last_seq = Some(dgram.sequence_number);

        let payload = &dgram.payload;
        if payload.is_empty() {
            return None;
        }
        let nal_type = payload[0] & 0x1F;
        match nal_type {
            1..=23 => {
                // Single NAL unit packet.
                st.au.extend_from_slice(&[0, 0, 0, 1]);
                st.au.extend_from_slice(payload);
            }
            24 => {
                // STAP-A: u16be length-prefixed NALs after the header.
                let mut off = 1;
                while off + 2 <= payload.len() {
                    let len = u16::from_be_bytes([payload[off], payload[off + 1]]) as usize;
                    off += 2;
                    if len == 0 || off + len > payload.len() {
                        break;
                    }
                    st.au.extend_from_slice(&[0, 0, 0, 1]);
                    st.au.extend_from_slice(&payload[off..off + len]);
                    off += len;
                }
            }
            28 => {
                // FU-A fragmentation.
                if payload.len() < 2 {
                    return None;
                }
                let fu_header = payload[1];
                let start = fu_header & 0x80 != 0;
                let end = fu_header & 0x40 != 0;
                let fu_type = fu_header & 0x1F;
                if start {
                    // Append to the AU being built (SPS/PPS from an
                    // earlier STAP-A/single packet belong to it);
                    // only a sequence gap (handled above) discards.
                    st.fu_in_progress = true;
                    let reconstructed = (payload[0] & 0xE0) | fu_type;
                    st.au.extend_from_slice(&[0, 0, 0, 1, reconstructed]);
                    st.au.extend_from_slice(&payload[2..]);
                } else if st.fu_in_progress {
                    st.au.extend_from_slice(&payload[2..]);
                } else {
                    return None; // middle/end without a start: dropped by gap logic
                }
                if end {
                    st.fu_in_progress = false;
                }
            }
            _ => return None, // FU-B / STAP-B / MTAP: not produced by our sender
        }

        if dgram.marker && !st.au.is_empty() {
            let annexb = std::mem::take(&mut st.au);
            st.fu_in_progress = false;
            Some(ReceivedUnit::VideoAu {
                annexb,
                rtp_timestamp: dgram.timestamp,
            })
        } else {
            None
        }
    }
}

/// Spawn a receiver session for one multicast stream: joins the
/// group, depacketizes, and forwards completed units into `tx`
/// (bounded; units drop rather than queue when the consumer —
/// e.g. a software decoder — falls behind, preserving liveness).
pub fn spawn_receiver(
    handle: &tokio::runtime::Handle,
    group: Ipv4Addr,
    port: u16,
    interface: Ipv4Addr,
    tx: tokio::sync::mpsc::Sender<ReceivedUnit>,
) -> Result<tokio::task::JoinHandle<()>, String> {
    let sock = joined_socket(group, port, interface)
        .map_err(|e| format!("multicast receiver socket ({group}:{port}): {e}"))?;
    // from_std must run in runtime context (callers may be plain
    // threads, e.g. a probe binary's main or the GUI thread).
    Ok(handle.spawn(async move {
        let sock = match tokio::net::UdpSocket::from_std(sock) {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!("multicast receiver: tokio socket conversion failed: {e}");
                return;
            }
        };
        let mut reasm = Reassembler::new();
        let mut buf = vec![0u8; 2048];
        let mut packets: u64 = 0;
        let mut units: u64 = 0;
        loop {
            let n = match tokio::time::timeout(Duration::from_secs(5), sock.recv(&mut buf)).await {
                Ok(Ok(n)) => n,
                Ok(Err(e)) => {
                    tracing::debug!("multicast receiver recv error: {e}");
                    continue;
                }
                Err(_) => continue, // idle timeout: loop (channel may be gone)
            };
            if tx.is_closed() {
                break;
            }
            let Some(dgram) = parse_packet(&buf[..n]) else {
                continue;
            };
            packets += 1;
            if let Some(unit) = reasm.push(&dgram) {
                units += 1;
                if tx.try_send(unit).is_err() {
                    tracing::debug!(
                        "multicast receiver: consumer channel full/closed, dropping unit"
                    );
                }
            }
            if packets.is_multiple_of(5000) {
                tracing::debug!("multicast receiver {group}:{port}: {packets} pkts, {units} units");
            }
        }
        tracing::debug!(
            "multicast receiver {group}:{port} stopped ({packets} pkts, {units} units)"
        );
    }))
}

/// Shared handle type for receiver sessions (UI shells keep one
/// per viewed stream).
pub type ReceiverHandle = tokio::task::JoinHandle<()>;

/// Convenience: current LAN IPv4 for multicast joining (same
/// heuristic as the join URL).
pub fn lan_interface() -> Ipv4Addr {
    match crate::net::detect_lan_ip() {
        std::net::IpAddr::V4(v4) => v4,
        std::net::IpAddr::V6(_) => Ipv4Addr::UNSPECIFIED,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::multicast::RtpDatagram;

    fn dg(pt: u8, marker: bool, seq: u16, ts: u32, payload: &[u8]) -> RtpDatagram {
        RtpDatagram {
            payload_type: pt,
            marker,
            sequence_number: seq,
            timestamp: ts,
            ssrc: 0x5354_524D,
            payload: payload.to_vec(),
        }
    }

    #[test]
    fn single_nal_au_emits_on_marker() {
        let mut r = Reassembler::new();
        // SPS (7) + PPS (8) single packets then slice (1) with marker.
        assert!(r.push(&dg(102, false, 1, 0, &[0x67, 1, 2, 3])).is_none());
        assert!(r.push(&dg(102, false, 2, 0, &[0x68, 4, 5])).is_none());
        let out = r.push(&dg(102, true, 3, 0, &[0x65, 6, 7, 8, 9])).unwrap();
        match out {
            ReceivedUnit::VideoAu { annexb, .. } => {
                assert_eq!(
                    annexb,
                    vec![
                        0, 0, 0, 1, 0x67, 1, 2, 3, 0, 0, 0, 1, 0x68, 4, 5, 0, 0, 0, 1, 0x65, 6, 7,
                        8, 9
                    ]
                );
            }
            _ => panic!("expected video AU"),
        }
    }

    #[test]
    fn fu_a_reassembles_fragmented_nal() {
        let mut r = Reassembler::new();
        // FU-A for a slice NAL (type 5 => indicator 0x65), 3 fragments.
        let ind = 0x7Cu8; // FU-A indicator: NRI=3, type=28 (fu_type rides in fu_header)
        assert!(r
            .push(&dg(102, false, 1, 100, &[ind, 0x80 | 5, 10, 11]))
            .is_none());
        assert!(r.push(&dg(102, false, 2, 100, &[ind, 5, 12, 13])).is_none());
        let out = r
            .push(&dg(102, true, 3, 100, &[ind, 0x40 | 5, 14]))
            .unwrap();
        match out {
            ReceivedUnit::VideoAu {
                annexb,
                rtp_timestamp,
            } => {
                assert_eq!(rtp_timestamp, 100);
                assert_eq!(annexb, vec![0, 0, 0, 1, 0x65, 10, 11, 12, 13, 14]);
            }
            _ => panic!("expected video AU"),
        }
    }

    #[test]
    fn sequence_gap_discards_partial_fu() {
        let mut r = Reassembler::new();
        let ind = 0x7Cu8; // FU-A indicator: NRI=3, type=28 (fu_type rides in fu_header)
        assert!(r.push(&dg(102, false, 1, 0, &[ind, 0x80 | 5, 1])).is_none());
        // seq jumps 1 -> 5 (loss): partial AU discarded; end fragment alone yields nothing.
        assert!(r.push(&dg(102, true, 5, 0, &[ind, 0x40 | 5, 2])).is_none());
    }

    #[test]
    fn stap_a_unpacks_nals() {
        let mut r = Reassembler::new();
        let mut payload = vec![24u8]; // STAP-A header (type 24)
        payload.extend_from_slice(&2u16.to_be_bytes());
        payload.extend_from_slice(&[0x67, 9]);
        payload.extend_from_slice(&1u16.to_be_bytes());
        payload.push(0x68);
        let out = r.push(&dg(102, true, 1, 0, &payload)).unwrap();
        match out {
            ReceivedUnit::VideoAu { annexb, .. } => {
                assert_eq!(annexb, vec![0, 0, 0, 1, 0x67, 9, 0, 0, 0, 1, 0x68]);
            }
            _ => panic!("expected video AU"),
        }
    }

    #[test]
    fn opus_passes_through_immediately() {
        let mut r = Reassembler::new();
        let out = r.push(&dg(111, false, 1, 480, b"opusdata")).unwrap();
        match out {
            ReceivedUnit::AudioOpus {
                opus,
                rtp_timestamp,
            } => {
                assert_eq!(opus, b"opusdata");
                assert_eq!(rtp_timestamp, 480);
            }
            _ => panic!("expected opus"),
        }
    }

    #[test]
    fn packetized_au_roundtrips_through_marshal_and_reassemble() {
        use crate::multicast::marshal_packet;
        use crate::webrtc_hub::h264_codec;
        use rtc::rtp::packetizer::{new_packetizer, Packetizer};
        use std::time::Instant;

        // Annex-B AU: SPS + PPS + a 5000-byte IDR slice NAL.
        let mut au = Vec::new();
        au.extend_from_slice(&[0, 0, 0, 1, 0x67]);
        au.extend_from_slice(&[0x42u8; 20]);
        au.extend_from_slice(&[0, 0, 0, 1, 0x68]);
        au.extend_from_slice(&[0xEEu8; 5]);
        au.extend_from_slice(&[0, 0, 0, 1, 0x65]);
        au.extend_from_slice(&vec![0xABu8; 5000]);

        let codec = h264_codec();
        let payloader = codec.payloader().unwrap();
        let sequencer: Box<dyn rtc::rtp::sequence::Sequencer> =
            Box::new(rtc::rtp::sequence::new_random_sequencer());
        let mut pk = new_packetizer(
            Instant::now(),
            1200,
            102,
            0x5354_524D,
            payloader,
            sequencer,
            90000,
        );
        let packets = pk
            .packetize(
                Instant::now(),
                &axum::body::Bytes::copy_from_slice(&au),
                3000,
            )
            .unwrap();
        let mut r = Reassembler::new();
        let mut emitted = None;
        for p in &packets {
            let bytes = marshal_packet(p);
            let dgram = crate::multicast::parse_packet(&bytes).expect("parse marshaled packet");
            if let Some(u) = r.push(&dgram) {
                emitted = Some(u);
            }
        }
        match emitted {
            Some(ReceivedUnit::VideoAu { annexb, .. }) => {
                assert_eq!(
                    annexb, au,
                    "reassembled AU must equal the original Annex-B AU"
                );
            }
            other => panic!("expected reassembled AU, got {other:?}"),
        }
    }

    #[test]
    fn unknown_payload_type_ignored() {
        let mut r = Reassembler::new();
        assert!(r.push(&dg(96, true, 1, 0, &[1, 2, 3])).is_none());
    }
}
