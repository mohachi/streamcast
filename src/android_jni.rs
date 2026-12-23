//! JNI bridge for the Android shell (Phase 3D). The Kotlin side
//! owns capture (MediaProjection + MediaCodec encoder) and
//! rendering (MediaCodec decoder → SurfaceView, AudioTrack);
//! this layer owns transport: packetize-once fan-out to WebRTC
//! (browser viewers) + LAN multicast, mDNS discovery, and
//! multicast receiving. The API is deliberately pull-based
//! (`nativeNextUnit` blocks on a Kotlin worker thread) so no
//! JNI callbacks from Rust threads are needed.
//!
//! Requires feature `android` (pulls in `jni`, `webrtc`,
//! `multicast`). Kotlin class: `app.streamcast.Core` — JNI names
//! must match exactly.

use crate::core_api::{discovery_to_json, AppliedUnit, StreamcastCore};
use jni::objects::{JByteArray, JObject, JString};
use jni::sys::{jboolean, jint, jlong};
use jni::JNIEnv;
use std::net::Ipv4Addr;

fn core_from(ptr: jlong) -> &'static StreamcastCore {
    unsafe { &*(ptr as *const StreamcastCore) }
}

fn fail(env: &mut JNIEnv, msg: &str) {
    let _ = env.throw_new("java/lang/RuntimeException", msg);
}

fn jstring_to_string(env: &mut JNIEnv, s: &JString) -> Option<String> {
    env.get_string(s).ok().and_then(|js| js.to_str().ok().map(|s| s.to_owned()))
}

fn bytes_in(env: &JNIEnv, arr: &JByteArray) -> Vec<u8> {
    let Ok(len) = env.get_array_length(arr) else {
        return Vec::new();
    };
    let mut buf = vec![0i8; len.max(0) as usize];
    if env.get_byte_array_region(arr, 0, &mut buf).is_err() {
        return Vec::new();
    }
    buf.iter().map(|b| *b as u8).collect()
}

#[no_mangle]
pub extern "system" fn Java_app_streamcast_Core_nativeCreate<'local>(
    _env: JNIEnv<'local>,
    _this: JObject,
    audio_enabled: jboolean,
) -> jlong {
    let core = Box::new(StreamcastCore::new(audio_enabled != 0));
    Box::into_raw(core) as jlong
}

#[no_mangle]
pub extern "system" fn Java_app_streamcast_Core_nativeDestroy<'local>(
    _env: JNIEnv<'local>,
    _this: JObject,
    ptr: jlong,
) {
    if ptr != 0 {
        unsafe {
            let _ = Box::from_raw(ptr as *mut StreamcastCore);
        }
    }
}

#[no_mangle]
pub extern "system" fn Java_app_streamcast_Core_nativeLanIp<'local>(
    mut env: JNIEnv<'local>,
    _this: JObject,
    _ptr: jlong,
) -> JString<'local> {
    let ip = StreamcastCore::lan_ip().to_string();
    env.new_string(ip).expect("new_string")
}

#[no_mangle]
pub extern "system" fn Java_app_streamcast_Core_nativeInstanceId<'local>(
    mut env: JNIEnv<'local>,
    _this: JObject,
    ptr: jlong,
) -> JString<'local> {
    let id = core_from(ptr).instance_id().to_string();
    env.new_string(id).expect("new_string")
}

#[no_mangle]
pub extern "system" fn Java_app_streamcast_Core_nativeAdvertisedName<'local>(
    mut env: JNIEnv<'local>,
    _this: JObject,
    ptr: jlong,
) -> JString<'local> {
    let name = core_from(ptr).advertised_name();
    env.new_string(name).expect("new_string")
}

/// Returns "group:port" for a fresh multicast destination.
#[no_mangle]
pub extern "system" fn Java_app_streamcast_Core_nativeAllocMulticast<'local>(
    mut env: JNIEnv<'local>,
    _this: JObject,
    _ptr: jlong,
) -> JString<'local> {
    let cfg = StreamcastCore::alloc_multicast();
    env.new_string(format!("{}:{}", cfg.group, cfg.port))
        .expect("new_string")
}

#[no_mangle]
pub extern "system" fn Java_app_streamcast_Core_nativeStartPublish<'local>(
    mut env: JNIEnv<'local>,
    _this: JObject,
    ptr: jlong,
    group: JString,
    port: jint,
    iface: JString,
) -> jboolean {
    let core = core_from(ptr);
    let (Some(g), Some(iface_s)) = (
        jstring_to_string(&mut env, &group).and_then(|s| s.parse::<Ipv4Addr>().ok()),
        jstring_to_string(&mut env, &iface),
    ) else {
        fail(&mut env, "bad group/iface");
        return 0;
    };
    let iface_ip = iface_s.parse::<Ipv4Addr>().unwrap_or(Ipv4Addr::UNSPECIFIED);
    let cfg = crate::multicast::MulticastConfig {
        group: g,
        port: port as u16,
    };
    match core.start_publish_multicast(cfg, iface_ip) {
        Ok(()) => 1,
        Err(e) => {
            fail(&mut env, &e);
            0
        }
    }
}

#[no_mangle]
pub extern "system" fn Java_app_streamcast_Core_nativeFeedAu<'local>(
    mut env: JNIEnv<'local>,
    _this: JObject,
    ptr: jlong,
    data: JByteArray,
    ts_ms: jlong,
) {
    let bytes = bytes_in(&mut env, &data);
    if !bytes.is_empty() {
        core_from(ptr).feed_video_au(&bytes, ts_ms);
    }
}

#[no_mangle]
pub extern "system" fn Java_app_streamcast_Core_nativeFeedOpus<'local>(
    mut env: JNIEnv<'local>,
    _this: JObject,
    ptr: jlong,
    data: JByteArray,
    ts_ms: jlong,
) {
    let bytes = bytes_in(&mut env, &data);
    if !bytes.is_empty() {
        core_from(ptr).feed_audio_opus(&bytes, ts_ms);
    }
}

#[no_mangle]
pub extern "system" fn Java_app_streamcast_Core_nativeAdvertise<'local>(
    mut env: JNIEnv<'local>,
    _this: JObject,
    ptr: jlong,
    name: JString,
    group: JString,
    port: jint,
    webrtc_url: JString,
    lan_ip: JString,
) -> jboolean {
    let core = core_from(ptr);
    let (Some(name_s), Some(g), Some(url_s), Some(ip_s)) = (
        jstring_to_string(&mut env, &name),
        jstring_to_string(&mut env, &group).and_then(|s| s.parse::<Ipv4Addr>().ok()),
        jstring_to_string(&mut env, &webrtc_url),
        jstring_to_string(&mut env, &lan_ip).and_then(|s| s.parse::<Ipv4Addr>().ok()),
    ) else {
        fail(&mut env, "bad advertise args");
        return 0;
    };
    let cfg = crate::multicast::MulticastConfig {
        group: g,
        port: port as u16,
    };
    let url = if url_s.is_empty() { None } else { Some(url_s.as_str()) };
    match core.advertise(&name_s, cfg, url, ip_s) {
        Ok(()) => 1,
        Err(e) => {
            fail(&mut env, &e);
            0
        }
    }
}

#[no_mangle]
pub extern "system" fn Java_app_streamcast_Core_nativeStopAdvertise<'local>(
    _env: JNIEnv<'local>,
    _this: JObject,
    ptr: jlong,
) {
    core_from(ptr).stop_advertise();
}

/// Whether the multicast sender is already running (it can only be
/// started once per core; shells reuse the destination afterwards).
#[no_mangle]
pub extern "system" fn Java_app_streamcast_Core_nativeMulticastActive<'local>(
    _env: JNIEnv<'local>,
    _this: JObject,
    ptr: jlong,
) -> jboolean {
    if core_from(ptr).multicast_active() {
        1
    } else {
        0
    }
}

#[no_mangle]
pub extern "system" fn Java_app_streamcast_Core_nativeStartDiscovery<'local>(
    _env: JNIEnv<'local>,
    _this: JObject,
    ptr: jlong,
) -> jboolean {
    match core_from(ptr).start_discovery() {
        Ok(()) => 1,
        Err(_) => 0,
    }
}

#[no_mangle]
pub extern "system" fn Java_app_streamcast_Core_nativePollDiscovery<'local>(
    mut env: JNIEnv<'local>,
    _this: JObject,
    ptr: jlong,
) -> JString<'local> {
    let (found, removed) = core_from(ptr).poll_discovery();
    env.new_string(discovery_to_json(&found, &removed))
        .expect("new_string")
}

#[no_mangle]
pub extern "system" fn Java_app_streamcast_Core_nativeStartReceive<'local>(
    mut env: JNIEnv<'local>,
    _this: JObject,
    ptr: jlong,
    group: JString,
    port: jint,
    iface: JString,
) -> jboolean {
    let core = core_from(ptr);
    let (Some(g), Some(iface_s)) = (
        jstring_to_string(&mut env, &group).and_then(|s| s.parse::<Ipv4Addr>().ok()),
        jstring_to_string(&mut env, &iface),
    ) else {
        fail(&mut env, "bad group/iface");
        return 0;
    };
    let iface_ip = iface_s.parse::<Ipv4Addr>().unwrap_or(Ipv4Addr::UNSPECIFIED);
    match core.start_receive(g, port as u16, iface_ip) {
        Ok(()) => 1,
        Err(e) => {
            fail(&mut env, &e);
            0
        }
    }
}

#[no_mangle]
pub extern "system" fn Java_app_streamcast_Core_nativeStopReceive<'local>(
    _env: JNIEnv<'local>,
    _this: JObject,
    ptr: jlong,
) {
    core_from(ptr).stop_receive();
}

/// Blocking pull (call from a worker thread). Returns:
/// -1 = timeout/none, else (type << 32) | rtp_timestamp,
/// type 1 = video AU, 2 = Opus frame. Payload follows via
/// `nativeTakeUnitBytes`.
#[no_mangle]
pub extern "system" fn Java_app_streamcast_Core_nativeNextUnit<'local>(
    _env: JNIEnv<'local>,
    _this: JObject,
    ptr: jlong,
    timeout_ms: jlong,
) -> jlong {
    match core_from(ptr).next_unit(timeout_ms) {
        Some(AppliedUnit::Video { rtp_timestamp }) => {
            (1i64 << 32) | rtp_timestamp as i64
        }
        Some(AppliedUnit::Audio { rtp_timestamp }) => {
            (2i64 << 32) | rtp_timestamp as i64
        }
        None => -1,
    }
}

#[no_mangle]
pub extern "system" fn Java_app_streamcast_Core_nativeTakeUnitBytes<'local>(
    mut env: JNIEnv<'local>,
    _this: JObject,
    ptr: jlong,
) -> JByteArray<'local> {
    let bytes = core_from(ptr).take_pending_bytes();
    env.byte_array_from_slice(&bytes)
        .unwrap_or_else(|_| env.byte_array_from_slice(&[]).expect("empty byte array"))
}

#[no_mangle]
pub extern "system" fn Java_app_streamcast_Core_nativeStats<'local>(
    mut env: JNIEnv<'local>,
    _this: JObject,
    ptr: jlong,
) -> JString<'local> {
    let s = core_from(ptr).stats_json();
    env.new_string(s).expect("new_string")
}
