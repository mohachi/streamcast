//! Diagnostic: create the `screen` source, capture frames, drop it,
//! then repeat — exercising the stop/start cycle that used to leave
//! black frames and hang. Saves first frame of each cycle to
//! /tmp/opencode/screen-probe-{1,2}.png for visual inspection.
//!
//! Run: cargo run --example screen_probe --release   (pick a monitor
//! in the portal dialog on each cycle)

use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};
use streamcast::config::SourceKind;
use streamcast::source::make_source;

fn mean_luminance(f: &streamcast::pipeline::Frame) -> f64 {
    let n = (f.rgba.len() / 4) as u64;
    if n == 0 {
        return 0.0;
    }
    let sum: u64 = f
        .rgba
        .as_chunks::<4>()
        .0
        .iter()
        .map(|p| (p[0] as u64 + p[1] as u64 + p[2] as u64) / 3)
        .sum();
    sum as f64 / n as f64
}

fn main() {
    for cycle in 1..=2 {
        println!("=== cycle {cycle}: creating source (pick a monitor in the dialog) ===");
        let t0 = Instant::now();
        let (mut src, note) = make_source(
            SourceKind::Screen,
            1280,
            720,
            std::sync::Arc::new(AtomicBool::new(false)),
            true,
        );
        println!(
            "cycle {cycle}: source={} created in {:?}{}",
            src.label(),
            t0.elapsed(),
            note.as_ref()
                .map(|n| format!(" [note: {n}]"))
                .unwrap_or_default()
        );

        let start = Instant::now();
        let mut got = 0u32;
        let mut first_mean = None;
        while got < 10 && start.elapsed() < Duration::from_secs(10) {
            match src.next_frame() {
                Some(f) => {
                    got += 1;
                    if got == 1 {
                        first_mean = Some(mean_luminance(&f));
                        println!(
                            "cycle {cycle}: frame1 {}x{} mean={:.1}",
                            f.width,
                            f.height,
                            first_mean.unwrap()
                        );
                        if let Some(img) =
                            image::RgbaImage::from_raw(f.width, f.height, f.rgba.clone())
                        {
                            let path = format!("/tmp/opencode/screen-probe-{cycle}.png");
                            match image::DynamicImage::ImageRgba8(img).save(&path) {
                                Ok(()) => println!("cycle {cycle}: saved {path}"),
                                Err(e) => println!("cycle {cycle}: save failed: {e}"),
                            }
                        }
                    }
                }
                None => std::thread::sleep(Duration::from_millis(5)),
            }
        }
        println!(
            "cycle {cycle}: {got} frames in {:?} first-mean={:?}",
            start.elapsed(),
            first_mean
        );

        let t0 = Instant::now();
        drop(src);
        println!(
            "cycle {cycle}: source dropped in {:?} (should be < ~2s, not hang)",
            t0.elapsed()
        );
    }
    println!("OK: two create/capture/drop cycles completed");
}
