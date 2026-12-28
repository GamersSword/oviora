// SPDX-License-Identifier: GPL-3.0-only

//! The real PS5 source (cargo feature `ps5`): `VideoSource` over the C ABI in
//! `include/oviora/remoteplay/oviora_rp_c.h` (C++ `ChiakiBackend`, linked into `oviora-gecit-rs.exe` by the CMake
//! build with `OVIORA_GECIT_RUST=ON`).
//!
//! Threading: the C library runs its own owner thread for the PS5 session. Video and audio arrive on the PS5
//! library's threads and go straight into the session's sink (the bytes are valid during the callback only, and
//! the sink is `Send + Sync`: the C++ gateway relayed on those threads the same way). Rumble and the PS5 leg's
//! loss are cheap and also go straight in. The connecting steps and the end of the session go through a channel
//! to a per-session dispatcher thread, so the PS5 threads never run the manager's PHP/stop logic. Every
//! `extern "C"` callback catches panics (`catch_unwind`); nothing unwinds into C++.
//!
//! All `unsafe` code of the crate's PS5 path lives in this file.

#![allow(unsafe_code)]

use crate::capacity::ConnectStage;
use crate::log;
use crate::protocol::ControllerState;
use crate::relay_cache::VideoCodec;
use crate::video_source::{
    OnAudioCallback, OnVideoCallback, SourceEndReason, VideoSampleKind, VideoSource,
    VideoSourceFactory, VideoSourceSink, VideoSourceStartParams,
};

use std::ffi::{CString, c_char, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use zeroize::Zeroizing;

// ---------------------------------------------------------------------------------------------
// C ABI (mirrors oviora_rp_c.h; keep in sync)
// ---------------------------------------------------------------------------------------------

const OVIORA_RP_OK: i32 = 0;
const OVIORA_RP_ERR_INVALID_ARG: i32 = -1;
const OVIORA_RP_CODEC_H264: i32 = 0;
const OVIORA_RP_CODEC_H265: i32 = 1;
const OVIORA_RP_SAMPLE_CODEC_CONFIG: i32 = 0;

#[repr(C)]
struct OvioraRpSession {
    _private: [u8; 0],
}

#[repr(C)]
struct OvioraRpConfig {
    struct_size: u32,
    psn_duid_hex: *const c_char,
    psn_token: *const c_char,
    psn_account_id_b64: *const c_char,
    width: u32,
    height: u32,
    fps: u32,
    bitrate_kbps: u32,
    codec: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct OvioraRpTouch {
    id: i8,
    reserved: u8,
    x: u16,
    y: u16,
}

#[repr(C)]
struct OvioraRpController {
    buttons: u32,
    left_x: i16,
    left_y: i16,
    right_x: i16,
    right_y: i16,
    l2: u8,
    r2: u8,
    input_active: u8,
    reserved: u8,
    touches: [OvioraRpTouch; 2],
}

type OnVideoFn = unsafe extern "C" fn(*mut c_void, *const u8, usize, i32, i32, u32, u32, u8, u8);
type OnAudioFn = unsafe extern "C" fn(*mut c_void, *const u8, usize, u32, u32, u32);
type OnStageFn = unsafe extern "C" fn(*mut c_void, i32);
type OnRumbleFn = unsafe extern "C" fn(*mut c_void, u8, u8);
type OnLossFn = unsafe extern "C" fn(*mut c_void, f64);
type OnErrorFn = unsafe extern "C" fn(*mut c_void, i32, *const c_char);
type OnClosedFn = unsafe extern "C" fn(*mut c_void, i32);

#[repr(C)]
struct OvioraRpCallbacks {
    struct_size: u32,
    user: *mut c_void,
    on_video: Option<OnVideoFn>,
    on_audio: Option<OnAudioFn>,
    on_stage: Option<OnStageFn>,
    on_rumble: Option<OnRumbleFn>,
    on_ps5_loss: Option<OnLossFn>,
    on_error: Option<OnErrorFn>,
    on_closed: Option<OnClosedFn>,
}

unsafe extern "C" {
    fn oviora_rp_global_init(log_path_utf8: *const c_char, console_enabled: i32) -> i32;
    fn oviora_rp_create(callbacks: *const OvioraRpCallbacks) -> *mut OvioraRpSession;
    fn oviora_rp_start(session: *mut OvioraRpSession, config: *const OvioraRpConfig) -> i32;
    fn oviora_rp_destroy(session: *mut OvioraRpSession);
    fn oviora_rp_request_idr(session: *mut OvioraRpSession) -> i32;
    fn oviora_rp_set_downstream_loss(session: *mut OvioraRpSession, share: f64) -> i32;
    fn oviora_rp_submit_controller(
        session: *mut OvioraRpSession,
        state: *const OvioraRpController,
    ) -> i32;
}

/// Once per process before the first session: initializes the PS5 library and sends the C++ side's log lines to
/// `log_path` (a file of its own: the Rust log owns `gecit.log`). Returns the C error code on failure.
pub fn global_init(log_path: &Path, console_enabled: bool) -> Result<(), i32> {
    let path = CString::new(log_path.to_string_lossy().as_bytes()).unwrap_or_default();
    // SAFETY: `path` is a valid NUL-terminated string that outlives the call; the C side copies it.
    let rc = unsafe { oviora_rp_global_init(path.as_ptr(), i32::from(console_enabled)) };
    if rc == OVIORA_RP_OK { Ok(()) } else { Err(rc) }
}

// ---------------------------------------------------------------------------------------------
// Callback context
// ---------------------------------------------------------------------------------------------

enum SourceEvent {
    Stage(ConnectStage),
    Error(String),
    Closed { normal_end: bool },
}

/// What the C callbacks reach through `user`. Lives in a `Box` from `oviora_rp_create` until after
/// `oviora_rp_destroy` returned (no callback runs after that).
struct CallbackCtx {
    on_video: OnVideoCallback,
    on_audio: OnAudioCallback,
    on_rumble: Arc<dyn Fn(u8, u8) + Send + Sync>,
    on_ps5_loss: Arc<dyn Fn(f64) + Send + Sync>,
    events: Mutex<Option<mpsc::Sender<SourceEvent>>>,
}

impl CallbackCtx {
    fn send(&self, ev: SourceEvent) {
        if let Some(tx) = self
            .events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            let _ = tx.send(ev);
        }
    }
}

/// # Safety
/// `user` must be the `CallbackCtx` pointer given to `oviora_rp_create`, still alive (guaranteed until
/// `oviora_rp_destroy` returns).
unsafe fn ctx<'a>(user: *mut c_void) -> Option<&'a CallbackCtx> {
    // SAFETY: per the function contract `user` is null or a live `CallbackCtx`, only read through `&`.
    unsafe { user.cast::<CallbackCtx>().as_ref() }
}

fn stage_from_i32(v: i32) -> Option<ConnectStage> {
    Some(match v {
        1 => ConnectStage::PsnReach,
        2 => ConnectStage::PsnPunch,
        3 => ConnectStage::Opening,
        4 => ConnectStage::PsnData,
        5 => ConnectStage::Connected,
        _ => return None,
    })
}

unsafe extern "C" fn cb_video(
    user: *mut c_void,
    data: *const u8,
    size: usize,
    kind: i32,
    _codec: i32,
    _width: u32,
    _height: u32,
    is_idr: u8,
    lost_or_recovered: u8,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `user` is our live context (see `ctx`).
        let Some(c) = (unsafe { ctx(user) }) else {
            return;
        };
        if data.is_null() || size == 0 {
            return;
        }
        // SAFETY: the C side passes `size` readable bytes at `data`, valid for the duration of this call; the
        // slice does not escape it (the sink copies what it keeps).
        let bytes = unsafe { std::slice::from_raw_parts(data, size) };
        let kind = if kind == OVIORA_RP_SAMPLE_CODEC_CONFIG {
            VideoSampleKind::CodecConfig
        } else {
            VideoSampleKind::AccessUnit
        };
        (c.on_video)(kind, bytes, is_idr != 0, lost_or_recovered != 0);
    }));
}

unsafe extern "C" fn cb_audio(
    user: *mut c_void,
    data: *const u8,
    size: usize,
    _channels: u32,
    _rate: u32,
    frame_size: u32,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `user` is our live context (see `ctx`).
        let Some(c) = (unsafe { ctx(user) }) else {
            return;
        };
        // An empty packet is packet loss concealment: nothing to relay (the browser conceals by itself)
        if data.is_null() || size == 0 {
            return;
        }
        // SAFETY: `size` readable bytes at `data`, valid during this call only; not kept.
        let bytes = unsafe { std::slice::from_raw_parts(data, size) };
        (c.on_audio)(bytes, frame_size);
    }));
}

unsafe extern "C" fn cb_stage(user: *mut c_void, stage: i32) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `user` is our live context (see `ctx`).
        if let (Some(c), Some(st)) = (unsafe { ctx(user) }, stage_from_i32(stage)) {
            c.send(SourceEvent::Stage(st));
        }
    }));
}

unsafe extern "C" fn cb_rumble(user: *mut c_void, left: u8, right: u8) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `user` is our live context (see `ctx`).
        if let Some(c) = unsafe { ctx(user) } {
            (c.on_rumble)(left, right);
        }
    }));
}

unsafe extern "C" fn cb_loss(user: *mut c_void, loss: f64) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `user` is our live context (see `ctx`).
        if let Some(c) = unsafe { ctx(user) }
            && loss.is_finite()
        {
            (c.on_ps5_loss)(loss.clamp(0.0, 1.0));
        }
    }));
}

unsafe extern "C" fn cb_error(user: *mut c_void, code: i32, message: *const c_char) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `user` is our live context (see `ctx`).
        let Some(c) = (unsafe { ctx(user) }) else {
            return;
        };
        let text = if message.is_null() {
            String::new()
        } else {
            // SAFETY: the C side passes a NUL-terminated UTF-8 string valid during this call; copied here.
            unsafe { std::ffi::CStr::from_ptr(message) }
                .to_string_lossy()
                .into_owned()
        };
        log::warn("gecit", format!("PS5 kaynagi hata code={code}"));
        c.send(SourceEvent::Error(text));
    }));
}

unsafe extern "C" fn cb_closed(user: *mut c_void, normal_end: i32) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `user` is our live context (see `ctx`).
        if let Some(c) = unsafe { ctx(user) } {
            c.send(SourceEvent::Closed {
                normal_end: normal_end != 0,
            });
        }
    }));
}

/// Owns the C session and its callback context; frees them in the only safe order.
struct NativeSession {
    session: *mut OvioraRpSession,
    ctx: *mut CallbackCtx,
}

// SAFETY: the C ABI's request/stop functions are thread-safe (oviora_rp_c.h); `ctx` is only dereferenced through
// `&` by the callbacks and freed once, after `oviora_rp_destroy` guaranteed no callback runs anymore.
unsafe impl Send for NativeSession {}
// SAFETY: see `Send`; `&NativeSession` only reaches the thread-safe request functions.
unsafe impl Sync for NativeSession {}

impl NativeSession {
    fn session(&self) -> *mut OvioraRpSession {
        self.session
    }
}

impl Drop for NativeSession {
    fn drop(&mut self) {
        // SAFETY: `session` came from `oviora_rp_create` and is destroyed exactly once, here. It blocks until the
        // owner thread joined the PS5 session: no callback can use `ctx` after it returns.
        unsafe { oviora_rp_destroy(self.session) };
        if !self.ctx.is_null() {
            // SAFETY: `ctx` came from `Box::into_raw` in `start` and nothing references it anymore (see above).
            drop(unsafe { Box::from_raw(self.ctx) });
        }
    }
}

// ---------------------------------------------------------------------------------------------
// VideoSource
// ---------------------------------------------------------------------------------------------

/// The default source of a `ps5` build (no `--deneme-kaynak`): a PS5 reached over PSN per session.
pub struct Ps5VideoSourceFactory;

impl VideoSourceFactory for Ps5VideoSourceFactory {
    fn supports_h264(&self) -> bool {
        true
    }

    fn supports_h265(&self) -> bool {
        true
    }

    fn is_mock(&self) -> bool {
        false
    }

    fn create(&self) -> Arc<dyn VideoSource> {
        Arc::new(Ps5VideoSource {
            native: Mutex::new(None),
            dispatcher: Mutex::new(None),
        })
    }
}

struct Ps5VideoSource {
    native: Mutex<Option<Arc<NativeSession>>>,
    dispatcher: Mutex<Option<JoinHandle<()>>>,
}

impl Ps5VideoSource {
    fn native(&self) -> Option<Arc<NativeSession>> {
        self.native
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

const START_FAILED: &str = "PS5 bağlantısı kurulamadı veya kesildi.";

fn c_string(s: &str) -> Option<CString> {
    CString::new(s).ok()
}

impl VideoSource for Ps5VideoSource {
    fn start(&self, params: VideoSourceStartParams, sink: VideoSourceSink) -> Result<(), String> {
        let Some(psn) = params.psn.as_ref() else {
            return Err("PSN oturum bilgileri geçersiz.".to_string());
        };
        let (Some(duid), Some(account)) = (c_string(&psn.duid), c_string(&psn.account_id_b64))
        else {
            return Err("PSN oturum bilgileri geçersiz.".to_string());
        };
        // The token's C copy is zeroized when dropped (right after oviora_rp_start copied it)
        let mut token_bytes = Zeroizing::new(Vec::with_capacity(psn.token.len() + 1));
        token_bytes.extend_from_slice(psn.token.as_bytes());
        if token_bytes.contains(&0) {
            return Err("PSN oturum bilgileri geçersiz.".to_string());
        }
        token_bytes.push(0);

        let (tx, rx) = mpsc::channel::<SourceEvent>();
        let ctx = Box::into_raw(Box::new(CallbackCtx {
            on_video: Arc::clone(&sink.on_video),
            on_audio: Arc::clone(&sink.on_audio),
            on_rumble: Arc::clone(&sink.on_rumble),
            on_ps5_loss: Arc::clone(&sink.on_ps5_loss),
            events: Mutex::new(Some(tx)),
        }));
        let callbacks = OvioraRpCallbacks {
            struct_size: size_of::<OvioraRpCallbacks>() as u32,
            user: ctx.cast(),
            on_video: Some(cb_video),
            on_audio: Some(cb_audio),
            on_stage: Some(cb_stage),
            on_rumble: Some(cb_rumble),
            on_ps5_loss: Some(cb_loss),
            on_error: Some(cb_error),
            on_closed: Some(cb_closed),
        };
        // SAFETY: `callbacks` is a valid struct for the call (copied by the C side); `ctx` stays alive until the
        // `NativeSession` that owns it destroys the session first.
        let session = unsafe { oviora_rp_create(&callbacks) };
        if session.is_null() {
            // SAFETY: `ctx` came from `Box::into_raw` above and the C side never saw it.
            drop(unsafe { Box::from_raw(ctx) });
            return Err(START_FAILED.to_string());
        }
        let native = Arc::new(NativeSession { session, ctx });

        // The connecting steps and the end go to the manager from this thread (never from a PS5 thread)
        let on_stage = Arc::clone(&sink.on_stage);
        let on_ended = Arc::clone(&sink.on_ended);
        let dispatcher = thread::Builder::new()
            .name(format!("ps5-ev-{}", params.short_id))
            .spawn(move || {
                let mut last_error: Option<String> = None;
                while let Ok(ev) = rx.recv() {
                    let _ = catch_unwind(AssertUnwindSafe(|| match ev {
                        SourceEvent::Stage(st) => on_stage(st),
                        SourceEvent::Error(msg) => last_error = Some(msg),
                        SourceEvent::Closed { normal_end } => {
                            on_ended(if normal_end {
                                SourceEndReason::NormalEnd
                            } else {
                                SourceEndReason::Error(
                                    last_error
                                        .take()
                                        .filter(|m| !m.is_empty())
                                        .unwrap_or_else(|| START_FAILED.to_string()),
                                )
                            });
                        }
                    }));
                }
            })
            .map_err(|e| format!("PS5 olay is parcacigi baslatilamadi: {e}"))?;

        let config = OvioraRpConfig {
            struct_size: size_of::<OvioraRpConfig>() as u32,
            psn_duid_hex: duid.as_ptr(),
            psn_token: token_bytes.as_ptr().cast(),
            psn_account_id_b64: account.as_ptr(),
            width: params.width,
            height: params.height,
            fps: params.fps,
            bitrate_kbps: params.bitrate_kbps,
            codec: match params.codec {
                VideoCodec::H264 => OVIORA_RP_CODEC_H264,
                VideoCodec::H265 => OVIORA_RP_CODEC_H265,
            },
        };
        // SAFETY: `session` is live (owned by `native`); every string pointer in `config` is NUL-terminated and
        // outlives the call, which copies them.
        let rc = unsafe { oviora_rp_start(native.session(), &config) };
        drop(token_bytes);
        if rc != OVIORA_RP_OK {
            drop(native); // destroys the session, then frees ctx (and its sender: the dispatcher ends)
            let _ = dispatcher.join();
            return Err(if rc == OVIORA_RP_ERR_INVALID_ARG {
                "PSN oturum bilgileri geçersiz.".to_string()
            } else {
                START_FAILED.to_string()
            });
        }

        *self.native.lock().unwrap_or_else(|e| e.into_inner()) = Some(native);
        *self.dispatcher.lock().unwrap_or_else(|e| e.into_inner()) = Some(dispatcher);
        Ok(())
    }

    fn request_idr(&self) -> bool {
        self.native().is_some_and(|n| {
            // SAFETY: `n` keeps the session alive; the request function is thread-safe.
            unsafe { oviora_rp_request_idr(n.session()) == OVIORA_RP_OK }
        })
    }

    fn set_downstream_loss(&self, loss_fraction: f64) {
        if let Some(n) = self.native() {
            // SAFETY: `n` keeps the session alive; the function is thread-safe.
            unsafe { oviora_rp_set_downstream_loss(n.session(), loss_fraction) };
        }
    }

    fn send_controller(&self, state: &ControllerState) {
        let Some(n) = self.native() else {
            return;
        };
        let touch = |i: usize| OvioraRpTouch {
            id: state.touches[i].id,
            reserved: 0,
            x: state.touches[i].x,
            y: state.touches[i].y,
        };
        let c = OvioraRpController {
            buttons: state.buttons,
            left_x: state.left_x,
            left_y: state.left_y,
            right_x: state.right_x,
            right_y: state.right_y,
            l2: state.l2,
            r2: state.r2,
            input_active: u8::from(state.input_active),
            reserved: 0,
            touches: [touch(0), touch(1)],
        };
        // SAFETY: `n` keeps the session alive; `c` is valid for the call (copied); the function is thread-safe.
        unsafe { oviora_rp_submit_controller(n.session(), &c) };
    }

    fn stop(&self) {
        let native = self.native.lock().unwrap_or_else(|e| e.into_inner()).take();
        // The last `Arc` (normally this one; others are short-lived request calls) destroys the session, joining
        // the PS5 threads, then frees the context; its sender goes with it, so the dispatcher drains and ends
        drop(native);
        let handle = self
            .dispatcher
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(h) = handle
            && h.thread().id() != thread::current().id()
        {
            let _ = h.join();
        }
    }
}

impl Drop for Ps5VideoSource {
    fn drop(&mut self) {
        self.stop();
    }
}

// Layout checks against oviora_rp_c.h (x64 MSVC)
const _: () = assert!(size_of::<OvioraRpTouch>() == 6);
const _: () = assert!(size_of::<OvioraRpController>() == 28);
const _: () = assert!(size_of::<OvioraRpConfig>() == 56);
const _: () = assert!(size_of::<OvioraRpCallbacks>() == 72);
