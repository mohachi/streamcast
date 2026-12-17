//! Embedded browser viewer page (single HTML file, no build step).

pub const INDEX_HTML: &str = include_str!("../web/viewer.html");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn viewer_page_has_player_and_ws_logic() {
        assert!(INDEX_HTML.contains("<title>streamcast"));
        assert!(INDEX_HTML.contains("new WebSocket"));
        assert!(INDEX_HTML.contains("image/jpeg"));
        assert!(INDEX_HTML.contains("requestFullscreen"));
    }

    #[test]
    fn viewer_marks_webrtc_upgrade_point() {
        // Phase-1 WebRTC swaps <img> for <video>; keep the marker so the
        // migration is greppable.
        assert!(INDEX_HTML.contains("screenWE") || INDEX_HTML.contains("WebRTC"));
    }
}
