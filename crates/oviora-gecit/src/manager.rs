// SPDX-License-Identifier: GPL-3.0-only

//! Asynchronous PHP gateway HTTP/TLS client (`reqwest` + `rustls` system verifier) and
//! `GatewaySessionManager` (session admission, non-blocking reaping, 5-second stats &
//! capacity reporting, and `VideoSource` coordination).
//!
//! Port of `apps/oviora-gecit/PhpGatewayClient.cpp/.h` and
//! `apps/oviora-gecit/GatewaySessionManager.cpp/.h`.

use crate::capacity::{
    CapacityEstimator, CapacityReport, ConnectStage, web_connect_stage, web_connect_stage_rank,
};
use crate::config::GatewayConfig;
use crate::log;
use crate::php_client::{
    capacity_body, parse_poll_response, poll_backoff_ms, poll_body, request_headers, signal_body,
    state_body, stats_body,
};
use crate::protocol::{
    ControllerState, GwJob, GwSignalJob, GwStartJob, KumandaParseResult, KumandaSeqTracker,
    normalize_start_video, parse_kumanda_packet, short_wsid,
};
use crate::relay_cache::{VideoCodec, VideoRelayCache, parse_video_codec, video_codec_name};
use crate::session::{WebRtcGatewaySession, WebRtcSessionCallbacks};
use crate::video_source::{
    FileVideoSourceFactory, PsnStartCredentials, SourceEndReason, VideoSampleKind, VideoSource,
    VideoSourceFactory, VideoSourceSink, VideoSourceStartParams,
};

use reqwest::header::{CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use tokio::sync::Notify;
use zeroize::{Zeroize, Zeroizing};

/// Contract v3 G: how long the source start waits for the browser's offer to pick H.265 vs H.264.
const CODEC_DECISION_WAIT: Duration = Duration::from_millis(2000);

/// Checks whether the `rustls` + platform-verifier TLS backend initializes cleanly
/// (Rust counterpart of `QSslSocket::supportsSsl()`).
pub fn tls_backend_available() -> bool {
    reqwest::Client::builder().build().is_ok()
}

// -----------------------------------------------------------------------------------------------
// PhpGatewayClient (reqwest + rustls)
// -----------------------------------------------------------------------------------------------

struct PhpClientInner {
    api_url: String,
    gateway_key: Zeroizing<String>,
    node_name: String,
    public_address: String,
    http: reqwest::Client,
    polling: AtomicBool,
    stop_notify: Notify,
    rt_handle: tokio::runtime::Handle,
}

/// Async HTTP/HTTPS client talking to PHP `api.php` (port of `apps/oviora-gecit/PhpGatewayClient.cpp`).
///
/// Uses `reqwest` with `rustls` + `rustls-platform-verifier` (Windows system certificate store,
/// matching Qt's `qschannelbackend.dll`). Every request carries `X-Oviora-Gecit`, `X-Oviora-Dugum`,
/// and `User-Agent: OvioraGecit/1`.
pub struct PhpGatewayClient {
    inner: Arc<PhpClientInner>,
    /// Keeps an internal Tokio runtime alive when constructed outside an existing Tokio runtime.
    _owned_rt: Option<tokio::runtime::Runtime>,
}

impl PhpGatewayClient {
    pub fn new(config: &GatewayConfig) -> Result<Self, String> {
        let http = reqwest::Client::builder()
            .build()
            .map_err(|e| format!("HTTP/TLS istemcisi olusturulamadi: {e}"))?;

        let (rt_handle, owned_rt) = match tokio::runtime::Handle::try_current() {
            Ok(h) => (h, None),
            Err(_) => {
                let rt = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build()
                    .map_err(|e| format!("tokio runtime olusturulamadi: {e}"))?;
                let h = rt.handle().clone();
                (h, Some(rt))
            }
        };

        Ok(Self {
            inner: Arc::new(PhpClientInner {
                api_url: config.api_url.clone(),
                gateway_key: Zeroizing::new(config.gateway_key.clone()),
                node_name: config.node_name.clone(),
                public_address: config.public_address.clone(),
                http,
                polling: AtomicBool::new(false),
                stop_notify: Notify::new(),
                rt_handle,
            }),
            _owned_rt: owned_rt,
        })
    }

    pub fn runtime_handle(&self) -> tokio::runtime::Handle {
        self.inner.rt_handle.clone()
    }

    /// Starts the `gw_poll` long-polling loop, invoking `on_jobs` whenever PHP returns jobs.
    pub fn start_polling<F>(&self, on_jobs: F)
    where
        F: Fn(Vec<GwJob>) + Send + Sync + 'static,
    {
        if self.inner.polling.swap(true, Ordering::AcqRel) {
            return;
        }
        let inner = Arc::clone(&self.inner);
        let on_jobs = Arc::new(on_jobs);
        self.inner.rt_handle.spawn(async move {
            poll_loop(inner, on_jobs).await;
        });
    }

    /// Stops the `gw_poll` loop promptly.
    pub fn stop_polling(&self) {
        self.inner.polling.store(false, Ordering::Release);
        self.inner.stop_notify.notify_waiters();
    }

    pub fn send_signal(&self, wsid: &str, data_json: &str) {
        let Ok(body) = signal_body(wsid, data_json) else {
            return;
        };
        self.post_action(body, "gw_signal", Duration::from_secs(4));
    }

    pub fn send_state(&self, wsid: &str, state: &str, error: &str, stage: &str) {
        let body = state_body(wsid, state, error, stage);
        self.post_action(body, "gw_state", Duration::from_secs(4));
    }

    pub fn send_stats(&self, wsid: &str, kbps: i32, fps: f64, rtt_ms: i32, loss: f64, codec: &str) {
        let body = stats_body(wsid, kbps, fps, rtt_ms, loss, codec);
        self.post_action(body, "gw_stats", Duration::from_secs(4));
    }

    pub fn send_capacity(&self, report: &CapacityReport) {
        let body = capacity_body(report, &self.inner.public_address);
        self.post_action(body, "gw_capacity", Duration::from_secs(4));
    }

    fn post_action(&self, json_body: String, op_tag: &'static str, timeout: Duration) {
        let inner = Arc::clone(&self.inner);
        self.inner.rt_handle.spawn(async move {
            let headers = build_headers(&inner.gateway_key, &inner.node_name);
            let res = inner
                .http
                .post(&inner.api_url)
                .headers(headers)
                .timeout(timeout)
                .body(json_body)
                .send()
                .await;
            match res {
                Ok(resp) => {
                    let status = resp.status().as_u16();
                    if status >= 400 {
                        log::warn("gecit-php", format!("{op_tag} failed http={status} err=0"));
                    }
                }
                Err(e) => {
                    log::warn("gecit-php", format!("{op_tag} failed http=0 err={e}"));
                }
            }
        });
    }
}

impl Drop for PhpGatewayClient {
    fn drop(&mut self) {
        self.stop_polling();
    }
}

fn build_headers(key: &str, node: &str) -> HeaderMap {
    let mut map = HeaderMap::new();
    map.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    for (name, value) in request_headers(key, node) {
        if let (Ok(hn), Ok(hv)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(&value),
        ) {
            map.insert(hn, hv);
        }
    }
    map
}

async fn poll_loop(inner: Arc<PhpClientInner>, on_jobs: Arc<dyn Fn(Vec<GwJob>) + Send + Sync>) {
    let mut last_event_id: i64 = 0;
    let mut consecutive_errors: i32 = 0;

    while inner.polling.load(Ordering::Acquire) {
        let body = poll_body(last_event_id);
        let headers = build_headers(&inner.gateway_key, &inner.node_name);

        let req_fut = inner
            .http
            .post(&inner.api_url)
            .headers(headers)
            .timeout(Duration::from_secs(5))
            .body(body)
            .send();

        let resp_res = tokio::select! {
            biased;
            _ = inner.stop_notify.notified() => break,
            r = req_fut => r,
        };

        if !inner.polling.load(Ordering::Acquire) {
            break;
        }

        let resp = match resp_res {
            Ok(r) if r.status().as_u16() < 400 => r,
            Ok(r) => {
                let status = r.status().as_u16();
                consecutive_errors += 1;
                if consecutive_errors == 1 || consecutive_errors % 10 == 0 {
                    log::warn(
                        "gecit-php",
                        format!("gw_poll failed http={status} err=0 count={consecutive_errors}"),
                    );
                }
                sleep_or_stop(
                    &inner,
                    Duration::from_millis(poll_backoff_ms(consecutive_errors)),
                )
                .await;
                continue;
            }
            Err(e) => {
                consecutive_errors += 1;
                if consecutive_errors == 1 || consecutive_errors % 10 == 0 {
                    log::warn(
                        "gecit-php",
                        format!("gw_poll failed http=0 err={e} count={consecutive_errors}"),
                    );
                }
                sleep_or_stop(
                    &inner,
                    Duration::from_millis(poll_backoff_ms(consecutive_errors)),
                )
                .await;
                continue;
            }
        };

        let bytes_res = tokio::select! {
            biased;
            _ = inner.stop_notify.notified() => break,
            b = resp.bytes() => b,
        };

        if !inner.polling.load(Ordering::Acquire) {
            break;
        }

        let mut raw = match bytes_res {
            Ok(b) => b.to_vec(),
            Err(e) => {
                consecutive_errors += 1;
                if consecutive_errors == 1 || consecutive_errors % 10 == 0 {
                    log::warn(
                        "gecit-php",
                        format!("gw_poll failed http=0 err={e} count={consecutive_errors}"),
                    );
                }
                sleep_or_stop(
                    &inner,
                    Duration::from_millis(poll_backoff_ms(consecutive_errors)),
                )
                .await;
                continue;
            }
        };

        consecutive_errors = 0;
        let parsed = match std::str::from_utf8(&raw) {
            Ok(text) => parse_poll_response(text).map_err(|e| e.to_string()),
            Err(_) => Err("gw_poll yaniti gecerli UTF-8 degil".to_string()),
        };
        // Wipe response buffer right after parsing because `start` jobs contain PSN tokens.
        raw.zeroize();

        match parsed {
            Ok(res) => {
                if res.last > last_event_id {
                    last_event_id = res.last;
                }
                if !res.jobs.is_empty() {
                    on_jobs(res.jobs);
                }
            }
            Err(err) => {
                log::warn("gecit-php", format!("gw_poll parse error: {err}"));
                sleep_or_stop(&inner, Duration::from_millis(500)).await;
            }
        }
    }
}

async fn sleep_or_stop(inner: &PhpClientInner, dur: Duration) {
    tokio::select! {
        biased;
        _ = inner.stop_notify.notified() => {}
        _ = tokio::time::sleep(dur) => {}
    }
}

// -----------------------------------------------------------------------------------------------
// Windows NIC outbound octets (isolated FFI matching GatewaySessionManager.cpp:33-47)
// -----------------------------------------------------------------------------------------------

#[cfg(windows)]
#[allow(unsafe_code)]
fn nic_out_octets() -> Option<u64> {
    use windows_sys::Win32::Foundation::NO_ERROR;
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        FreeMibTable, GetIfTable2, IF_TYPE_SOFTWARE_LOOPBACK, MIB_IF_TABLE2,
    };
    use windows_sys::Win32::NetworkManagement::Ndis::IfOperStatusUp;

    let mut table: *mut MIB_IF_TABLE2 = std::ptr::null_mut();
    // SAFETY: `GetIfTable2` writes an OS-allocated `MIB_IF_TABLE2` pointer into `table` on
    // `NO_ERROR`, which we read within `0..NumEntries` and always release via `FreeMibTable`.
    let rc = unsafe { GetIfTable2(&mut table) };
    if rc != NO_ERROR || table.is_null() {
        return None;
    }

    let mut sum = 0u64;
    let mut any = false;
    // SAFETY: `table` is non-null and valid until `FreeMibTable`. `Table` is a flexible array
    // of length `NumEntries`.
    unsafe {
        let count = (*table).NumEntries as usize;
        let rows = std::slice::from_raw_parts((*table).Table.as_ptr(), count);
        for row in rows {
            if row.Type == IF_TYPE_SOFTWARE_LOOPBACK || row.OperStatus != IfOperStatusUp {
                continue;
            }
            // Bit 0: HardwareInterface, Bit 1: FilterInterface (MIB_IF_ROW2 bitfield layout).
            let flags = row.InterfaceAndOperStatusFlags._bitfield;
            let is_hardware = (flags & 0x01) != 0;
            let is_filter = (flags & 0x02) != 0;
            if !is_hardware || is_filter {
                continue;
            }
            sum = sum.saturating_add(row.OutOctets);
            any = true;
        }
        FreeMibTable(table.cast());
    }
    any.then_some(sum)
}

#[cfg(not(windows))]
fn nic_out_octets() -> Option<u64> {
    None
}

// -----------------------------------------------------------------------------------------------
// GatewaySessionManager
// -----------------------------------------------------------------------------------------------

struct InputState {
    seq_tracker: KumandaSeqTracker,
    controller: ControllerState,
    last_input_at: Option<Instant>,
}

struct StatsTracker {
    best_rtt_ms: i32,
    last_stats_at: Instant,
    last_stats_bytes: u64,
    last_stats_frames: u64,
}

struct ActiveSession {
    wsid: String,
    short_id: String,
    reserved_kbps: u64,
    webrtc: Arc<WebRtcGatewaySession>,
    video_cache: Mutex<VideoRelayCache>,
    input: Mutex<InputState>,
    stats: Mutex<StatsTracker>,
    stop_requested: AtomicBool,
    idr_requested: AtomicBool,
    canli_sent: AtomicBool,
    last_ps5_loss_bits: AtomicU64,
    stage_rank: AtomicU8,
    started_at: Instant,
    source: Mutex<Option<Arc<dyn VideoSource>>>,
    owner_thread: Mutex<Option<thread::JoinHandle<()>>>,
}

struct CapacityState {
    estimator: CapacityEstimator,
    last_nic_octets: Option<u64>,
    stopped_bytes: u64,
    last_capacity_at: Instant,
}

struct ReaperState {
    running: Mutex<usize>,
    cv: Condvar,
}

struct ManagerInner {
    config: GatewayConfig,
    php: Arc<PhpGatewayClient>,
    source_factory: Option<Arc<dyn VideoSourceFactory>>,
    capacity: Mutex<CapacityState>,
    reapers: Arc<ReaperState>,
    sessions: Mutex<HashMap<String, Arc<ActiveSession>>>,
    shutting_down: AtomicBool,
    stop_timer_notify: Notify,
}

/// Coordinates active WebRTC <-> `VideoSource` (mock file or future PS5 C ABI) sessions,
/// publishes 5-second stats & capacity reports, and reaps stopped sessions off the polling path.
pub struct GatewaySessionManager {
    inner: Arc<ManagerInner>,
}

impl GatewaySessionManager {
    /// Creates a new manager using an optional `--deneme-kaynak` file path.
    pub fn new(
        config: &GatewayConfig,
        php: Arc<PhpGatewayClient>,
        mock_h264_path: Option<&Path>,
    ) -> Self {
        let factory: Option<Arc<dyn VideoSourceFactory>> = mock_h264_path
            .map(|p| Arc::new(FileVideoSourceFactory::load(p)) as Arc<dyn VideoSourceFactory>);
        Self::with_source_factory(config, php, factory)
    }

    /// Creates a new manager with a custom `VideoSourceFactory` (enables C ABI PS5 backend injection).
    pub fn with_source_factory(
        config: &GatewayConfig,
        php: Arc<PhpGatewayClient>,
        source_factory: Option<Arc<dyn VideoSourceFactory>>,
    ) -> Self {
        // Clone config without copying the secret key (PhpGatewayClient already owns its copy).
        let mut cfg_copy = GatewayConfig {
            api_url: config.api_url.clone(),
            key_file_path: config.key_file_path.clone(),
            udp_begin: config.udp_begin,
            udp_end: config.udp_end,
            stun_servers: config.stun_servers.clone(),
            max_sessions: config.max_sessions,
            uplink_kbps: config.uplink_kbps,
            node_name: config.node_name.clone(),
            public_address: config.public_address.clone(),
            gateway_key: String::new(),
        };
        cfg_copy.wipe_key();

        let inner = Arc::new(ManagerInner {
            capacity: Mutex::new(CapacityState {
                estimator: CapacityEstimator::new(cfg_copy.uplink_kbps, cfg_copy.max_sessions),
                last_nic_octets: nic_out_octets(),
                stopped_bytes: 0,
                last_capacity_at: Instant::now(),
            }),
            config: cfg_copy,
            php: Arc::clone(&php),
            source_factory,
            reapers: Arc::new(ReaperState {
                running: Mutex::new(0),
                cv: Condvar::new(),
            }),
            sessions: Mutex::new(HashMap::new()),
            shutting_down: AtomicBool::new(false),
            stop_timer_notify: Notify::new(),
        });

        // Send initial capacity report immediately, then tick every 5 seconds.
        let timer_inner = Arc::clone(&inner);
        php.runtime_handle().spawn(async move {
            if !timer_inner.shutting_down.load(Ordering::Acquire) {
                let rep = timer_inner
                    .capacity
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .estimator
                    .report();
                timer_inner.php.send_capacity(&rep);
            }
            let mut interval = tokio::time::interval(Duration::from_secs(5));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            interval.tick().await; // consume immediate tick
            loop {
                tokio::select! {
                    biased;
                    _ = timer_inner.stop_timer_notify.notified() => break,
                    _ = interval.tick() => {
                        if timer_inner.shutting_down.load(Ordering::Acquire) {
                            break;
                        }
                        publish_stats(&timer_inner);
                    }
                }
            }
        });

        Self { inner }
    }

    /// Processes a batch of jobs received from `gw_poll`.
    pub fn handle_jobs(&self, jobs: Vec<GwJob>) {
        for job in jobs {
            match job {
                GwJob::Start(start) => start_session(&self.inner, start),
                GwJob::Signal(sig) => signal_session(&self.inner, &sig),
                GwJob::Stop(stop) => stop_session(&self.inner, &stop.wsid, &stop.reason, true),
            }
        }
    }

    pub fn active_count(&self) -> usize {
        self.inner
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }

    pub fn pending_stops(&self) -> usize {
        *self
            .inner
            .reapers
            .running
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    pub fn capacity_report(&self) -> CapacityReport {
        self.inner
            .capacity
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .estimator
            .report()
    }

    /// Stops all sessions and waits up to `wait` for background reapers to finish.
    pub fn shutdown_all(&self, wait: Duration) -> bool {
        shutdown_all_inner(&self.inner, wait)
    }
}

impl Drop for GatewaySessionManager {
    fn drop(&mut self) {
        if !self.inner.shutting_down.load(Ordering::Acquire) {
            let _ = shutdown_all_inner(&self.inner, Duration::from_secs(10));
        }
    }
}

fn shutdown_all_inner(inner: &Arc<ManagerInner>, wait: Duration) -> bool {
    inner.shutting_down.store(true, Ordering::Release);
    inner.stop_timer_notify.notify_waiters();

    let ids: Vec<String> = inner
        .sessions
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .keys()
        .cloned()
        .collect();
    for id in ids {
        stop_session(inner, &id, "gateway shutdown", false);
    }

    let running = inner
        .reapers
        .running
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let (guard, _) = inner
        .reapers
        .cv
        .wait_timeout_while(running, wait, |r| *r > 0)
        .unwrap_or_else(|e| e.into_inner());
    let done = *guard == 0;
    if !done {
        log::warn(
            "gecit",
            format!("{} oturum {} ms icinde durmadi", *guard, wait.as_millis()),
        );
    }
    done
}

fn start_session(inner: &Arc<ManagerInner>, mut job: GwStartJob) {
    let short_id = short_wsid(&job.wsid);
    if inner.shutting_down.load(Ordering::Acquire) {
        job.wipe_token();
        return;
    }

    {
        let sessions = inner.sessions.lock().unwrap_or_else(|e| e.into_inner());
        if sessions.contains_key(&job.wsid) {
            log::warn(
                "gecit",
                format!("wsid={short_id} already active, ignoring duplicate start"),
            );
            job.wipe_token();
            return;
        }
        if sessions.len() >= inner.config.max_sessions {
            log::warn(
                "gecit",
                format!(
                    "wsid={short_id} rejected: maxSessions={} reached",
                    inner.config.max_sessions
                ),
            );
            inner
                .php
                .send_state(&job.wsid, "hata", "Geçit kapasitesi dolu.", "");
            job.wipe_token();
            return;
        }
    }

    let is_mock = inner.source_factory.as_ref().is_some_and(|f| f.is_mock());

    if !is_mock {
        if job.psn_duid.is_empty() || job.psn_token.is_empty() || job.psn_account_id_b64.is_empty()
        {
            log::warn("gecit", format!("wsid={short_id} invalid PSN parameters"));
            inner
                .php
                .send_state(&job.wsid, "hata", "PSN oturum bilgileri geçersiz.", "");
            job.wipe_token();
            return;
        }
        if inner.source_factory.is_none() {
            log::warn(
                "gecit",
                format!("wsid={short_id} PS5 video kaynagi bagli degil"),
            );
            inner.php.send_state(
                &job.wsid,
                "hata",
                "PS5 kaynağı bu derlemede bağlı değil.",
                "",
            );
            job.wipe_token();
            return;
        }
    }

    normalize_start_video(&mut job);
    let wanted_codec = parse_video_codec(&job.codec).unwrap_or(VideoCodec::H264);
    let reserved_kbps = CapacityEstimator::reserve_kbps(job.bitrate_kbps);

    let wsid = job.wsid.clone();

    // Build session via OnceLock-like late binding of weak ref for callbacks.
    let session_slot: Arc<Mutex<Option<std::sync::Weak<ActiveSession>>>> =
        Arc::new(Mutex::new(None));

    let inner_sig = Arc::clone(inner);
    let wsid_sig = wsid.clone();
    let short_conn = short_id.clone();
    let inner_disc = Arc::clone(inner);
    let wsid_disc = wsid.clone();
    let short_disc = short_id.clone();
    let slot_pli = Arc::clone(&session_slot);
    let slot_kum = Arc::clone(&session_slot);
    let inner_bye = Arc::clone(inner);
    let wsid_bye = wsid.clone();
    let short_bye = short_id.clone();

    let cb = WebRtcSessionCallbacks {
        on_local_signal: Some(Arc::new(move |signal_json: String| {
            if !inner_sig.shutting_down.load(Ordering::Acquire) {
                inner_sig.php.send_signal(&wsid_sig, &signal_json);
            }
        })),
        on_connected: Some(Arc::new(move || {
            log::info("gecit", format!("wsid={short_conn} webrtc connected"));
        })),
        on_disconnected: Some(Arc::new(move |reason: String| {
            log::info(
                "gecit",
                format!("wsid={short_disc} webrtc ended ({reason})"),
            );
            let mgr = Arc::clone(&inner_disc);
            let w = wsid_disc.clone();
            // Dispatch off WebRtc callback to avoid closing session from inside its own loop.
            mgr.php.runtime_handle().spawn(async move {
                stop_session(&mgr, &w, "webrtc disconnected", true);
            });
        })),
        on_pli_requested: Some(Arc::new(move || {
            if let Some(weak) = slot_pli.lock().unwrap_or_else(|e| e.into_inner()).as_ref()
                && let Some(s) = weak.upgrade()
            {
                s.idr_requested.store(true, Ordering::Relaxed);
                if let Some(src) = s.source.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                    let _ = src.request_idr();
                }
            }
        })),
        on_kumanda: Some(Arc::new(move |data: &[u8]| {
            if let Some(weak) = slot_kum.lock().unwrap_or_else(|e| e.into_inner()).as_ref()
                && let Some(s) = weak.upgrade()
            {
                let inp = &mut *s.input.lock().unwrap_or_else(|e| e.into_inner());
                let res = parse_kumanda_packet(data, &mut inp.seq_tracker, &mut inp.controller);
                if matches!(
                    res,
                    KumandaParseResult::UpdatedState | KumandaParseResult::UpdatedTouches
                ) {
                    inp.last_input_at = Some(Instant::now());
                }
            }
        })),
        on_bye: Some(Arc::new(move || {
            log::info(
                "gecit",
                format!("wsid={short_bye} bye received from browser"),
            );
            let mgr = Arc::clone(&inner_bye);
            let w = wsid_bye.clone();
            mgr.php.runtime_handle().spawn(async move {
                stop_session(&mgr, &w, "browser bye", true);
            });
        })),
        on_browser_stats: None,
        on_congestion_hook: None,
    };

    let webrtc = Arc::new(WebRtcGatewaySession::new(&wsid, &inner.config, cb));
    webrtc.set_requested_video_codec(wanted_codec);
    webrtc.set_video_profile_hint(job.width, job.height, job.fps, job.bitrate_kbps);

    let now = Instant::now();
    let session = Arc::new(ActiveSession {
        wsid: wsid.clone(),
        short_id: short_id.clone(),
        reserved_kbps,
        webrtc,
        video_cache: Mutex::new(VideoRelayCache::new(VideoCodec::H264)),
        input: Mutex::new(InputState {
            seq_tracker: KumandaSeqTracker::new(),
            controller: ControllerState::default(),
            last_input_at: None,
        }),
        stats: Mutex::new(StatsTracker {
            best_rtt_ms: -1,
            last_stats_at: now,
            last_stats_bytes: 0,
            last_stats_frames: 0,
        }),
        stop_requested: AtomicBool::new(false),
        idr_requested: AtomicBool::new(false),
        canli_sent: AtomicBool::new(false),
        last_ps5_loss_bits: AtomicU64::new(0.0f64.to_bits()),
        stage_rank: AtomicU8::new(0),
        started_at: now,
        source: Mutex::new(None),
        owner_thread: Mutex::new(None),
    });

    *session_slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::downgrade(&session));

    {
        let mut sessions = inner.sessions.lock().unwrap_or_else(|e| e.into_inner());
        sessions.insert(wsid.clone(), Arc::clone(&session));
    }

    log::info(
        "gecit",
        format!(
            "wsid={short_id} starting ({}x{}@{} {}kbps codec={} mock={is_mock})",
            job.width,
            job.height,
            job.fps,
            job.bitrate_kbps,
            video_codec_name(wanted_codec)
        ),
    );
    inner.php.send_state(&wsid, "baglaniyor", "", "");

    let owner_inner = Arc::clone(inner);
    let owner_session = Arc::clone(&session);
    if let Ok(handle) = thread::Builder::new()
        .name(format!("owner-{short_id}"))
        .spawn(move || {
            run_session_owner(owner_inner, owner_session, job);
        })
    {
        *session
            .owner_thread
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(handle);
    }
}

fn run_session_owner(inner: Arc<ManagerInner>, session: Arc<ActiveSession>, mut job: GwStartJob) {
    let Some(factory) = inner.source_factory.as_ref() else {
        job.wipe_token();
        return;
    };
    let is_mock = factory.is_mock();
    let want_h265 = parse_video_codec(&job.codec).unwrap_or(VideoCodec::H264) == VideoCodec::H265;
    // The PSN route goes to a real PS5 source only (moved, not copied: the token is zeroized when dropped)
    let psn = (!is_mock).then(|| PsnStartCredentials {
        duid: job.psn_duid.clone(),
        account_id_b64: job.psn_account_id_b64.clone(),
        token: std::mem::take(&mut job.psn_token),
    });
    job.wipe_token();

    // Contract v3 G: wait up to 2 s for browser offer when both H.265 and H.264 are available.
    let codec = if want_h265 && factory.supports_h265() && factory.supports_h264() {
        session.webrtc.wait_for_video_codec(CODEC_DECISION_WAIT)
    } else {
        let pick_h265 = factory.supports_h265() && (want_h265 || !factory.supports_h264());
        session.webrtc.lock_video_codec(if pick_h265 {
            VideoCodec::H265
        } else {
            VideoCodec::H264
        })
    };

    if session.stop_requested.load(Ordering::Acquire) {
        return;
    }

    {
        let mut cache = session
            .video_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        cache.set_codec(codec);
    }
    log::info(
        "gecit",
        format!(
            "wsid={} {} video codec {}",
            session.short_id,
            if is_mock { "mock" } else { "PS5" },
            video_codec_name(codec)
        ),
    );

    let source = factory.create();
    *session.source.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::clone(&source));

    let s_video = Arc::clone(&session);
    let inner_video = Arc::clone(&inner);
    let s_audio = Arc::clone(&session);
    let s_stage = Arc::clone(&session);
    let inner_stage = Arc::clone(&inner);
    let s_rumble = Arc::clone(&session);
    let s_loss = Arc::clone(&session);
    let s_ready = Arc::clone(&session);
    let s_end = Arc::clone(&session);
    let inner_end = Arc::clone(&inner);

    let sink = VideoSourceSink {
        on_video: Arc::new(move |kind, bytes, is_idr, lost_or_recovered| {
            if s_video.stop_requested.load(Ordering::Acquire) {
                return;
            }
            let out_pkt = {
                let mut cache = s_video
                    .video_cache
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if kind == VideoSampleKind::CodecConfig {
                    cache.set_config(bytes);
                    return;
                }
                let pkt = cache.process_access_unit(bytes, is_idr, lost_or_recovered);
                if lost_or_recovered || (cache.waiting_for_idr() && !is_idr) {
                    s_video.idr_requested.store(true, Ordering::Relaxed);
                }
                pkt
            };
            if let Some(pkt) = out_pkt
                && !pkt.is_empty()
                && s_video.webrtc.send_video_frame(&pkt)
                && !s_video.canli_sent.swap(true, Ordering::AcqRel)
            {
                log::info(
                    "gecit",
                    format!(
                        "wsid={} {}first frame sent (canli)",
                        s_video.short_id,
                        if is_mock { "mock " } else { "" }
                    ),
                );
                s_video.webrtc.send_state("canli");
                if !inner_video.shutting_down.load(Ordering::Acquire) {
                    inner_video.php.send_state(&s_video.wsid, "canli", "", "");
                }
            }
        }),
        on_audio: Arc::new(move |opus, frame_samples| {
            if s_audio.stop_requested.load(Ordering::Acquire) {
                return;
            }
            s_audio.webrtc.send_audio_packet(
                opus,
                if frame_samples > 0 {
                    frame_samples
                } else {
                    480
                },
            );
        }),
        on_stage: Arc::new(move |stage| {
            report_stage(&inner_stage, &s_stage, stage);
        }),
        on_rumble: Arc::new(move |left, right| {
            s_rumble.webrtc.send_rumble(left, right);
        }),
        on_ps5_loss: Arc::new(move |loss| {
            s_loss
                .last_ps5_loss_bits
                .store(loss.to_bits(), Ordering::Relaxed);
        }),
        is_video_ready: Arc::new(move || s_ready.webrtc.is_video_ready()),
        on_ended: Arc::new(move |reason| {
            if s_end.stop_requested.load(Ordering::Acquire) {
                return;
            }
            match reason {
                SourceEndReason::NormalEnd => {
                    s_end.webrtc.send_state("bitti");
                    if !inner_end.shutting_down.load(Ordering::Acquire) {
                        inner_end.php.send_state(&s_end.wsid, "bitti", "", "");
                    }
                }
                SourceEndReason::Error(err_msg) => {
                    s_end.webrtc.send_error(&err_msg);
                    s_end.webrtc.send_state("hata");
                    if !inner_end.shutting_down.load(Ordering::Acquire) {
                        inner_end.php.send_state(&s_end.wsid, "hata", &err_msg, "");
                    }
                }
            }
            let mgr = Arc::clone(&inner_end);
            let wsid = s_end.wsid.clone();
            mgr.php.runtime_handle().spawn(async move {
                stop_session(&mgr, &wsid, "source ended", false);
            });
        }),
    };

    let start_params = VideoSourceStartParams {
        wsid: session.wsid.clone(),
        short_id: session.short_id.clone(),
        codec,
        width: job.width,
        height: job.height,
        fps: job.fps,
        bitrate_kbps: job.bitrate_kbps.clamp(1_000, 100_000),
        psn,
    };

    if let Err(err_msg) = source.start(start_params, sink) {
        log::warn(
            "gecit",
            format!("wsid={} source start failed: {err_msg}", session.short_id),
        );
        session.webrtc.send_error(&err_msg);
        session.webrtc.send_state("hata");
        if !inner.shutting_down.load(Ordering::Acquire) {
            inner.php.send_state(&session.wsid, "hata", &err_msg, "");
        }
        let mgr = Arc::clone(&inner);
        let wsid = session.wsid.clone();
        mgr.php.runtime_handle().spawn(async move {
            stop_session(&mgr, &wsid, "source start failed", false);
        });
        return;
    }

    // Control loop: IDR forwarding (500 ms rate limit), controller staleness (100 ms / 4 ms cadence),
    // and downstream browser loss reporting (1 s cadence).
    let mut next_controller = Instant::now();
    let mut last_idr_sent = Instant::now()
        .checked_sub(Duration::from_secs(1))
        .unwrap_or_else(Instant::now);
    let mut next_loss_report = Instant::now();

    while !session.stop_requested.load(Ordering::Acquire) {
        let now = Instant::now();

        if session.idr_requested.swap(false, Ordering::Relaxed) {
            if now.saturating_duration_since(last_idr_sent) >= Duration::from_millis(500) {
                if source.request_idr() {
                    last_idr_sent = now;
                    if is_mock {
                        session
                            .video_cache
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .require_keyframe();
                    }
                } else {
                    session.idr_requested.store(true, Ordering::Relaxed);
                }
            } else {
                session.idr_requested.store(true, Ordering::Relaxed);
            }
        }

        if now >= next_controller {
            let state = {
                let mut inp = session.input.lock().unwrap_or_else(|e| e.into_inner());
                if inp
                    .last_input_at
                    .is_some_and(|t| now.saturating_duration_since(t) <= Duration::from_millis(100))
                {
                    inp.controller
                } else {
                    inp.controller = ControllerState::default();
                    ControllerState::default()
                }
            };
            source.send_controller(&state);
            next_controller = now + Duration::from_millis(4);
        }

        if now >= next_loss_report {
            let loss = session.webrtc.stats().rr_loss;
            source.set_downstream_loss(if loss >= 0.01 { loss } else { 0.0 });
            next_loss_report = now + Duration::from_secs(1);
        }

        thread::sleep(Duration::from_millis(4));
    }

    source.stop();
}

fn report_stage(inner: &Arc<ManagerInner>, session: &Arc<ActiveSession>, stage: ConnectStage) {
    let name = web_connect_stage(stage as i32);
    let Some(rank) = web_connect_stage_rank(name) else {
        return;
    };
    let mut prev = session.stage_rank.load(Ordering::Acquire);
    loop {
        if rank <= prev {
            return;
        }
        match session.stage_rank.compare_exchange_weak(
            prev,
            rank,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => break,
            Err(actual) => prev = actual,
        }
    }
    if session.stop_requested.load(Ordering::Acquire) || session.canli_sent.load(Ordering::Acquire)
    {
        return;
    }
    log::info("gecit", format!("wsid={} asama {name}", session.short_id));
    if !inner.shutting_down.load(Ordering::Acquire) {
        inner.php.send_state(&session.wsid, "baglaniyor", "", name);
    }
}

fn signal_session(inner: &Arc<ManagerInner>, job: &GwSignalJob) {
    let session = inner
        .sessions
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&job.wsid)
        .cloned();
    let Some(session) = session else {
        return;
    };
    if let Err(err) = session.webrtc.handle_remote_signal(&job.data) {
        log::warn(
            "gecit",
            format!("wsid={} signal rejected: {err}", session.short_id),
        );
        inner
            .php
            .send_state(&session.wsid, "hata", "WebRTC sinyalleşme hatası.", "");
        session.webrtc.send_error("WebRTC sinyalleşme hatası.");
        stop_session(inner, &session.wsid, "signal error", false);
    }
}

fn stop_session(inner: &Arc<ManagerInner>, wsid: &str, reason: &str, notify_php: bool) {
    let session = inner
        .sessions
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(wsid);
    let Some(session) = session else {
        return;
    };

    let dur_ms = session.started_at.elapsed().as_millis();
    log::info(
        "gecit",
        format!(
            "wsid={} stopping reason={} durationMs={dur_ms}",
            session.short_id,
            if reason.is_empty() { "none" } else { reason }
        ),
    );

    session.stop_requested.store(true, Ordering::Release);
    let st = session.webrtc.stats();
    let total = st.video_bytes_sent.saturating_add(st.audio_bytes_sent);
    let last_bytes = session
        .stats
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .last_stats_bytes;
    {
        let mut cap = inner.capacity.lock().unwrap_or_else(|e| e.into_inner());
        cap.stopped_bytes = cap
            .stopped_bytes
            .saturating_add(total.saturating_sub(last_bytes));
    }
    session.webrtc.send_state("bitti");
    if notify_php {
        inner.php.send_state(wsid, "bitti", "", "");
    }
    reap_async(Arc::clone(&inner.reapers), session);
}

fn reap_async(reapers: Arc<ReaperState>, session: Arc<ActiveSession>) {
    {
        let mut running = reapers.running.lock().unwrap_or_else(|e| e.into_inner());
        *running += 1;
    }
    let _ = thread::Builder::new()
        .name(format!("reap-{}", session.short_id))
        .spawn(move || {
            let began = Instant::now();
            session.webrtc.close();
            let handle = session
                .owner_thread
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            if let Some(h) = handle
                && h.thread().id() != thread::current().id()
            {
                let _ = h.join();
            }
            let took_ms = began.elapsed().as_millis();
            if took_ms >= 2000 {
                log::warn(
                    "gecit",
                    format!("wsid={} stop took {took_ms} ms", session.short_id),
                );
            }
            drop(session);
            {
                let mut running = reapers.running.lock().unwrap_or_else(|e| e.into_inner());
                *running = running.saturating_sub(1);
            }
            reapers.cv.notify_all();
        });
}

fn publish_stats(inner: &Arc<ManagerInner>) {
    struct Entry {
        wsid: String,
        kbps: i32,
        fps: f64,
        rtt_ms: i32,
        loss: f64,
        codec: &'static str,
    }

    let now = Instant::now();
    let mut batch = Vec::new();
    let mut sent_bytes = 0u64;
    let mut reserved_kbps = 0u64;
    let mut congested = 0usize;
    let session_count: usize;

    {
        let sessions = inner.sessions.lock().unwrap_or_else(|e| e.into_inner());
        session_count = sessions.len();
        batch.reserve(session_count);

        for (wsid, s) in sessions.iter() {
            let st = s.webrtc.stats();
            let total_bytes = st.video_bytes_sent.saturating_add(st.audio_bytes_sent);
            let ps5_loss = f64::from_bits(s.last_ps5_loss_bits.load(Ordering::Relaxed));

            let (kbps, fps) = {
                let mut tr = s.stats.lock().unwrap_or_else(|e| e.into_inner());
                let sec = now
                    .saturating_duration_since(tr.last_stats_at)
                    .as_secs_f64();
                let delta_bytes = total_bytes.saturating_sub(tr.last_stats_bytes);
                let delta_frames = st.video_frames_sent.saturating_sub(tr.last_stats_frames);
                sent_bytes = sent_bytes.saturating_add(delta_bytes);
                reserved_kbps = reserved_kbps.saturating_add(s.reserved_kbps);
                if st.rtt_ms > 0 && (tr.best_rtt_ms <= 0 || st.rtt_ms < tr.best_rtt_ms) {
                    tr.best_rtt_ms = st.rtt_ms;
                }
                if CapacityEstimator::session_congested(
                    st.rtt_ms,
                    tr.best_rtt_ms,
                    ps5_loss.max(st.rr_loss),
                ) {
                    congested += 1;
                }
                let kbps = if sec > 0.05 {
                    ((delta_bytes as f64) * 8.0 / 1000.0 / sec).round() as i32
                } else {
                    0
                };
                let fps = if sec > 0.05 {
                    (delta_frames as f64) / sec
                } else {
                    0.0
                };
                tr.last_stats_at = now;
                tr.last_stats_bytes = total_bytes;
                tr.last_stats_frames = st.video_frames_sent;
                (kbps, fps)
            };

            let loss = if st.rr_loss >= 0.0 {
                st.rr_loss
            } else {
                ps5_loss
            };
            let codec = match s.webrtc.video_codec() {
                Some(VideoCodec::H265) => "h265",
                Some(VideoCodec::H264) => "h264",
                None => "",
            };
            batch.push(Entry {
                wsid: wsid.clone(),
                kbps,
                fps: (fps * 10.0).round() / 10.0,
                rtt_ms: st.rtt_ms,
                loss,
                codec,
            });
            log::info(
                "gecit-stats",
                format!(
                    "wsid={} kbps={kbps} fps={fps:.1} rttMs={} loss={ps5_loss:.3}",
                    s.short_id, st.rtt_ms
                ),
            );
        }
    }

    for e in batch {
        inner
            .php
            .send_stats(&e.wsid, e.kbps, e.fps, e.rtt_ms, e.loss, e.codec);
    }

    let nic_now = nic_out_octets();
    let cap = {
        let mut c = inner.capacity.lock().unwrap_or_else(|e| e.into_inner());
        let nic_delta = match (nic_now, c.last_nic_octets) {
            (Some(cur), Some(prev)) if cur >= prev => Some(cur - prev),
            _ => None,
        };
        c.last_nic_octets = nic_now;
        let sec = now
            .saturating_duration_since(c.last_capacity_at)
            .as_secs_f64();
        c.last_capacity_at = now;
        let was_saturated = c.estimator.report().saturated;
        let stopped = std::mem::replace(&mut c.stopped_bytes, 0);
        c.estimator.tick(
            sec,
            sent_bytes.saturating_add(stopped),
            nic_delta,
            reserved_kbps,
            session_count,
            congested,
        );
        let rep = c.estimator.report();
        if rep.saturated != was_saturated {
            log::warn(
                "gecit-kapasite",
                format!(
                    "hat {} capKbps={} upKbps={} nicKbps={} oturum={} sikisik={congested}",
                    if rep.saturated { "dolu" } else { "rahatladi" },
                    rep.cap_kbps,
                    rep.measured_up_kbps,
                    rep.nic_up_kbps,
                    rep.sessions
                ),
            );
        }
        rep
    };

    if !inner.shutting_down.load(Ordering::Acquire) {
        inner.php.send_capacity(&cap);
    }
}
