//! Real Wayland capture: xdg-desktop-portal ScreenCast + PipeWire.
//!
//! Under Wayland there is no silent global frame grab (by design):
//! the portal asks the user to pick a source (a dialog appears — this
//! is the same flow Discord/OBS use on Wayland), hands us a PipeWire
//! remote fd + node id, and we stream frames from that node.
//! Works on Hyprland (xdg-desktop-portal-hyprland), GNOME, KDE, sway.
//!
//! Threading: the PipeWire client (Rc-based, thread-local) runs its
//! main loop on a dedicated thread and copies each frame into a
//! latest-only slot. `next_frame()` (pipeline thread) waits on a
//! condvar and takes the newest frame — stale frames are overwritten,
//! matching the drop-don't-buffer latency rule.

use crate::pipeline::Frame;
use crate::source::FrameSource;
use ashpd::desktop::screencast::Screencast;
use ashpd::desktop::Session;
use std::os::fd::OwnedFd;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// How to turn captured pixels into RGBA.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PxMap {
    pub swap_rb: bool,
    pub force_opaque: bool,
}

/// Map a negotiated SPA video format to a pixel conversion, if supported.
pub fn px_map_for(format_raw: u32) -> Option<PxMap> {
    use pipewire::spa::param::video::VideoFormat as VF;
    let m = |swap_rb: bool, force_opaque: bool| PxMap {
        swap_rb,
        force_opaque,
    };
    if format_raw == VF::BGRA.as_raw() {
        Some(m(true, false))
    } else if format_raw == VF::BGRx.as_raw() {
        Some(m(true, true))
    } else if format_raw == VF::RGBA.as_raw() {
        Some(m(false, false))
    } else if format_raw == VF::RGBx.as_raw() {
        Some(m(false, true))
    } else {
        None
    }
}

/// Convert raw packed rows (with `stride` bytes per row, stride may
/// exceed `width*4`) into tight RGBA. Returns None if `raw` is too short.
pub fn swizzle_to_rgba(
    raw: &[u8],
    width: u32,
    height: u32,
    stride: usize,
    map: PxMap,
) -> Option<Vec<u8>> {
    let w = width as usize;
    let h = height as usize;
    let row_bytes = w * 4;
    if stride < row_bytes {
        return None;
    }
    if raw.len() < stride * h.saturating_sub(1) + row_bytes {
        return None;
    }
    // Fast paths (the previous version pushed per-pixel with
    // `extend_from_slice` plus a second pass for opaque alpha):
    // passthrough is a memcpy, everything else is a u32 SWAR
    // transform (byte masks built with `from_ne_bytes`, so the
    // shifts are correct on any endianness).
    if !map.swap_rb {
        // No byte swap: memcpy rows (fastest measured for opaque
        // too) plus an alpha pass when needed.
        if !map.force_opaque && stride == row_bytes {
            return Some(raw[..row_bytes * h].to_vec());
        }
        let mut out = Vec::with_capacity(row_bytes * h);
        for y in 0..h {
            out.extend_from_slice(&raw[y * stride..y * stride + row_bytes]);
            if map.force_opaque {
                let row = &mut out[y * row_bytes..(y + 1) * row_bytes];
                for px in row.as_chunks_mut::<4>().0 {
                    px[3] = 255;
                }
            }
        }
        return Some(out);
    }
    let m0 = u32::from_ne_bytes([0xFF, 0, 0, 0]);
    let m1 = u32::from_ne_bytes([0, 0xFF, 0, 0]);
    let m2 = u32::from_ne_bytes([0, 0, 0xFF, 0]);
    let m3 = u32::from_ne_bytes([0, 0, 0, 0xFF]);
    let mut out = vec![0u8; row_bytes * h];
    for y in 0..h {
        let src = &raw[y * stride..y * stride + row_bytes];
        let dst = &mut out[y * row_bytes..(y + 1) * row_bytes];
        for (s, d) in src
            .as_chunks::<4>()
            .0
            .iter()
            .zip(dst.as_chunks_mut::<4>().0.iter_mut())
        {
            let px = u32::from_ne_bytes([s[0], s[1], s[2], s[3]]);
            let mut v = if map.swap_rb {
                ((px & m0) << 16) | (px & m1) | ((px & m2) >> 16)
            } else {
                px & (m0 | m1 | m2)
            };
            v |= if map.force_opaque { m3 } else { px & m3 };
            d.copy_from_slice(&v.to_ne_bytes());
        }
    }
    Some(out)
}

#[derive(Default)]
struct Slot {
    frame: Option<Frame>,
    error: Option<String>,
    finished: bool,
}

type SharedSlot = Arc<(Mutex<Slot>, Condvar)>;

#[derive(Debug, Clone, Copy)]
struct Negotiated {
    width: u32,
    height: u32,
    map: PxMap,
}

/// Raw `pw_main_loop*` kept so Drop can quit the loop from any thread
/// (`pw_main_loop_quit` is thread-safe). The pointer is only
/// dereferenced by libpipewire itself.
struct LoopQuitter(*mut pipewire::sys::pw_main_loop);
unsafe impl Send for LoopQuitter {}

pub struct WaylandSource {
    slot: SharedSlot,
    stop: Arc<AtomicBool>,
    quitter: Option<LoopQuitter>,
    thread: Option<std::thread::JoinHandle<()>>,
    // Closed explicitly in Drop (while the shared portal runtime is
    // still alive) so the backend cleans up synchronously and the
    // next session's picker dialog works.
    session: Option<Session<Screencast>>,
}

/// One process-wide runtime for all portal work. Never dropped: the
/// zbus connection persists across stop/start cycles, and every
/// session is explicitly closed while it lives. (Previously each
/// source owned a runtime that dropped *before* its session, leaving
/// zombie portal sessions that blocked the next picker dialog.)
fn portal_runtime() -> &'static tokio::runtime::Runtime {
    static RT: std::sync::OnceLock<tokio::runtime::Runtime> = std::sync::OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("portal tokio runtime")
    })
}

impl WaylandSource {
    /// `cancel` is the pipeline stop flag: if the user stops streaming
    /// while the portal picker dialog is still open, we bail out
    /// instead of blocking the pipeline thread in `block_on` forever
    /// (which froze the app when closing it during/after a stop).
    pub fn new(cancel: Arc<AtomicBool>, show_cursor: bool) -> Result<Self, String> {
        // 1) Portal setup on its own thread (it blocks on the dialog).
        //    We poll the cancel flag instead of blocking with it.
        type SetupResult = Result<(OwnedFd, u32, Session<Screencast>), String>;
        let (tx, rx) = std::sync::mpsc::channel::<SetupResult>();
        let cancel_setup = Arc::clone(&cancel);
        std::thread::Builder::new()
            .name("portal-setup".into())
            .spawn(move || {
                let _ = tx.send(portal_runtime().block_on(setup_portal(cancel_setup, show_cursor)));
            })
            .map_err(|e| format!("spawn portal setup thread: {e}"))?;
        let (fd, node_id, session) = loop {
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(Ok(v)) => break v,
                Ok(Err(e)) => return Err(e),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    if cancel.load(Ordering::Relaxed) {
                        return Err("cancelled (stop pressed while portal dialog open)".to_string());
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    return Err("portal setup thread died".to_string());
                }
            }
        };
        tracing::info!("wayland portal ready (node {node_id}); starting pipewire capture thread");

        // 2) PipeWire loop thread consuming the remote node.
        let slot: SharedSlot = Arc::new((Mutex::new(Slot::default()), Condvar::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (ptr_tx, ptr_rx) = std::sync::mpsc::channel::<usize>();
        let thread_slot = Arc::clone(&slot);
        let thread_stop = Arc::clone(&stop);
        let thread = std::thread::Builder::new()
            .name("pipewire-capture".into())
            .spawn(move || pw_thread_main(fd, node_id, thread_slot, thread_stop, ptr_tx))
            .map_err(|e| format!("spawn pipewire thread: {e}"))?;
        let loop_ptr = ptr_rx.recv_timeout(Duration::from_secs(5)).unwrap_or(0)
            as *mut pipewire::sys::pw_main_loop;

        Ok(Self {
            slot,
            stop,
            quitter: Some(LoopQuitter(loop_ptr)),
            thread: Some(thread),
            session: Some(session),
        })
    }
}

impl FrameSource for WaylandSource {
    fn next_frame(&mut self) -> Option<Frame> {
        self.next_frame_timeout(Duration::from_millis(500))
    }

    fn next_frame_timeout(&mut self, timeout: Duration) -> Option<Frame> {
        let (lock, cvar) = &*self.slot;
        let mut guard = lock.lock().unwrap();
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(f) = guard.frame.take() {
                return Some(f);
            }
            if guard.finished || self.stop.load(Ordering::Relaxed) {
                return None;
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            let wait = Duration::from_millis(50).min(deadline.duration_since(now));
            let (g, _) = cvar.wait_timeout(guard, wait).unwrap();
            guard = g;
        }
    }
    fn label(&self) -> &'static str {
        "wayland-portal"
    }
}

impl Drop for WaylandSource {
    fn drop(&mut self) {
        tracing::debug!("wayland source dropping: stopping pipewire thread");
        self.stop.store(true, Ordering::Relaxed);
        if let Some(q) = self.quitter.take() {
            if !q.0.is_null() {
                unsafe { pipewire::sys::pw_main_loop_quit(q.0) };
            }
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        // Close the portal session explicitly while the shared runtime
        // is alive, so the backend tears it down synchronously and the
        // next Start gets a working picker dialog. (Letting the
        // runtime/connection die first left zombie sessions behind.)
        if let Some(session) = self.session.take() {
            let rt = portal_runtime();
            if tokio::runtime::Handle::try_current().is_ok() {
                // Already inside a runtime (shouldn't happen for this
                // type, but be safe): close detached instead of block_on.
                rt.spawn(async move {
                    let _ = tokio::time::timeout(Duration::from_secs(2), session.close()).await;
                });
            } else {
                rt.block_on(async {
                    let _ = tokio::time::timeout(Duration::from_secs(2), session.close()).await;
                });
            }
            tracing::debug!("portal session closed");
        }
    }
}

/// Portal setup on the shared runtime. Blocks until the user picks a
/// source in the portal dialog. On any failure (including cancel) the
/// session is explicitly closed before returning, so no zombie
/// sessions accumulate across restarts.
async fn setup_portal(
    cancel: Arc<AtomicBool>,
    show_cursor: bool,
) -> Result<(OwnedFd, u32, Session<Screencast>), String> {
    let proxy = Screencast::new()
        .await
        .map_err(|e| format!("no ScreenCast portal: {e}"))?;
    let session = proxy
        .create_session(Default::default())
        .await
        .map_err(|e| format!("create_session: {e}"))?;
    match setup_rest(&proxy, &session, &cancel, show_cursor).await {
        Ok((fd, node_id)) => Ok((fd, node_id, session)),
        Err(e) => {
            let _ = tokio::time::timeout(Duration::from_secs(2), session.close()).await;
            Err(e)
        }
    }
}

async fn setup_rest(
    proxy: &Screencast,
    session: &Session<Screencast>,
    cancel: &AtomicBool,
    show_cursor: bool,
) -> Result<(OwnedFd, u32), String> {
    use ashpd::desktop::screencast::{CursorMode, SelectSourcesOptions, SourceType};
    use ashpd::desktop::PersistMode;

    // Phase 2 cursor toggle: EMBEDDED draws the cursor into frames,
    // HIDDEN excludes it entirely. (METADATA would ship cursor
    // position separately for the viewer to render — not needed here.)
    let cursor_mode = if show_cursor {
        CursorMode::EMBEDDED
    } else {
        CursorMode::HIDDEN
    };
    proxy
        .select_sources(
            session,
            SelectSourcesOptions::default()
                .set_cursor_mode(cursor_mode)
                .set_sources(SourceType::MONITOR)
                .set_multiple(false)
                .set_persist_mode(PersistMode::DoNot),
        )
        .await
        .map_err(|e| format!("select_sources: {e}"))?
        .response()
        .map_err(|e| format!("select_sources response: {e}"))?;
    let started = proxy
        .start(session, None, Default::default())
        .await
        .map_err(|e| format!("start (portal dialog): {e}"))?
        .response()
        .map_err(|e| format!("start response: {e}"))?;
    if cancel.load(Ordering::Relaxed) {
        return Err("cancelled while portal dialog was open".to_string());
    }
    let node_id = started
        .streams()
        .first()
        .map(|s| s.pipe_wire_node_id())
        .ok_or_else(|| "portal returned no streams".to_string())?;
    let fd = proxy
        .open_pipe_wire_remote(session, Default::default())
        .await
        .map_err(|e| format!("open_pipe_wire_remote: {e}"))?;
    tracing::info!("wayland portal session live (pipewire node {node_id})");
    Ok((fd, node_id))
}

fn set_slot_error(slot: &SharedSlot, msg: String) {
    let (lock, cvar) = &**slot;
    let mut g = lock.lock().unwrap();
    g.error = Some(msg);
    g.finished = true;
    drop(g);
    cvar.notify_all();
}

fn pw_thread_main(
    fd: OwnedFd,
    node_id: u32,
    slot: SharedSlot,
    stop: Arc<AtomicBool>,
    ptr_tx: std::sync::mpsc::Sender<usize>,
) {
    if let Err(e) = pw_run(fd, node_id, Arc::clone(&slot), stop, ptr_tx) {
        tracing::error!("pipewire capture failed: {e}");
        set_slot_error(&slot, e);
    }
    tracing::info!("pipewire capture thread exited");
    let (lock, cvar) = &*slot;
    lock.lock().unwrap().finished = true;
    cvar.notify_all();
}

fn pw_run(
    fd: OwnedFd,
    node_id: u32,
    slot: SharedSlot,
    stop: Arc<AtomicBool>,
    ptr_tx: std::sync::mpsc::Sender<usize>,
) -> Result<(), String> {
    use pipewire as pw;
    use pw::properties::properties;
    use pw::spa;

    pw::init();

    let mainloop = pw::main_loop::MainLoopRc::new(None).map_err(|e| format!("mainloop: {e}"))?;
    let _ = ptr_tx.send(mainloop.as_raw_ptr() as usize);
    let context =
        pw::context::ContextRc::new(&mainloop, None).map_err(|e| format!("context: {e}"))?;
    let core = context
        .connect_fd_rc(fd, None)
        .map_err(|e| format!("connect_fd (portal remote): {e}"))?;

    let stream = pw::stream::StreamBox::new(
        &core,
        "streamcast-capture",
        properties! {
            *pw::keys::MEDIA_TYPE => "Video",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Camera",
        },
    )
    .map_err(|e| format!("stream: {e}"))?;

    struct UserData {
        neg: Arc<Mutex<Option<Negotiated>>>,
    }
    let neg: Arc<Mutex<Option<Negotiated>>> = Arc::new(Mutex::new(None));
    let neg_process = Arc::clone(&neg);
    let slot_process = Arc::clone(&slot);
    // Production instrumentation: frames the compositor/PipeWire
    // actually delivers vs frames the pipeline consumes. If
    // production is ~26/s the cap is upstream (portal/compositor);
    // if production is 60/s with many overwrites, the cap is
    // consumption-side. Logged at debug every few seconds.
    let prod_count = Arc::new(AtomicU64::new(0));
    let prod_overwritten = Arc::new(AtomicU64::new(0));
    let prod_swizzle_us = Arc::new(AtomicU64::new(0));
    let prod_last_log = Arc::new(Mutex::new(Instant::now()));
    let prod_count_cb = Arc::clone(&prod_count);
    let prod_overwritten_cb = Arc::clone(&prod_overwritten);
    let prod_swizzle_us_cb = Arc::clone(&prod_swizzle_us);
    let prod_last_log_cb = Arc::clone(&prod_last_log);

    let _listener = stream
        .add_local_listener_with_user_data(UserData { neg: Arc::clone(&neg) })
        .param_changed(|_stream, user_data, id, param| {
            let Some(param) = param else { return };
            if id != pw::spa::param::ParamType::Format.as_raw() {
                return;
            }
            let (media_type, media_subtype) =
                match pw::spa::param::format_utils::parse_format(param) {
                    Ok(v) => v,
                    Err(_) => return,
                };
            if media_type != pw::spa::param::format::MediaType::Video
                || media_subtype != pw::spa::param::format::MediaSubtype::Raw {
                return;
            }
            let mut info = pw::spa::param::video::VideoInfoRaw::default();
            if info.parse(param).is_err() {
                return;
            }
            let Some(map) = px_map_for(info.format().as_raw()) else {
                tracing::warn!(
                    "unsupported pipewire video format {:?} ({}x{}); supported: BGRA/BGRx/RGBA/RGBx",
                    info.format(), info.size().width, info.size().height
                );
                return;
            };
            tracing::info!(
                "pipewire format {:?} {}x{} @ {}/{} fps",
                info.format(), info.size().width, info.size().height,
                info.framerate().num, info.framerate().denom
            );
            *user_data.neg.lock().unwrap() = Some(Negotiated {
                width: info.size().width,
                height: info.size().height,
                map,
            });
        })
        .process(move |stream, _user_data| {
            let Some(neg) = *neg_process.lock().unwrap() else { return };
            let Some(mut buffer) = stream.dequeue_buffer() else { return };
            // Stamp capture time at dequeue, BEFORE the swizzle copy:
            // the copy happens in this callback, so stamping after it
            // shifted/blurred every RTP delta by the copy duration.
            let captured_at = Instant::now();
            // Dropping `buffer` at end of scope queues it back to the stream.
            let datas = buffer.datas_mut();
            if datas.is_empty() {
                return;
            }
            let data = &mut datas[0];
            let chunk = data.chunk();
            let (offset, size, stride) = (chunk.offset() as usize, chunk.size() as usize, chunk.stride());
            let stride = if stride <= 0 {
                (neg.width * 4) as usize
            } else {
                stride as usize
            };
            let Some(raw) = data.data() else {
                // Unmapped (e.g. DMA-BUF) buffer: we requested SHM via
                // MAP_BUFFERS, so this should not normally happen.
                return;
            };
            let Some(end) = offset.checked_add(size) else { return };
            if end > raw.len() {
                return;
            }
            let swizzle_t0 = Instant::now();
            let Some(rgba) = swizzle_to_rgba(&raw[offset..end], neg.width, neg.height, stride, neg.map) else {
                return;
            };
            prod_swizzle_us_cb.fetch_add(swizzle_t0.elapsed().as_micros() as u64, Ordering::Relaxed);
            let frame = Frame {
                width: neg.width,
                height: neg.height,
                rgba,
                captured_at,
            };
            let (lock, cvar) = &*slot_process;
            let mut guard = lock.lock().unwrap();
            if guard.frame.is_some() {
                prod_overwritten_cb.fetch_add(1, Ordering::Relaxed);
            }
            guard.frame = Some(frame); // latest wins; stale overwritten
            drop(guard);
            cvar.notify_all();
            let produced = prod_count_cb.fetch_add(1, Ordering::Relaxed) + 1;
            if produced.is_multiple_of(120) {
                let mut last = prod_last_log_cb.lock().unwrap();
                let elapsed = last.elapsed();
                if elapsed >= Duration::from_secs(5) {
                    let n = prod_count_cb.swap(0, Ordering::Relaxed);
                    let overwritten = prod_overwritten_cb.swap(0, Ordering::Relaxed);
                    let swizzle_us = prod_swizzle_us_cb.swap(0, Ordering::Relaxed);
                    tracing::debug!(
                        "pipewire production: {n} frames in {elapsed:.1?} ({:.1} fps), {overwritten} overwritten unconsumed, avg swizzle {:.2}ms/frame",
                        n as f64 / elapsed.as_secs_f64(),
                        swizzle_us as f64 / n.max(1) as f64 / 1000.0
                    );
                    *last = Instant::now();
                }
            }
        })
        .register()
        .map_err(|e| format!("listener register: {e}"))?;

    // EnumFormat param pod (adapted from pipewire-rs streams example):
    // prefer BGRA, then BGRx/RGBA/RGBx; any size; 0..240 fps.
    use pw::spa::pod::{Pod, Value};
    let obj = pw::spa::pod::object!(
        pw::spa::utils::SpaTypes::ObjectParamFormat,
        pw::spa::param::ParamType::EnumFormat,
        pw::spa::pod::property!(
            pw::spa::param::format::FormatProperties::MediaType,
            Id,
            pw::spa::param::format::MediaType::Video
        ),
        pw::spa::pod::property!(
            pw::spa::param::format::FormatProperties::MediaSubtype,
            Id,
            pw::spa::param::format::MediaSubtype::Raw
        ),
        pw::spa::pod::property!(
            pw::spa::param::format::FormatProperties::VideoFormat,
            Choice,
            Enum,
            Id,
            pw::spa::param::video::VideoFormat::BGRA,
            pw::spa::param::video::VideoFormat::BGRA,
            pw::spa::param::video::VideoFormat::BGRx,
            pw::spa::param::video::VideoFormat::RGBA,
            pw::spa::param::video::VideoFormat::RGBx,
        ),
        pw::spa::pod::property!(
            pw::spa::param::format::FormatProperties::VideoSize,
            Choice,
            Range,
            Rectangle,
            (pw::spa::utils::Rectangle {
                width: 320,
                height: 240
            }),
            (pw::spa::utils::Rectangle {
                width: 1,
                height: 1
            }),
            (pw::spa::utils::Rectangle {
                width: 8192,
                height: 8192
            })
        ),
        pw::spa::pod::property!(
            pw::spa::param::format::FormatProperties::VideoFramerate,
            Choice,
            Range,
            Fraction,
            (pw::spa::utils::Fraction { num: 60, denom: 1 }),
            (pw::spa::utils::Fraction { num: 0, denom: 1 }),
            (pw::spa::utils::Fraction { num: 240, denom: 1 })
        ),
    );
    let values: Vec<u8> = pw::spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &Value::Object(obj),
    )
    .map_err(|e| format!("serialize format pod: {e}"))?
    .0
    .into_inner();
    let mut params = [Pod::from_bytes(&values).ok_or("pod bytes invalid")?];

    stream
        .connect(
            spa::utils::Direction::Input,
            Some(node_id),
            pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
            &mut params,
        )
        .map_err(|e| format!("stream connect to node {node_id}: {e}"))?;

    // Reliable quit: `pw_main_loop_quit` from another thread does not
    // wake a loop blocked in ppoll with no pending events (static
    // desktop = no frames = no events), which previously left this
    // thread (and its portal session) zombie-alive after Stop. A
    // timer on the loop thread checks the stop flag every 150 ms and
    // quits from inside the loop — guaranteed to run.
    let loop_raw = mainloop.as_raw_ptr() as usize;
    let timer_stop = Arc::clone(&stop);
    let _timer = mainloop.loop_().add_timer(move |_| {
        if timer_stop.load(Ordering::Relaxed) {
            unsafe { pw::sys::pw_main_loop_quit(loop_raw as *mut pw::sys::pw_main_loop) };
        }
    });
    _timer
        .update_timer(
            Some(Duration::from_millis(150)),
            Some(Duration::from_millis(150)),
        )
        .into_result()
        .map_err(|e| format!("arm stop timer: {e:?}"))?;

    tracing::info!("pipewire capture streaming (node {node_id})");
    mainloop.run();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(swap: bool, opaque: bool) -> PxMap {
        PxMap {
            swap_rb: swap,
            force_opaque: opaque,
        }
    }

    #[test]
    fn swizzle_bgra_to_rgba_tight() {
        // 2x1 BGRA pixels: (B,G,R,A) (10,20,30,255) (40,50,60,255)
        let raw = [10, 20, 30, 255, 40, 50, 60, 255];
        let out = swizzle_to_rgba(&raw, 2, 1, 8, map(true, false)).unwrap();
        assert_eq!(out, vec![30, 20, 10, 255, 60, 50, 40, 255]);
    }

    #[test]
    fn swizzle_respects_stride_padding() {
        // 2x2, stride 12 (4 bytes padding per row)
        let mut raw = vec![0u8; 12 * 2];
        raw[0..8].copy_from_slice(&[10, 20, 30, 255, 40, 50, 60, 255]);
        raw[12..20].copy_from_slice(&[1, 2, 3, 255, 4, 5, 6, 255]);
        let out = swizzle_to_rgba(&raw, 2, 2, 12, map(true, false)).unwrap();
        assert_eq!(out.len(), 16);
        assert_eq!(&out[8..16], &[3, 2, 1, 255, 6, 5, 4, 255]);
    }

    #[test]
    fn swizzle_bgrx_swaps_and_forces_opaque() {
        // (B,G,R,x-garbage) -> (R,G,B,255)
        let raw = [10, 20, 30, 0, 40, 50, 60, 99];
        let out = swizzle_to_rgba(&raw, 2, 1, 8, map(true, true)).unwrap();
        assert_eq!(out, vec![30, 20, 10, 255, 60, 50, 40, 255]);
    }

    #[test]
    fn swizzle_rgba_passthrough_tight() {
        let raw = [1, 2, 3, 4, 5, 6, 7, 8];
        let out = swizzle_to_rgba(&raw, 2, 1, 8, map(false, false)).unwrap();
        assert_eq!(out, raw.to_vec());
    }

    #[test]
    fn swizzle_rgbx_forces_opaque_alpha() {
        let raw = [100, 110, 120, 0]; // RGBx garbage alpha
        let out = swizzle_to_rgba(&raw, 1, 1, 4, map(false, true)).unwrap();
        assert_eq!(out, vec![100, 110, 120, 255]);
    }

    #[test]
    fn swizzle_rejects_short_buffers() {
        assert!(swizzle_to_rgba(&[1, 2, 3], 2, 2, 8, map(true, false)).is_none());
        assert!(swizzle_to_rgba(&[0u8; 64], 2, 2, 4, map(true, false)).is_none());
        // stride < w*4
    }

    #[test]
    fn px_map_covers_expected_spa_formats() {
        use pipewire::spa::param::video::VideoFormat as VF;
        assert_eq!(px_map_for(VF::BGRA.as_raw()), Some(map(true, false)));
        assert_eq!(px_map_for(VF::BGRx.as_raw()), Some(map(true, true)));
        assert_eq!(px_map_for(VF::RGBA.as_raw()), Some(map(false, false)));
        assert_eq!(px_map_for(VF::RGBx.as_raw()), Some(map(false, true)));
        assert_eq!(px_map_for(VF::I420.as_raw()), None);
    }
}
