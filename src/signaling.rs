//! WebSocket JSON signaling protocol between viewer and host.
//!
//! Binary WS frames carry video (MJPEG today). Text frames carry these
//! JSON messages. WebRTC variants are defined now so the Phase-1 `str0m`
//! transport drops in without a protocol redesign.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientMsg {
    /// Viewer asks for a fresh stats snapshot.
    RequestStats,
    /// Viewer liveness check.
    Ping,
    /// Viewer prefers a JPEG quality (100 = best, bigger frames).
    /// Honoured loosely today; per-viewer quality lands with WebRTC.
    SetQuality {
        quality: u8,
    },
    /// Viewer gives up on WebRTC and wants MJPEG frames again.
    FallbackMjpeg,
    // --- Phase 1 (WebRTC via str0m): reserved, parsed today. ---
    WebrtcOffer {
        sdp: String,
    },
    WebrtcAnswer {
        sdp: String,
    },
    IceCandidate {
        candidate: String,
        /// SDP mid of the m-line this candidate belongs to ("0" video,
        /// "1" audio with Phase-2 audio). Older viewers omit it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sdp_mid: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sdp_mline_index: Option<u16>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMsg {
    Hello {
        viewers: usize,
        width: u32,
        height: u32,
        fps: u32,
        /// Transport in use right now: "mjpeg-ws" | "webrtc".
        transport: String,
        webrtc_ready: bool,
        /// Phase 2: host will negotiate an Opus audio track in the
        /// WebRTC offer/answer (viewers should add an audio
        /// transceiver and unmute on user gesture).
        #[serde(default)]
        audio_ready: bool,
    },
    Stats {
        viewers: usize,
        fps: f64,
        width: u32,
        height: u32,
        bitrate_kbps: u64,
        frames_dropped: u64,
        uptime_secs: u64,
        encode_ms: f64,
        frame_age_ms: f64,
        #[serde(default)]
        audio_packets: u64,
    },
    Pong,
    Error {
        message: String,
    },
    // --- Phase 1 (WebRTC via str0m): reserved. ---
    WebrtcAnswer {
        sdp: String,
    },
    WebrtcIceCandidate {
        candidate: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_msgs_roundtrip() {
        let cases = [
            ClientMsg::RequestStats,
            ClientMsg::Ping,
            ClientMsg::SetQuality { quality: 80 },
            ClientMsg::FallbackMjpeg,
            ClientMsg::WebrtcOffer {
                sdp: "v=0\r\n...".into(),
            },
            ClientMsg::WebrtcAnswer {
                sdp: "v=0\r\n...".into(),
            },
            ClientMsg::IceCandidate {
                candidate: "candidate:1 1 udp".into(),
                sdp_mid: Some("1".into()),
                sdp_mline_index: Some(1),
            },
        ];
        for c in cases {
            let j = serde_json::to_string(&c).unwrap();
            let back: ClientMsg = serde_json::from_str(&j).unwrap();
            assert_eq!(back, c, "roundtrip via {j}");
        }
    }

    #[test]
    fn server_msgs_roundtrip_with_tags() {
        let m = ServerMsg::Hello {
            viewers: 2,
            width: 1280,
            height: 720,
            fps: 30,
            transport: "mjpeg-ws".into(),
            webrtc_ready: false,
            audio_ready: true,
        };
        let j = serde_json::to_string(&m).unwrap();
        assert!(j.contains("\"type\":\"hello\""), "{j}");
        assert_eq!(serde_json::from_str::<ServerMsg>(&j).unwrap(), m);

        let s = ServerMsg::Stats {
            viewers: 1,
            fps: 29.7,
            width: 1280,
            height: 720,
            bitrate_kbps: 2500,
            frames_dropped: 3,
            uptime_secs: 42,
            encode_ms: 12.5,
            frame_age_ms: 40.0,
            audio_packets: 1234,
        };
        let j = serde_json::to_string(&s).unwrap();
        assert_eq!(serde_json::from_str::<ServerMsg>(&j).unwrap(), s);
    }

    #[test]
    fn unknown_client_type_is_rejected_not_panicked() {
        let bad = r#"{"type":"explode"}"#;
        assert!(serde_json::from_str::<ClientMsg>(bad).is_err());
        assert!(serde_json::from_str::<ClientMsg>("not json").is_err());
    }

    #[test]
    fn ice_candidate_without_mid_omits_optional_fields() {
        let m = ClientMsg::IceCandidate {
            candidate: "candidate:1".into(),
            sdp_mid: None,
            sdp_mline_index: None,
        };
        let j = serde_json::to_string(&m).unwrap();
        assert_eq!(j, r#"{"type":"ice_candidate","candidate":"candidate:1"}"#);
        // And the legacy wire form (no mid fields) still parses.
        let back: ClientMsg =
            serde_json::from_str(r#"{"type":"ice_candidate","candidate":"candidate:1"}"#).unwrap();
        assert_eq!(back, m);
    }

    #[test]
    fn webrtc_offer_wire_format_is_stable() {
        let j = serde_json::to_string(&ClientMsg::WebrtcOffer { sdp: "x".into() }).unwrap();
        assert_eq!(j, r#"{"type":"webrtc_offer","sdp":"x"}"#);
    }
}
