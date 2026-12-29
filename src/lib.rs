//! streamcast library: LAN screen streaming to browser viewers.
//!
//! The pure/logic modules (`config`, `net`, `signaling`, `pipeline`,
//! `stats`) are display-free and unit-tested. `source`/`encode`/`server`/
//! `runtime` wire capture to the embedded web server. The Iced GUI lives
//! in the binary (`main.rs` + `gui.rs`, feature `gui`).

#[cfg(feature = "android")]
pub mod android_jni;
#[cfg(feature = "webrtc")]
pub mod audio;
pub mod config;
#[cfg(all(feature = "multicast", feature = "webrtc"))]
pub mod core_api;
#[cfg(feature = "multicast")]
pub mod discovery;
pub mod encode;
#[cfg(feature = "webrtc")]
pub mod h264;
#[cfg(feature = "multicast")]
pub mod multicast;
pub mod net;
pub mod pipeline;
#[cfg(all(feature = "multicast", feature = "webrtc"))]
pub mod receiver;
pub mod resource_log;
pub mod runtime;
pub mod server;
pub mod signaling;
pub mod source;
pub mod stats;
pub mod viewer;
#[cfg(all(feature = "capture-wayland", target_os = "linux"))]
pub mod wayland;
#[cfg(feature = "webrtc")]
pub mod webrtc_hub;
