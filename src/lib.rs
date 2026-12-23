//! streamcast library: LAN screen streaming to browser viewers.
//!
//! The pure/logic modules (`config`, `net`, `signaling`, `pipeline`,
//! `stats`) are display-free and unit-tested. `source`/`encode`/`server`/
//! `runtime` wire capture to the embedded web server. The Iced GUI lives
//! in the binary (`main.rs` + `gui.rs`, feature `gui`).

pub mod config;
pub mod encode;
pub mod net;
pub mod pipeline;
pub mod runtime;
pub mod server;
pub mod signaling;
pub mod source;
pub mod stats;
pub mod viewer;
#[cfg(feature = "capture-wayland")]
pub mod wayland;
#[cfg(feature = "webrtc")]
pub mod audio;
#[cfg(feature = "webrtc")]
pub mod h264;
#[cfg(feature = "webrtc")]
pub mod webrtc_hub;
#[cfg(feature = "multicast")]
pub mod discovery;
#[cfg(feature = "multicast")]
pub mod multicast;
#[cfg(all(feature = "multicast", feature = "webrtc"))]
pub mod receiver;
#[cfg(all(feature = "multicast", feature = "webrtc"))]
pub mod core_api;
#[cfg(feature = "android")]
pub mod android_jni;
