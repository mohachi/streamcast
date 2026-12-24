//! Phase 3A probe: browse mDNS for a streamcast publisher, join
//! its multicast group, reassemble access units, and decode one
//! keyframe to PNG via the system ffmpeg (dev-box proof tool;
//! the in-core decoder lands with the desktop/mobile shells).
//!
//! Run a publisher first, e.g.:
//!   streamcast --headless --source synthetic --preset 720p30 --port 8080
//! then:
//!   cargo run --release --example mcast_probe

use std::time::{Duration, Instant};
use streamcast::discovery;
use streamcast::receiver::{spawn_receiver, ReceivedUnit};

fn main() {
    let (rx, _browse_thread) = discovery::browse().expect("browse");
    println!("browsing for {} ...", discovery::SERVICE_TYPE);
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut found = None;
    while Instant::now() < deadline {
        match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(discovery::DiscoveryEvent::Found(s)) => {
                if discovery::is_self(&s) {
                    println!("(ignoring self: {})", s.instance_id);
                    continue;
                }
                println!(
                    "found: name={} id={} mcast={}:{} webrtc={:?} addrs={:?}",
                    s.name,
                    s.instance_id,
                    s.multicast_ip,
                    s.multicast_port,
                    s.webrtc_url,
                    s.addresses
                );
                found = Some(s);
                break;
            }
            Ok(discovery::DiscoveryEvent::Removed(id)) => {
                println!("removed: {id}");
            }
            Err(_) => {}
        }
    }
    let stream = found.expect("no streamcast publisher discovered within 20s");

    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let (tx, mut urx) = tokio::sync::mpsc::channel(256);
    let iface = streamcast::receiver::lan_interface();
    let _session = spawn_receiver(
        rt.handle(),
        stream.multicast_ip,
        stream.multicast_port,
        iface,
        tx,
    )
    .expect("spawn receiver");
    println!(
        "joined {}:{} via iface {} — collecting access units...",
        stream.multicast_ip, stream.multicast_port, iface
    );

    let mut video_aus = 0u64;
    let mut audio_frames = 0u64;
    let mut first_keyframe: Option<Vec<u8>> = None;
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(45) {
        let unit = match rt
            .block_on(async { tokio::time::timeout(Duration::from_millis(500), urx.recv()).await })
        {
            Ok(Some(u)) => u,
            Ok(None) => break,
            Err(_) => continue,
        };
        match unit {
            ReceivedUnit::VideoAu { annexb, .. } => {
                video_aus += 1;
                // Decodable standalone only if it carries an SPS.
                if first_keyframe.is_none() && annexb.windows(5).any(|w| w == [0, 0, 0, 1, 0x67]) {
                    first_keyframe = Some(annexb.clone());
                }
            }
            ReceivedUnit::AudioOpus { .. } => audio_frames += 1,
        }
        if video_aus >= 60 && first_keyframe.is_some() {
            break;
        }
    }
    println!(
        "received {video_aus} video AUs, {audio_frames} opus frames in {:?}",
        start.elapsed()
    );
    let au = first_keyframe.expect("no keyframe-sized AU captured");
    let au_path = "/tmp/opencode/probe-au.h264";
    std::fs::write(au_path, &au).expect("write AU");
    println!("wrote first keyframe AU ({} bytes) to {au_path}", au.len());
    let png_path = "/tmp/opencode/probe-frame.png";
    let status = std::process::Command::new("ffmpeg")
        .args([
            "-y",
            "-v",
            "error",
            "-i",
            au_path,
            "-frames:v",
            "1",
            png_path,
        ])
        .status()
        .expect("run ffmpeg");
    println!("ffmpeg decode status: {status} -> {png_path}");
    if !status.success() {
        std::process::exit(1);
    }
}
