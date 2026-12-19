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
use ashpd::desktop::Session;
use ashpd::desktop::screencast::Screencast;
use std::os::fd::OwnedFd;
use std::sync::atomic::{AtomicBool, Ordering};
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
    let m = |swap_rb: bool, force_opaque: bool| PxMap { swap_rb, force_opaque };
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
    let mut out = Vec::with_capacity(row_bytes * h);
    for y in 0..h {
        let row = &raw[y * stride..y * stride + row_bytes];
        if map.swap_rb {
            for px in row.chunks_exact(4) {
                out.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
            }
        } else {
            out.extend_from_slice(row);
        }
        if map.force_opaque {
            for px in out[y * row_bytes..].chunks_exact_mut(4) {
                px[3] = 255;
            }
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
    // Kept alive for the source's lifetime: the portal session and its
    // zbus connection live on this runtime.
    _runtime: tokio::runtime::Runtime,
    _session: Session<Screencast>,
}

impl WaylandSource {
    pub fn new() -> Result<Self, String> {
        // 1) Portal: create session, async user picker dialog, get fd+node.
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .map_err(|e| format!("tokio runtime: {e}"))?;
        let (fd, node_id, session) = runtime.block_on(setup_portal())?;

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
        let loop_ptr = ptr_rx
            .recv_timeout(Duration::from_secs(5))
            .unwrap_or(0) as *mut pipewire::sys::pw_main_loop;

        Ok(Self {
            slot,
            stop,
            quitter: Some(LoopQuitter(loop_ptr)),
            thread: Some(thread),
            _runtime: runtime,
            _session:session,
        })
    }
}

impl FrameSource for WaylandSource {
    fn next_frame(&mut self) -> Option<Frame> {
        let (lock, cvar) = &*self.slot;
        let mut guard = lock.lock().unwrap();
        let deadline = Instant::now() + Duration::from_millis(500);
        loop {
            if let Some(f) = guard.frame.take() {
                return Some(f);
            }
            if guard.finished || self.stop.load(Ordering::Relaxed) {
                return None;
            }
            if Instant::now() >= deadline {
                return None;
            }
            let (g, _) = cvar
                .wait_timeout(guard, Duration::from_millis(50))
                .unwrap();
            guard = g;
        }
    }
    fn label(&self) -> &'static str {
        "wayland-portal"
    }
}

impl Drop for WaylandSource {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(q) = self.quitter.take() {
            if !q.0.is_null() {
                unsafe { pipewire::sys::pw_main_loop_quit(q.0) };
            }
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Portal setup, run on the source's private tokio runtime.
/// Blocks until the user picks a source in the portal dialog.
async fn setup_portal() -> Result<(OwnedFd, u32, Session<Screencast>), String> {
    use ashpd::desktop::screencast::{CursorMode, SelectSourcesOptions, SourceType};
    use ashpd::desktop::PersistMode;

    let proxy = Screencast::new().await.map_err(|e| format!("no ScreenCast portal: {e}"))?;
    let session = proxy
        .create_session(Default::default())
        .await
        .map_err(|e| format!("create_session: {e}"))?;
    proxy
        .select_sources(
            &session,
            SelectSourcesOptions::default()
                .set_cursor_mode(CursorMode::EMBEDDED)
                .set_sources(SourceType::MONITOR)
                .set_multiple(false)
                .set_persist_mode(PersistMode::DoNot),
        )
        .await
        .map_err(|e| format!("select_sources: {e}"))?
        .response()
        .map_err(|e| format!("select_sources response: {e}"))?;
    let started = proxy
        .start(&session, None, Default::default())
        .await
        .map_err(|e| format!("start (portal dialog): {e}"))?
        .response()
        .map_err(|e| format!("start response: {e}"))?;
    let node_id = started
        .streams()
        .first()
        .map(|s| s.pipe_wire_node_id())
        .ok_or_else(|| "portal returned no streams".to_string())?;
    let fd = proxy
        .open_pipe_wire_remote(&session, Default::default())
        .await
        .map_err(|e| format!("open_pipe_wire_remote: {e}"))?;
    tracing::info!("wayland portal session live (pipewire node {node_id})");
    Ok((fd, node_id, session))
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
    let (lock, cvar) = &*slot;
    lock.lock().unwrap().finished = true;
    cvar.notify_all();
}

fn pw_run(
    fd: OwnedFd,
    node_id: u32,
    slot: SharedSlot,
    _stop: Arc<AtomicBool>,
    ptr_tx: std::sync::mpsc::Sender<usize>,
) -> Result<(), String> {
    use pipewire as pw;
    use pw::spa;
    use pw::properties::properties;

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
            let Some(rgba) = swizzle_to_rgba(&raw[offset..end], neg.width, neg.height, stride, neg.map) else {
                return;
            };
            let frame = Frame {
                width: neg.width,
                height: neg.height,
                rgba,
                captured_at: Instant::now(),
            };
            let (lock, cvar) = &*slot_process;
            let mut guard = lock.lock().unwrap();
            guard.frame = Some(frame); // latest wins; stale overwritten
            drop(guard);
            cvar.notify_all();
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
            (pw::spa::utils::Rectangle { width: 320, height: 240 }),
            (pw::spa::utils::Rectangle { width: 1, height: 1 }),
            (pw::spa::utils::Rectangle { width: 8192, height: 8192 })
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

    tracing::info!("pipewire capture streaming (node {node_id})");
    mainloop.run();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(swap: bool, opaque: bool) -> PxMap {
        PxMap { swap_rb: swap, force_opaque: opaque }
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
    fn swizzle_rgbx_forces_opaque_alpha() {
        let raw = [100, 110, 120, 0]; // RGBx garbage alpha
        let out = swizzle_to_rgba(&raw, 1, 1, 4, map(false, true)).unwrap();
        assert_eq!(out, vec![100, 110, 120, 255]);
    }

    #[test]
    fn swizzle_rejects_short_buffers() {
        assert!(swizzle_to_rgba(&[1, 2, 3], 2, 2, 8, map(true, false)).is_none());
        assert!(swizzle_to_rgba(&[0u8; 64], 2, 2, 4, map(true, false)).is_none()); // stride < w*4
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
