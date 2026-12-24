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

    /// Regression guard: an unbalanced brace in the viewer script
    /// once made the whole page dead ("connecting…" forever, no
    /// console-visible error on a phone). JS can't execute in unit
    /// tests, so scan the <script> body for balanced (), {}, []
    /// while skipping strings and comments.
    #[test]
    fn viewer_script_brackets_are_balanced() {
        let start = INDEX_HTML.find("<script>").expect("script tag");
        let end = INDEX_HTML[start..].find("</script>").expect("script close") + start;
        let js = &INDEX_HTML[start + "<script>".len()..end];
        let b = js.as_bytes();
        let (mut par, mut brk, mut brc) = (0i32, 0i32, 0i32);
        let mut i = 0;
        while i < b.len() {
            match b[i] {
                b'\'' | b'"' | b'`' => {
                    let q = b[i];
                    i += 1;
                    while i < b.len() && b[i] != q {
                        if b[i] == b'\\' {
                            i += 1;
                        }
                        i += 1;
                    }
                }
                b'/' if i + 1 < b.len() && b[i + 1] == b'/' => {
                    while i < b.len() && b[i] != b'\n' {
                        i += 1;
                    }
                    continue;
                }
                b'/' if i + 1 < b.len() && b[i + 1] == b'*' => {
                    i += 2;
                    while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') {
                        i += 1;
                    }
                    i += 1;
                }
                b'(' => par += 1,
                b')' => par -= 1,
                b'[' => brk += 1,
                b']' => brk -= 1,
                b'{' => brc += 1,
                b'}' => brc -= 1,
                _ => {}
            }
            assert!(
                par >= 0 && brk >= 0 && brc >= 0,
                "unbalanced closing bracket near byte {i}"
            );
            i += 1;
        }
        assert_eq!(
            (par, brk, brc),
            (0, 0, 0),
            "viewer script brackets must balance"
        );
    }

    #[test]
    fn viewer_marks_webrtc_upgrade_point() {
        // Phase-1 WebRTC swaps <img> for <video>; keep the marker so the
        // migration is greppable.
        assert!(INDEX_HTML.contains("screenWE") || INDEX_HTML.contains("WebRTC"));
    }
}
