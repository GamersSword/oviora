// SPDX-License-Identifier: GPL-3.0-only

//! Video source abstraction (`trait VideoSource`) and the `--deneme-kaynak` file source.
//!
//! Designed so the real PS5 backend can be plugged in via C ABI in the next phase without
//! changing `GatewaySessionManager` or `WebRtcGatewaySession`:
//! - Inbound media callbacks: `on_video` (Annex-B AU / codec config), `on_audio` (Opus packet),
//!   `on_stage` (`ConnectStage`), `on_rumble`, `on_ps5_loss`, `on_ended`.
//! - Outbound control calls: `request_idr`, `set_downstream_loss`, `send_controller`, `stop`.

use crate::capacity::ConnectStage;
use crate::log;
use crate::protocol::ControllerState;
use crate::relay_cache::{AnnexBTestFrame, VideoCodec, is_hevc_path, split_annex_b_frames};

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use zeroize::Zeroize;

/// Mirrors `oviora::remoteplay::SampleKind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoSampleKind {
    CodecConfig,
    AccessUnit,
}

/// Terminal status reported by a `VideoSource` when it stops on its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceEndReason {
    /// Normal remote shutdown (maps to PHP state `"bitti"`).
    NormalEnd,
    /// Failure with user-facing Turkish error message (maps to PHP state `"hata"`).
    Error(String),
}

/// The PSN route of a real PS5 session (from `gw_poll`'s start job). The token is a secret: zeroized on drop and
/// never printed.
#[derive(Clone, Default)]
pub struct PsnStartCredentials {
    pub duid: String,
    pub account_id_b64: String,
    pub token: String,
}

impl Drop for PsnStartCredentials {
    fn drop(&mut self) {
        self.token.zeroize();
    }
}

impl std::fmt::Debug for PsnStartCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PsnStartCredentials")
            .field("duid", &self.duid)
            .field("account_id_b64", &self.account_id_b64)
            .field("token", &if self.token.is_empty() { "" } else { "***" })
            .finish()
    }
}

/// Negotiated session parameters handed to `VideoSource::start`.
#[derive(Debug, Clone)]
pub struct VideoSourceStartParams {
    pub wsid: String,
    pub short_id: String,
    pub codec: VideoCodec,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    /// Set for a real PS5 source (`None` for the file source, which never sees the token).
    pub psn: Option<PsnStartCredentials>,
}

/// Video sample callback: `(kind, annex_b_bytes, is_idr, lost_or_recovered)`.
pub type OnVideoCallback = Arc<dyn Fn(VideoSampleKind, &[u8], bool, bool) + Send + Sync>;
/// Audio packet callback: `(opus_packet, frame_samples)`.
pub type OnAudioCallback = Arc<dyn Fn(&[u8], u32) + Send + Sync>;

/// Callbacks invoked by a `VideoSource` implementation to push media and state updates
/// into the gateway session.
pub struct VideoSourceSink {
    pub on_video: OnVideoCallback,
    pub on_audio: OnAudioCallback,
    /// Reports forward-only connection stages before the first live frame.
    pub on_stage: Arc<dyn Fn(ConnectStage) + Send + Sync>,
    /// Reports gamepad rumble feedback `(left, right)`.
    pub on_rumble: Arc<dyn Fn(u8, u8) + Send + Sync>,
    /// Reports upstream (PS5 leg) packet loss fraction `0.0..=1.0`.
    pub on_ps5_loss: Arc<dyn Fn(f64) + Send + Sync>,
    /// Reports whether the WebRTC video track is ready to accept frames (used by file source).
    pub is_video_ready: Arc<dyn Fn() -> bool + Send + Sync>,
    /// Called when the source stops on its own (startup failure or stream end).
    pub on_ended: Arc<dyn Fn(SourceEndReason) + Send + Sync>,
}

/// Source of encoded video/audio for one gateway session (mock file or future PS5 C ABI backend).
pub trait VideoSource: Send + Sync {
    /// Starts streaming with the negotiated codec and video profile.
    fn start(&self, params: VideoSourceStartParams, sink: VideoSourceSink) -> Result<(), String>;

    /// Requests an immediate IDR keyframe. Returns `true` if accepted.
    fn request_idr(&self) -> bool;

    /// Reports browser-leg packet loss fraction (`0.0..=1.0`) to the upstream encoder.
    fn set_downstream_loss(&self, loss_fraction: f64);

    /// Submits the latest decoded controller state (buttons, sticks, triggers, touchpad).
    fn send_controller(&self, state: &ControllerState);

    /// Stops the source and waits until its worker has exited and no further callbacks will fire.
    fn stop(&self);
}

/// Factory creating a `VideoSource` per gateway session and advertising codec availability.
pub trait VideoSourceFactory: Send + Sync {
    /// Returns true if the source can supply H.264 streams.
    fn supports_h264(&self) -> bool;
    /// Returns true if the source can supply H.265 streams.
    fn supports_h265(&self) -> bool;
    /// Returns true if this is a mock/file source (skips PSN credential validation).
    fn is_mock(&self) -> bool;
    /// Creates a new unstarted `VideoSource` instance for a session.
    fn create(&self) -> Arc<dyn VideoSource>;
}

// -----------------------------------------------------------------------------------------------
// FileVideoSource (`--deneme-kaynak <file.h264|.h265>`)
// -----------------------------------------------------------------------------------------------

static MOCK_OWNER_EXIT_DELAY_MS: AtomicI64 = AtomicI64::new(0);

/// Test hook matching `GatewaySessionManager::setMockOwnerExitDelayForTest`.
pub fn set_mock_owner_exit_delay_for_test(delay: Duration) {
    MOCK_OWNER_EXIT_DELAY_MS.store(
        delay.as_millis().min(i64::MAX as u128) as i64,
        Ordering::Relaxed,
    );
}

fn load_mock_stream(path: &Path, codec: VideoCodec) -> Vec<AnnexBTestFrame> {
    match std::fs::read(path) {
        Ok(bytes) => split_annex_b_frames(&bytes, codec),
        Err(_) => Vec::new(),
    }
}

/// Factory backed by `--deneme-kaynak <x.h264|x.h265>` and its sibling codec file when present
/// (matches `GatewaySessionManager.cpp:218-230`).
pub struct FileVideoSourceFactory {
    h264_frames: Arc<Vec<AnnexBTestFrame>>,
    h265_frames: Arc<Vec<AnnexBTestFrame>>,
}

impl FileVideoSourceFactory {
    pub fn load(primary_path: &Path) -> Self {
        let hevc_first = is_hevc_path(primary_path);
        let mut sibling = PathBuf::from(primary_path);
        sibling.set_extension(if hevc_first { "h264" } else { "h265" });

        let (h264_path, h265_path) = if hevc_first {
            (sibling.as_path(), primary_path)
        } else {
            (primary_path, sibling.as_path())
        };

        let h264_frames = load_mock_stream(h264_path, VideoCodec::H264);
        let h265_frames = if h265_path.try_exists().unwrap_or(false) {
            load_mock_stream(h265_path, VideoCodec::H265)
        } else {
            Vec::new()
        };

        log::info(
            "gecit",
            format!(
                "deneme-kaynak yuklendi kare={} h265_kare={} yol_ok={}",
                h264_frames.len(),
                h265_frames.len(),
                !h264_frames.is_empty() || !h265_frames.is_empty()
            ),
        );

        Self {
            h264_frames: Arc::new(h264_frames),
            h265_frames: Arc::new(h265_frames),
        }
    }
}

impl VideoSourceFactory for FileVideoSourceFactory {
    fn supports_h264(&self) -> bool {
        !self.h264_frames.is_empty()
    }

    fn supports_h265(&self) -> bool {
        !self.h265_frames.is_empty()
    }

    fn is_mock(&self) -> bool {
        true
    }

    fn create(&self) -> Arc<dyn VideoSource> {
        Arc::new(FileVideoSource {
            h264_frames: Arc::clone(&self.h264_frames),
            h265_frames: Arc::clone(&self.h265_frames),
            stop_requested: Arc::new(AtomicBool::new(false)),
            idr_requested: Arc::new(AtomicBool::new(false)),
            worker: Mutex::new(None),
        })
    }
}

struct FileVideoSource {
    h264_frames: Arc<Vec<AnnexBTestFrame>>,
    h265_frames: Arc<Vec<AnnexBTestFrame>>,
    stop_requested: Arc<AtomicBool>,
    idr_requested: Arc<AtomicBool>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl VideoSource for FileVideoSource {
    fn start(&self, params: VideoSourceStartParams, sink: VideoSourceSink) -> Result<(), String> {
        let frames = match params.codec {
            VideoCodec::H265 => Arc::clone(&self.h265_frames),
            VideoCodec::H264 => Arc::clone(&self.h264_frames),
        };
        let stop_flag = Arc::clone(&self.stop_requested);
        let idr_flag = Arc::clone(&self.idr_requested);

        let handle = thread::Builder::new()
            .name(format!("mock-src-{}", params.short_id))
            .spawn(move || {
                run_file_source_loop(frames, stop_flag, idr_flag, sink);
            })
            .map_err(|e| format!("deneme kaynak is parcacigi baslatilamadi: {e}"))?;

        *self.worker.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle);
        Ok(())
    }

    fn request_idr(&self) -> bool {
        self.idr_requested.store(true, Ordering::Relaxed);
        true
    }

    fn set_downstream_loss(&self, _loss_fraction: f64) {
        // File source has no live encoder bitrate control.
    }

    fn send_controller(&self, _state: &ControllerState) {
        // File source ignores controller input.
    }

    fn stop(&self) {
        self.stop_requested.store(true, Ordering::Release);
        let handle = self.worker.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(h) = handle
            && h.thread().id() != thread::current().id()
        {
            let _ = h.join();
        }
    }
}

fn run_file_source_loop(
    frames: Arc<Vec<AnnexBTestFrame>>,
    stop_requested: Arc<AtomicBool>,
    idr_requested: Arc<AtomicBool>,
    sink: VideoSourceSink,
) {
    // Emit the same connecting stages a real PS5 session reports (matches C++ lines 767-772).
    for stage in [
        ConnectStage::PsnReach,
        ConnectStage::PsnPunch,
        ConnectStage::PsnData,
        ConnectStage::Connected,
    ] {
        if stop_requested.load(Ordering::Acquire) {
            break;
        }
        (sink.on_stage)(stage);
        thread::sleep(Duration::from_millis(60));
    }

    if frames.is_empty() {
        if !stop_requested.load(Ordering::Acquire) {
            (sink.on_ended)(SourceEndReason::Error(
                "Deneme video dosyası yüklenemedi.".to_string(),
            ));
        }
        apply_test_exit_delay();
        return;
    }

    const OPUS_SILENCE_20MS: [u8; 3] = [0xFC, 0xFF, 0xFE];
    let frame_interval = Duration::from_micros(16_667); // 60 fps
    let audio_interval = Duration::from_millis(20);
    let mut next_video = Instant::now();
    let mut next_audio = next_video;
    let mut frame_idx = 0usize;

    while !stop_requested.load(Ordering::Acquire) {
        let now = Instant::now();

        if !(sink.is_video_ready)() {
            thread::sleep(Duration::from_millis(10));
            next_video = Instant::now();
            next_audio = next_video;
            continue;
        }

        if idr_requested.swap(false, Ordering::Relaxed) {
            // Jump to the next IDR frame (or frame 0) so the browser gets a keyframe immediately.
            let mut jumped = false;
            for k in 0..frames.len() {
                let cand = (frame_idx + k) % frames.len();
                if frames[cand].is_idr {
                    frame_idx = cand;
                    jumped = true;
                    break;
                }
            }
            if !jumped {
                frame_idx = 0;
            }
        }

        if now >= next_video {
            let f = &frames[frame_idx];
            frame_idx = (frame_idx + 1) % frames.len();
            if !f.config_bytes.is_empty() {
                (sink.on_video)(VideoSampleKind::CodecConfig, &f.config_bytes, false, false);
            }
            (sink.on_video)(VideoSampleKind::AccessUnit, &f.frame_bytes, f.is_idr, false);

            next_video += frame_interval;
            if next_video + Duration::from_millis(100) < now {
                next_video = now + frame_interval;
            }
        }

        if now >= next_audio {
            (sink.on_audio)(&OPUS_SILENCE_20MS, 960);
            next_audio += audio_interval;
            if next_audio + Duration::from_millis(100) < now {
                next_audio = now + audio_interval;
            }
        }

        let next_wake = next_video.min(next_audio);
        let now2 = Instant::now();
        let wait = next_wake
            .saturating_duration_since(now2)
            .clamp(Duration::from_micros(200), frame_interval);
        thread::sleep(wait);
    }

    apply_test_exit_delay();
}

fn apply_test_exit_delay() {
    let delay_ms = MOCK_OWNER_EXIT_DELAY_MS.load(Ordering::Relaxed);
    if delay_ms > 0 {
        thread::sleep(Duration::from_millis(delay_ms as u64));
    }
}
