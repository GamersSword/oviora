//! Sans-IO LAN Remote Play session (`session_thread_func` in `session.c`): session request over TCP
//! (with RP-Version retries), the ctrl channel (its own thread in C), Senkusha (RTT / MTU probe over
//! Takion v7) and the stream connection (Takion v9/v12), ending in one quit reason.
//!
//! The C session runs several threads (session, ctrl, Takion receive loops, send buffers, congestion
//! control, feedback sender). Here they are one state machine fed with I/O and a monotonic clock in
//! microseconds; every wait has the deadline the C thread would compute, and when several C threads
//! wake at the same instant they act in the order they were created (session, ctrl, Takion,
//! congestion control, send buffer, feedback sender), as in the reference run of the real C code.
//!
//! The driver opens/closes the channels in [`SessionIo`], delivers what arrives on them, calls
//! [`SessionMachine::on_tick`] at [`SessionMachine::next_deadline_us`] and hands app input
//! (controller state, IDR requests, stop, login PIN) in.

use std::collections::VecDeque;
use std::fmt;
use std::sync::{Arc, Mutex};

use zeroize::Zeroizing;

use crate::ctrl::{CtrlConfig, CtrlEvent, CtrlMachine, CtrlPhase, build_fallback_session_id};
use crate::ecdh::Ecdh;
use crate::feedback::ProtocolControllerState;
use crate::http::{find_http_header_end, parse_http_response};
use crate::rpcrypt::{RPCRYPT_KEY_SIZE, RpCrypt};
use crate::senkusha::{SenkushaAction, SenkushaConfig, SenkushaMachine, SenkushaResult};
use crate::session::{
    DID_PREFIX, DID_SUFFIX, RP_DID_SIZE, SESSION_PORT, decode_session_nonce,
    format_session_request, parse_session_response,
};
use crate::stream_connection::{
    StreamConnection, StreamConnectionConfig, StreamEndReason, StreamEvent,
};
use crate::takion::{
    DisableAudioVideo, TakionConfig, TakionEvent, TakionHandler, TakionMachine,
    TakionMessageDataType, TakionPhase,
};
use crate::types::{ProtoError, QuitReason, RpApplicationReason, Target, VideoProfile};

/// Wait for the session request's TCP connect (`chiaki_stop_pipe_connect(..., 5000)`).
pub const SESSION_CONNECT_TIMEOUT_MS: u64 = 5000;
/// Session request receive timeout and other session waits (`SESSION_EXPECT_TIMEOUT_MS`).
pub const SESSION_EXPECT_TIMEOUT_MS: u64 = 5000;
/// Wait for the ctrl channel to deliver the session id or a PIN request (`SESSION_EXPECT_CTRL_START_MS`).
pub const SESSION_EXPECT_CTRL_START_MS: u64 = 20_000;
/// At home the console answers a login it refuses (state 0x2: nobody is signed in on it, it shows its user selection)
/// at once and then never sends a session id: what else may still come (a PIN request) is waited for this long.
pub const SESSION_LOGIN_REFUSED_MS: u64 = 1000;
/// The pause after the session request before ctrl starts ("PS4 doesn't always react right away").
pub const SESSION_POST_REQUEST_WAIT_MS: u64 = 10;
/// Ctrl connect and HTTP response timeouts (`CTRL_EXPECT_TIMEOUT`).
pub const CTRL_EXPECT_TIMEOUT_MS: u64 = 5000;
/// Senkusha UDP port.
pub const SENKUSHA_UDP_PORT: u16 = crate::senkusha::SENKUSHA_PORT;
/// Stream connection UDP port.
pub const STREAM_UDP_PORT: u16 = crate::stream_connection::STREAM_CONNECTION_PORT;
/// Values used when Senkusha fails (`session.c`): MTU in/out and RTT, sent without DF.
pub const SENKUSHA_FALLBACK_MTU: u32 = 1454;
pub const SENKUSHA_FALLBACK_RTT_US: u64 = 1000;
/// Session request HTTP response buffer (`char buf[512]`).
const SESSION_RESPONSE_BUF: usize = 512;

/// Randomness the session draws, in C's order: `chiaki_random_bytes_crypt` (DID, fallback session
/// id, handshake key), `chiaki_random_32` (Takion tags, Senkusha ping tags) and the ECDH key pair.
pub trait SessionRandom: Send {
    fn next_u32(&mut self) -> u32;
    fn fill_bytes(&mut self, out: &mut [u8]);
    fn new_ecdh(&mut self) -> Result<Ecdh, ProtoError>;
}

/// Operating system randomness (production).
#[derive(Debug, Default, Clone, Copy)]
pub struct OsRandom;

impl SessionRandom for OsRandom {
    fn next_u32(&mut self) -> u32 {
        let mut b = [0u8; 4];
        let _ = getrandom::fill(&mut b);
        u32::from_ne_bytes(b)
    }

    fn fill_bytes(&mut self, out: &mut [u8]) {
        let _ = getrandom::fill(out);
    }

    fn new_ecdh(&mut self) -> Result<Ecdh, ProtoError> {
        Ecdh::generate()
    }
}

/// A [`SessionRandom`] shared by the parts of the session that draw from it.
pub type SharedRandom = Arc<Mutex<Box<dyn SessionRandom>>>;

fn rng_u32(rng: &SharedRandom) -> u32 {
    rng.lock().map(|mut r| r.next_u32()).unwrap_or(0)
}

fn rng_fill(rng: &SharedRandom, out: &mut [u8]) {
    if let Ok(mut r) = rng.lock() {
        r.fill_bytes(out);
    }
}

/// What the app asks for (`ChiakiConnectInfo` for a LAN connection).
#[derive(Clone)]
pub struct SessionConfig {
    /// The console's numeric address as used in the HTTP `Host` headers.
    pub host: String,
    pub ps5: bool,
    pub regist_key: [u8; RPCRYPT_KEY_SIZE],
    /// The registration's session key ("morning").
    pub morning: [u8; RPCRYPT_KEY_SIZE],
    pub video_profile: VideoProfile,
    pub video_profile_auto_downgrade: bool,
    pub enable_keyboard: bool,
    pub enable_dualsense: bool,
    pub packet_loss_max: f64,
    pub enable_idr_on_fec_failure: bool,
    pub adaptive_resolution: bool,
    pub disable_audio_video: DisableAudioVideo,
    /// Over PSN (`holepunch_session`): the console's control port behind the punched hole. The
    /// session request and ctrl then go over RUDP (the driver emulates their TCP channels), the
    /// data hole is punched after the ctrl login, Senkusha and the stream use the data hole.
    pub psn_port: Option<u16>,
}

impl fmt::Debug for SessionConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Keys are never printed.
        f.debug_struct("SessionConfig")
            .field("host", &self.host)
            .field("ps5", &self.ps5)
            .field("video_profile", &self.video_profile)
            .field("video_profile_auto_downgrade", &self.video_profile_auto_downgrade)
            .field("enable_keyboard", &self.enable_keyboard)
            .field("enable_dualsense", &self.enable_dualsense)
            .field("packet_loss_max", &self.packet_loss_max)
            .field("enable_idr_on_fec_failure", &self.enable_idr_on_fec_failure)
            .field("adaptive_resolution", &self.adaptive_resolution)
            .finish_non_exhaustive()
    }
}

impl Drop for SessionConfig {
    fn drop(&mut self) {
        use zeroize::Zeroize;
        self.regist_key.zeroize();
        self.morning.zeroize();
    }
}

/// A connection of the session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RpChannel {
    /// TCP 9295, the n-th session request (a new connection per RP-Version retry).
    SessionRequest(u8),
    /// TCP 9295, the ctrl channel (a second connection if the first HTTP response timed out).
    Ctrl(u8),
    /// UDP 9297.
    Senkusha,
    /// UDP 9296.
    Stream,
}

impl RpChannel {
    #[inline]
    pub const fn is_udp(self) -> bool {
        matches!(self, Self::Senkusha | Self::Stream)
    }

    #[inline]
    pub const fn port(self) -> u16 {
        match self {
            Self::SessionRequest(_) | Self::Ctrl(_) => SESSION_PORT,
            Self::Senkusha => SENKUSHA_UDP_PORT,
            Self::Stream => STREAM_UDP_PORT,
        }
    }

    /// Short name: `s0`, `c0`, `k`, `t`.
    pub fn name(self) -> String {
        match self {
            Self::SessionRequest(n) => format!("s{n}"),
            Self::Ctrl(n) => format!("c{n}"),
            Self::Senkusha => "k".to_owned(),
            Self::Stream => "t".to_owned(),
        }
    }
}

/// I/O the driver performs for the machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionIo {
    /// TCP: connect to the console (report with `on_connected` / `on_connect_failed`).
    /// UDP: bind an ephemeral port and connect it to the console (no report needed).
    Open {
        channel: RpChannel,
        /// UDP only: set the IP "don't fragment" flag (Senkusha always; the stream unless Senkusha
        /// failed).
        dont_fragment: bool,
    },
    Send {
        channel: RpChannel,
        data: Vec<u8>,
    },
    Close {
        channel: RpChannel,
    },
    /// PSN: punch the data hole now (report with [`SessionMachine::on_data_punched`]).
    PunchData,
    /// PSN: send RUDP's switch-to-stream-connection message (the ack comes over ctrl).
    SwitchToStream,
}

/// Where the session stands (for the UI).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionStage {
    SessionRequest,
    Ctrl,
    LoginPin,
    Senkusha,
    StreamConnect,
    Streaming,
    Finished,
}

/// Output of the session.
#[derive(Debug, Clone, PartialEq)]
pub enum SessionEvent {
    Stage(SessionStage),
    /// The console wants the login PIN (`CHIAKI_EVENT_LOGIN_PIN_REQUEST`).
    LoginPinRequest {
        pin_incorrect: bool,
    },
    /// Protected content: the console cannot show the picture.
    DisplayRestricted(bool),
    /// The console sent its "the stream may end" notice (ctrl type 0x3).
    ConsoleEndNotice(u32),
    /// Keyboard and other ctrl messages the session does not act on.
    Ctrl(CtrlEvent),
    /// Stream connection output (never [`StreamEvent::Finished`]: that becomes [`Self::Quit`]).
    Stream(StreamEvent),
    /// Senkusha's result (or the fallback values) before the stream connection starts.
    NetworkProbe {
        mtu_in: u32,
        mtu_out: u32,
        rtt_us: u64,
        measured: bool,
    },
    /// The session ended (`CHIAKI_EVENT_QUIT`).
    Quit {
        reason: QuitReason,
        reason_str: Option<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Idle,
    Request,
    PostRequestWait { until_us: u64 },
    CtrlStartWait { deadline_us: u64 },
    PinWait,
    PinSentWait { deadline_us: u64 },
    Senkusha,
    Stream,
    /// PSN: the data hole is being punched.
    DataPunch,
    /// PSN: the data hole is open; the session id may still come (`SESSION_EXPECT_TIMEOUT_MS`).
    PostPunchWait { deadline_us: u64 },
    /// PSN: waiting for the console's ack of the switch to the stream connection.
    SwitchWait { deadline_us: u64 },
    /// The session thread joins the ctrl thread, which is stuck in ctrl_connect's HTTP response
    /// wait (the stop pipe does not cut it short): the QUIT event comes when that wait ends.
    QuitJoinCtrl,
    Done,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ReqState {
    Connecting { deadline_us: u64 },
    Receiving { deadline_ms: u64, wake_us: u64 },
}

struct RequestConn {
    channel: RpChannel,
    /// The call passes `target_out` (the first two attempts).
    target_out: bool,
    state: ReqState,
    buf: Vec<u8>,
}

/// Result codes of `session_thread_request_session`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReqResult {
    Success,
    VersionMismatch,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CtrlConn {
    Connecting { deadline_us: u64 },
    AwaitHttp { deadline_ms: u64, wake_us: u64 },
    Running,
    Ended,
}

/// The ctrl thread (`ctrl_thread_func`) around the sans-IO [`CtrlMachine`].
struct CtrlRun {
    machine: CtrlMachine,
    attempt: u8,
    state: CtrlConn,
    retried: bool,
    started_http: bool,
    /// Received bytes not handed to the machine yet: frames are handed over one at a time, and
    /// stay here while the thread waits for the session's state mutex.
    pending: Vec<u8>,
    /// The console closed the connection; handled once the pending frames are.
    peer_closed: bool,
    /// The thread waits for the session's state mutex (held by the session thread during Senkusha).
    blocked: bool,
}

/// Ctrl messages whose handler takes the session's state mutex.
fn ctrl_type_needs_state_mutex(msg_type: u16) -> bool {
    matches!(msg_type, 0x0033 | 0x0004 | 0x0005 | 0x0034)
}

/// Somebody waits for the session's state mutex (in the order they started waiting).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MutexWaiter {
    Stop,
    Ctrl,
}

impl CtrlRun {
    fn channel(&self) -> RpChannel {
        RpChannel::Ctrl(self.attempt)
    }

    fn socket_open(&self) -> bool {
        !matches!(self.state, CtrlConn::Ended)
    }
}

/// Senkusha with its Takion v7 connection (`chiaki_senkusha_run`).
struct SenkushaRun {
    takion: TakionMachine,
    machine: SenkushaMachine,
    socket_open: bool,
    result: Option<Option<SenkushaResult>>,
}

struct SenkushaEvents<'a> {
    machine: &'a mut SenkushaMachine,
    now_us: u64,
}

impl TakionHandler for SenkushaEvents<'_> {
    fn on_takion_event(&mut self, _takion: &mut TakionMachine, event: TakionEvent) {
        match event {
            TakionEvent::Connected => self.machine.on_takion_connected(self.now_us),
            TakionEvent::Disconnect => self.machine.on_takion_disconnected(),
            TakionEvent::Data { data_type, payload } => {
                if data_type == TakionMessageDataType::Protobuf {
                    self.machine.on_takion_protobuf(&payload, self.now_us);
                }
            }
            TakionEvent::DataAck { seq_num } => self.machine.on_data_ack(seq_num, self.now_us),
            TakionEvent::Av(p) => self.machine.on_takion_av(
                p.is_video,
                p.frame_index,
                p.unit_index,
                &p.data,
                self.now_us,
            ),
        }
    }
}

/// The LAN session (`ChiakiSession` + `session_thread_func`).
pub struct SessionMachine {
    config: SessionConfig,
    rng: SharedRandom,
    did: [u8; RP_DID_SIZE],
    target: Target,
    server_target: Target,
    now_us: u64,
    phase: Phase,
    should_stop: bool,
    /// The console's LOGIN status byte (PSN waits for it instead of the session id).
    ctrl_login_state: Option<u8>,
    data_punched: bool,
    switch_acked: bool,
    quit_reason: QuitReason,
    quit_reason_str: Option<String>,
    request_attempt: u8,
    request: Option<RequestConn>,
    rpcrypt: Option<RpCrypt>,
    ctrl: Option<CtrlRun>,
    ctrl_failed: bool,
    session_id_received: bool,
    pin_requested: bool,
    pin_entered: Option<Zeroizing<Vec<u8>>>,
    pin_incorrect: bool,
    senkusha: Option<SenkushaRun>,
    mtu_in: u32,
    mtu_out: u32,
    rtt_us: u64,
    dont_fragment: bool,
    stream: Option<StreamConnection>,
    stream_socket_open: bool,
    controller_state: ProtocolControllerState,
    /// Waiting for the state mutex the session thread holds through Senkusha.
    mutex_waiters: Vec<MutexWaiter>,
    io: VecDeque<SessionIo>,
    events: VecDeque<SessionEvent>,
}

impl SessionMachine {
    /// `chiaki_session_init` (draws the 16 random bytes of the DID).
    pub fn new(config: SessionConfig, rng: SharedRandom) -> Self {
        let mut did = [0u8; RP_DID_SIZE];
        did[..DID_PREFIX.len()].copy_from_slice(&DID_PREFIX);
        rng_fill(&rng, &mut did[DID_PREFIX.len()..RP_DID_SIZE - DID_SUFFIX.len()]);
        did[RP_DID_SIZE - DID_SUFFIX.len()..].copy_from_slice(&DID_SUFFIX);
        let target = if config.ps5 {
            Target::Ps5_1
        } else {
            Target::Ps4_10
        };
        Self {
            config,
            rng,
            did,
            target,
            server_target: Target::Ps4Unknown,
            now_us: 0,
            phase: Phase::Idle,
            should_stop: false,
            ctrl_login_state: None,
            data_punched: false,
            switch_acked: false,
            quit_reason: QuitReason::None,
            quit_reason_str: None,
            request_attempt: 0,
            request: None,
            rpcrypt: None,
            ctrl: None,
            ctrl_failed: false,
            session_id_received: false,
            pin_requested: false,
            pin_entered: None,
            pin_incorrect: false,
            senkusha: None,
            mtu_in: 0,
            mtu_out: 0,
            rtt_us: 0,
            dont_fragment: true,
            stream: None,
            stream_socket_open: false,
            controller_state: ProtocolControllerState::idle(),
            mutex_waiters: Vec::new(),
            io: VecDeque::new(),
            events: VecDeque::new(),
        }
    }

    /// Like [`Self::new`] with operating system randomness.
    pub fn with_os_random(config: SessionConfig) -> Self {
        Self::new(config, Arc::new(Mutex::new(Box::new(OsRandom))))
    }

    /// The protocol target after RP-Version negotiation.
    #[inline]
    pub const fn target(&self) -> Target {
        self.target
    }

    /// Whether the session has quit.
    #[inline]
    pub fn is_finished(&self) -> bool {
        self.phase == Phase::Done
    }

    /// The stream connection once it exists (statistics).
    #[inline]
    pub const fn stream(&self) -> Option<&StreamConnection> {
        self.stream.as_ref()
    }

    /// The session id the stream connection uses (after ctrl delivered or generated it).
    pub fn session_id(&self) -> Option<&str> {
        self.ctrl.as_ref().and_then(|c| c.machine.session_id())
    }

    /// Senkusha's (or the fallback) MTU in / MTU out / RTT.
    #[inline]
    pub const fn network_probe(&self) -> (u32, u32, u64) {
        (self.mtu_in, self.mtu_out, self.rtt_us)
    }

    /// The video profile after the ctrl channel's downgrade for PS4 consoles.
    pub fn video_profile(&self) -> VideoProfile {
        self.ctrl
            .as_ref()
            .map_or(self.config.video_profile, |c| c.machine.video_profile())
    }

    pub fn poll_io(&mut self) -> Option<SessionIo> {
        self.io.pop_front()
    }

    pub fn poll_event(&mut self) -> Option<SessionEvent> {
        self.events.pop_front()
    }

    /// `chiaki_session_start`: the session thread begins.
    pub fn start(&mut self, now_us: u64) {
        if self.phase != Phase::Idle {
            return;
        }
        self.now_us = now_us;
        if self.should_stop {
            self.quit_reason = QuitReason::Stopped;
            self.quit(false);
            return;
        }
        self.events
            .push_back(SessionEvent::Stage(SessionStage::SessionRequest));
        self.phase = Phase::Request;
        self.request_attempt = 0;
        self.start_request();
    }

    // ---- inputs -------------------------------------------------------------------------------

    /// A TCP connect finished.
    pub fn on_connected(&mut self, channel: RpChannel, now_us: u64) {
        self.now_us = now_us;
        match channel {
            RpChannel::SessionRequest(_) => {
                let Some(req) = self.request.as_mut().filter(|r| r.channel == channel) else {
                    return;
                };
                if !matches!(req.state, ReqState::Connecting { .. }) {
                    return;
                }
                let psn_port = self.config.psn_port;
                let bytes = match format_session_request(
                    self.target,
                    &self.config.host,
                    psn_port.unwrap_or(SESSION_PORT),
                    &self.config.regist_key,
                ) {
                    Ok(b) => b,
                    Err(_) => {
                        self.quit_reason = QuitReason::SessionRequestUnknown;
                        self.close_request();
                        self.request_done(ReqResult::Failed);
                        return;
                    }
                };
                self.io.push_back(SessionIo::Send { channel, data: bytes });
                let deadline_ms = now_us / 1000 + SESSION_EXPECT_TIMEOUT_MS;
                req.state = ReqState::Receiving {
                    deadline_ms,
                    wake_us: now_us + SESSION_EXPECT_TIMEOUT_MS * 1000,
                };
            }
            RpChannel::Ctrl(_) => {
                let Some(ctrl) = self.ctrl.as_mut().filter(|c| c.channel() == channel) else {
                    return;
                };
                if !matches!(ctrl.state, CtrlConn::Connecting { .. }) {
                    return;
                }
                if ctrl.started_http {
                    let req = ctrl.machine.restart_http_wait();
                    self.io.push_back(SessionIo::Send { channel, data: req });
                } else {
                    ctrl.started_http = true;
                    let _ = ctrl.machine.start_http_upgrade();
                }
                ctrl.state = CtrlConn::AwaitHttp {
                    deadline_ms: now_us / 1000 + CTRL_EXPECT_TIMEOUT_MS,
                    wake_us: now_us + CTRL_EXPECT_TIMEOUT_MS * 1000,
                };
                self.drain_ctrl();
            }
            _ => {}
        }
        self.advance();
    }

    /// A TCP connect failed (`refused`: the console answered with RST).
    pub fn on_connect_failed(&mut self, channel: RpChannel, refused: bool, now_us: u64) {
        self.now_us = now_us;
        match channel {
            RpChannel::SessionRequest(_) => {
                if self
                    .request
                    .as_ref()
                    .is_some_and(|r| r.channel == channel && matches!(r.state, ReqState::Connecting { .. }))
                {
                    self.request_connect_failed(refused);
                }
            }
            RpChannel::Ctrl(_)
                if self.ctrl.as_ref().is_some_and(|c| {
                    c.channel() == channel && matches!(c.state, CtrlConn::Connecting { .. })
                }) =>
            {
                self.ctrl_connect_failed(refused);
            }
            _ => {}
        }
        self.advance();
    }

    /// Bytes arrived on a TCP channel.
    pub fn on_tcp_data(&mut self, channel: RpChannel, data: &[u8], now_us: u64) {
        self.now_us = now_us;
        match channel {
            RpChannel::SessionRequest(_) => self.request_data(channel, data),
            RpChannel::Ctrl(_) => self.ctrl_data(channel, data),
            _ => {}
        }
        self.advance();
    }

    /// The console closed a TCP channel (`recv` returned 0).
    pub fn on_tcp_closed(&mut self, channel: RpChannel, now_us: u64) {
        self.now_us = now_us;
        match channel {
            RpChannel::SessionRequest(_) => {
                if self.request.as_ref().is_some_and(|r| {
                    r.channel == channel && matches!(r.state, ReqState::Receiving { .. })
                }) {
                    // recv_http_header: DISCONNECTED
                    self.quit_reason = QuitReason::SessionRequestUnknown;
                    self.close_request();
                    self.request_done(ReqResult::Failed);
                }
            }
            RpChannel::Ctrl(_) => {
                let Some(ctrl) = self.ctrl.as_mut().filter(|c| c.channel() == channel) else {
                    return;
                };
                match ctrl.state {
                    CtrlConn::AwaitHttp { .. } => {
                        // The HTTP response never came: ctrl_connect fails.
                        self.ctrl_end(Some(QuitReason::CtrlConnectFailed));
                    }
                    CtrlConn::Running => {
                        ctrl.peer_closed = true;
                        self.ctrl_process_pending();
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        self.advance();
    }

    /// A UDP datagram arrived (an empty one means the socket reported an error / was closed).
    pub fn on_udp_datagram(&mut self, channel: RpChannel, data: &[u8], now_us: u64) {
        self.now_us = now_us;
        match channel {
            RpChannel::Senkusha => {
                if let Some(run) = self.senkusha.as_mut() {
                    let mut h = SenkushaEvents {
                        machine: &mut run.machine,
                        now_us,
                    };
                    run.takion.on_datagram(data, now_us, &mut h);
                    self.drive_senkusha();
                }
            }
            RpChannel::Stream => {
                if let Some(stream) = self.stream.as_mut() {
                    stream.on_datagram(data, now_us);
                    self.drain_stream();
                }
            }
            _ => {}
        }
        self.advance();
    }

    /// Runs every timer due at `now_us`.
    pub fn on_tick(&mut self, now_us: u64) {
        self.now_us = now_us;
        // The session thread first (it is the oldest C thread).
        match self.phase {
            Phase::Request => self.request_tick(),
            Phase::PostRequestWait { .. }
            | Phase::CtrlStartWait { .. }
            | Phase::PinSentWait { .. }
            | Phase::PostPunchWait { .. }
            | Phase::SwitchWait { .. } => self.advance(),
            Phase::Senkusha => {
                if let Some(run) = self.senkusha.as_mut()
                    && run.machine.deadline_us().is_some_and(|t| now_us >= t)
                {
                    run.machine.on_timeout(now_us);
                    self.drive_senkusha();
                }
            }
            _ => {}
        }
        // The ctrl thread.
        self.ctrl_tick();
        // Senkusha's Takion threads.
        if let Some(run) = self.senkusha.as_mut() {
            if run.takion.next_timeout_us().is_some_and(|t| now_us >= t) {
                let mut h = SenkushaEvents {
                    machine: &mut run.machine,
                    now_us,
                };
                run.takion.on_timeout(now_us, &mut h);
            }
            run.takion.on_resend_timer(now_us);
            self.drive_senkusha();
        }
        // The stream connection (its run loop is the session thread; then its own threads).
        if let Some(stream) = self.stream.as_mut() {
            stream.on_tick(now_us);
            self.drain_stream();
        }
        self.advance();
    }

    /// When [`Self::on_tick`] next has work to do.
    pub fn next_deadline_us(&self) -> Option<u64> {
        let mut best: Option<u64> = None;
        let mut consider = |t: Option<u64>| {
            if let Some(t) = t {
                best = Some(best.map_or(t, |b| b.min(t)));
            }
        };
        match self.phase {
            Phase::Request => {
                if let Some(req) = &self.request {
                    consider(Some(match req.state {
                        ReqState::Connecting { deadline_us } => deadline_us,
                        ReqState::Receiving { wake_us, .. } => wake_us,
                    }));
                }
            }
            Phase::PostRequestWait { until_us } => consider(Some(until_us)),
            Phase::CtrlStartWait { deadline_us }
            | Phase::PinSentWait { deadline_us }
            | Phase::PostPunchWait { deadline_us }
            | Phase::SwitchWait { deadline_us } => consider(Some(deadline_us)),
            _ => {}
        }
        if let Some(ctrl) = &self.ctrl {
            match ctrl.state {
                CtrlConn::Connecting { deadline_us } => consider(Some(deadline_us)),
                CtrlConn::AwaitHttp { wake_us, .. } => consider(Some(wake_us)),
                CtrlConn::Running => consider(ctrl.machine.next_tick_ms().map(|ms| ms * 1000)),
                _ => {}
            }
        }
        if let Some(run) = &self.senkusha {
            consider(run.machine.deadline_us());
            consider(run.takion.next_timeout_us());
            consider(run.takion.next_resend_us());
        }
        if let Some(stream) = &self.stream {
            consider(stream.next_deadline_us());
        }
        best
    }

    /// `chiaki_session_stop`.
    ///
    /// Through Senkusha the session thread holds the state mutex this takes, so the stop only
    /// lands when the stream connection starts (C blocks the caller that long).
    pub fn stop(&mut self, now_us: u64) {
        self.now_us = now_us;
        if self.phase == Phase::Senkusha {
            if !self.mutex_waiters.contains(&MutexWaiter::Stop) {
                self.mutex_waiters.push(MutexWaiter::Stop);
            }
            return;
        }
        self.should_stop = true;
        match self.phase {
            Phase::Idle => {}
            Phase::Request => {
                if self.request.is_some() {
                    // The stop pipe cancels the connect / receive.
                    self.quit_reason = QuitReason::Stopped;
                    self.close_request();
                    self.request = None;
                    self.quit(false);
                }
            }
            Phase::Stream => {
                if let Some(stream) = self.stream.as_mut() {
                    stream.stop(now_us);
                    self.drain_stream();
                }
            }
            // Senkusha has its own stop flag that chiaki_session_stop never sets: it runs on.
            _ => {}
        }
        self.advance();
    }

    /// `chiaki_session_set_login_pin`.
    pub fn set_login_pin(&mut self, pin: &[u8], now_us: u64) {
        self.now_us = now_us;
        self.pin_entered = Some(Zeroizing::new(pin.to_vec()));
        self.advance();
    }

    /// `chiaki_session_set_controller_state`.
    pub fn set_controller_state(&mut self, state: ProtocolControllerState, now_us: u64) {
        self.now_us = now_us;
        self.controller_state = state;
        if let Some(stream) = self.stream.as_mut() {
            stream.set_controller_state(state, now_us);
            self.drain_stream();
        }
    }

    /// The console's on-screen keyboard (`chiaki_session_keyboard_*`): set the text, accept, reject.
    pub fn keyboard_set_text(&mut self, text: &str) {
        if let Some(ctrl) = self.ctrl.as_mut() {
            let _ = ctrl.machine.send_keyboard_set_text(text);
        }
        self.drain_ctrl();
    }

    pub fn keyboard_accept(&mut self) {
        if let Some(ctrl) = self.ctrl.as_mut() {
            let _ = ctrl.machine.send_keyboard_accept();
        }
        self.drain_ctrl();
    }

    pub fn keyboard_reject(&mut self) {
        if let Some(ctrl) = self.ctrl.as_mut() {
            let _ = ctrl.machine.send_keyboard_reject();
        }
        self.drain_ctrl();
    }

    /// Microphone (`chiaki_session_connect_microphone` / `toggle_microphone`).
    pub fn mic_connect(&mut self) {
        if let Some(ctrl) = self.ctrl.as_mut() {
            let _ = ctrl.machine.send_mic_connect();
        }
        self.drain_ctrl();
    }

    pub fn mic_toggle(&mut self, muted: bool) {
        if let Some(ctrl) = self.ctrl.as_mut() {
            let _ = ctrl.machine.send_mic_toggle(muted);
        }
        self.drain_ctrl();
    }

    // mic: begin
    /// One 40-byte Opus microphone frame to the console (`chiaki_audio_sender_opus_data`).
    /// Returns whether a datagram was queued (false before the stream runs or for other sizes).
    pub fn push_mic_audio(&mut self, opus_frame: &[u8], now_us: u64) -> bool {
        self.now_us = now_us;
        let Some(stream) = self.stream.as_mut() else {
            return false;
        };
        let sent = stream.send_mic_audio(opus_frame, now_us);
        self.drain_stream();
        sent
    }
    // mic: end

    /// `chiaki_session_request_idr`.
    pub fn request_idr(&mut self, now_us: u64) {
        self.now_us = now_us;
        if let Some(stream) = self.stream.as_mut() {
            let _ = stream.send_idr_request(now_us);
            self.drain_stream();
        }
    }

    /// The loss of the link after this client (a browser behind a gateway), in 1/1000; reported
    /// to the console when larger than our own. Reset when the stream connection starts.
    pub fn set_downstream_loss_permille(&mut self, permille: i32) {
        if let Some(stream) = self.stream.as_mut() {
            stream.set_downstream_loss_permille(permille);
        }
    }

    /// `chiaki_session_goto_bed`: puts the console into rest mode.
    pub fn goto_bed(&mut self) {
        if let Some(ctrl) = self.ctrl.as_mut() {
            let _ = ctrl.machine.send_goto_bed();
        }
        self.drain_ctrl();
    }

    // ---- session request ----------------------------------------------------------------------

    fn start_request(&mut self) {
        let channel = RpChannel::SessionRequest(self.request_attempt);
        self.request = Some(RequestConn {
            channel,
            target_out: self.request_attempt < 2,
            state: ReqState::Connecting {
                deadline_us: self.now_us + SESSION_CONNECT_TIMEOUT_MS * 1000,
            },
            buf: Vec::with_capacity(SESSION_RESPONSE_BUF),
        });
        self.io.push_back(SessionIo::Open {
            channel,
            dont_fragment: false,
        });
    }

    fn close_request(&mut self) {
        if let Some(req) = &self.request {
            self.io.push_back(SessionIo::Close {
                channel: req.channel,
            });
        }
    }

    fn request_connect_failed(&mut self, refused: bool) {
        // One address: "Session request connect failed eventually".
        self.quit_reason = if refused {
            QuitReason::SessionRequestConnectionRefused
        } else {
            QuitReason::SessionRequestUnknown
        };
        self.close_request();
        self.request_done(ReqResult::Failed);
    }

    fn request_tick(&mut self) {
        let now = self.now_us;
        let Some(req) = self.request.as_mut() else {
            return;
        };
        match req.state {
            ReqState::Connecting { deadline_us } if now >= deadline_us => {
                self.request_connect_failed(false);
            }
            ReqState::Receiving { wake_us, .. } if now >= wake_us => {
                // recv_http_header: TIMEOUT
                self.quit_reason = QuitReason::SessionRequestUnknown;
                self.close_request();
                self.request_done(ReqResult::Failed);
            }
            _ => {}
        }
    }

    fn request_data(&mut self, channel: RpChannel, data: &[u8]) {
        let now = self.now_us;
        let Some(req) = self.request.as_mut().filter(|r| r.channel == channel) else {
            return;
        };
        let ReqState::Receiving { deadline_ms, .. } = req.state else {
            return;
        };
        let room = SESSION_RESPONSE_BUF - req.buf.len();
        let take = data.len().min(room);
        req.buf.extend_from_slice(&data[..take]);
        if let Some(end) = find_http_header_end(&req.buf) {
            let header = req.buf[..end].to_vec();
            let target_out = req.target_out;
            self.request_response(&header, target_out);
            return;
        }
        if req.buf.len() >= SESSION_RESPONSE_BUF {
            // BUF_TOO_SMALL
            self.quit_reason = QuitReason::SessionRequestUnknown;
            self.close_request();
            self.request_done(ReqResult::Failed);
            return;
        }
        let now_ms = now / 1000;
        if now_ms >= deadline_ms {
            self.quit_reason = QuitReason::SessionRequestUnknown;
            self.close_request();
            self.request_done(ReqResult::Failed);
            return;
        }
        req.state = ReqState::Receiving {
            deadline_ms,
            wake_us: now + (deadline_ms - now_ms) * 1000,
        };
    }

    /// The response half of `session_thread_request_session`.
    fn request_response(&mut self, header: &[u8], target_out: bool) {
        let result = match parse_http_response(header) {
            Err(_) => {
                self.quit_reason = QuitReason::SessionRequestUnknown;
                ReqResult::Failed
            }
            Ok(http) => {
                let resp = parse_session_response(&http);
                let ours = self.target.rp_version_string().unwrap_or("");
                if resp.success {
                    match decode_session_nonce(resp.nonce_b64.as_deref().unwrap_or("")) {
                        Ok(nonce) => {
                            match RpCrypt::init_auth(self.target, &nonce, &self.config.morning) {
                                Ok(rp) => {
                                    self.rpcrypt = Some(rp);
                                    ReqResult::Success
                                }
                                Err(_) => {
                                    self.quit_reason = QuitReason::SessionRequestUnknown;
                                    ReqResult::Failed
                                }
                            }
                        }
                        Err(_) => {
                            self.quit_reason = QuitReason::SessionRequestUnknown;
                            ReqResult::Failed
                        }
                    }
                } else if (resp.error_code == RpApplicationReason::CODE_RP_VERSION
                    || resp.error_code == RpApplicationReason::CODE_UNKNOWN)
                    && target_out
                    && resp.rp_version.as_deref().is_some_and(|v| v != ours)
                {
                    let v = resp.rp_version.as_deref().unwrap_or("");
                    let parsed = Target::from_rp_version(v, self.config.ps5);
                    self.server_target = if !parsed.is_unknown() {
                        parsed
                    } else if v == "5.0" {
                        Target::Ps4_9
                    } else {
                        self.quit_reason = QuitReason::SessionRequestRpVersionMismatch;
                        parsed
                    };
                    ReqResult::VersionMismatch
                } else {
                    match resp.error_code {
                        RpApplicationReason::CODE_IN_USE => {
                            self.quit_reason = QuitReason::SessionRequestRpInUse;
                            ReqResult::Failed
                        }
                        RpApplicationReason::CODE_CRASH => {
                            self.quit_reason = QuitReason::SessionRequestRpCrash;
                            ReqResult::Failed
                        }
                        RpApplicationReason::CODE_RP_VERSION => {
                            self.quit_reason = QuitReason::SessionRequestRpVersionMismatch;
                            ReqResult::VersionMismatch
                        }
                        _ => {
                            self.quit_reason = QuitReason::SessionRequestUnknown;
                            ReqResult::Failed
                        }
                    }
                }
            }
        };
        self.close_request();
        self.request_done(result);
    }

    /// The session thread after one `session_thread_request_session` call.
    fn request_done(&mut self, result: ReqResult) {
        self.request = None;
        match result {
            ReqResult::Success => {
                self.phase = Phase::PostRequestWait {
                    until_us: self.now_us + SESSION_POST_REQUEST_WAIT_MS * 1000,
                };
            }
            ReqResult::VersionMismatch
                if self.request_attempt < 2 && !self.server_target.is_unknown() =>
            {
                self.target = self.server_target;
                self.request_attempt += 1;
                self.start_request();
            }
            _ => self.quit(false),
        }
    }

    // ---- ctrl ---------------------------------------------------------------------------------

    fn start_ctrl(&mut self) {
        let Some(rpcrypt) = self.rpcrypt.clone() else {
            return;
        };
        let config = CtrlConfig {
            target: self.target,
            host: self.config.host.clone(),
            port: self.config.psn_port.unwrap_or(SESSION_PORT),
            regist_key: self.config.regist_key,
            did: self.did,
            video_profile: self.config.video_profile,
            video_profile_auto_downgrade: self.config.video_profile_auto_downgrade,
            enable_keyboard: self.config.enable_keyboard,
            enable_dualsense: self.config.enable_dualsense,
            is_rudp: self.config.psn_port.is_some(),
        };
        let mut machine = CtrlMachine::new(config, rpcrypt);
        let rng = self.rng.clone();
        machine.set_fallback_source(Box::new(move |now_ms| {
            let mut bytes = [0u8; 48];
            rng_fill(&rng, &mut bytes);
            Ok(build_fallback_session_id((now_ms / 1000) as i64, &bytes))
        }));
        self.ctrl = Some(CtrlRun {
            machine,
            attempt: 0,
            state: CtrlConn::Connecting {
                deadline_us: self.now_us + CTRL_EXPECT_TIMEOUT_MS * 1000,
            },
            retried: false,
            started_http: false,
            pending: Vec::new(),
            peer_closed: false,
            blocked: false,
        });
        self.io.push_back(SessionIo::Open {
            channel: RpChannel::Ctrl(0),
            dont_fragment: false,
        });
        self.events.push_back(SessionEvent::Stage(SessionStage::Ctrl));
    }

    /// Sends what the ctrl machine queued (dropped when its socket is gone, like a failed send) and
    /// handles its events.
    fn drain_ctrl(&mut self) {
        let Some(ctrl) = self.ctrl.as_mut() else {
            return;
        };
        let channel = ctrl.channel();
        let open = ctrl.socket_open() && !matches!(ctrl.state, CtrlConn::Connecting { .. });
        while let Some(data) = ctrl.machine.poll_transmit() {
            if open {
                self.io.push_back(SessionIo::Send { channel, data });
            }
        }
        let mut evs = Vec::new();
        while let Some(e) = ctrl.machine.poll_event() {
            evs.push(e);
        }
        for e in evs {
            self.ctrl_event(e);
        }
    }

    fn ctrl_event(&mut self, e: CtrlEvent) {
        match e {
            CtrlEvent::Connected { .. } => {}
            CtrlEvent::SessionId { .. } => self.session_id_received = true,
            CtrlEvent::LoginPinRequested { .. } => self.pin_requested = true,
            CtrlEvent::LoginResult(state) => {
                self.ctrl_login_state = Some(match state {
                    crate::ctrl::CtrlLoginState::Success => 0,
                    crate::ctrl::CtrlLoginState::PinIncorrect => 1,
                    crate::ctrl::CtrlLoginState::Other(b) => b,
                });
                if self.login_refused_at_home()
                    && let Phase::CtrlStartWait { deadline_us } = &mut self.phase
                {
                    *deadline_us = (*deadline_us).min(self.now_us + SESSION_LOGIN_REFUSED_MS * 1000);
                }
            }
            CtrlEvent::SwitchToStreamConnectionAck => self.switch_acked = true,
            CtrlEvent::HeartbeatReceived => {}
            CtrlEvent::DisplayRestricted(b) => {
                self.events.push_back(SessionEvent::DisplayRestricted(b))
            }
            CtrlEvent::ConsoleEndNotice(code) => {
                self.events.push_back(SessionEvent::ConsoleEndNotice(code))
            }
            CtrlEvent::Failed(reason) => self.set_ctrl_failed(reason),
            other => self.events.push_back(SessionEvent::Ctrl(other)),
        }
    }

    /// LAN: the console refused the login and neither gave a session id nor asked for a PIN.
    fn login_refused_at_home(&self) -> bool {
        self.config.psn_port.is_none()
            && !self.session_id_received
            && !self.pin_requested
            && self.ctrl_login_state.is_some_and(|s| s > 1)
    }

    fn set_ctrl_failed(&mut self, reason: QuitReason) {
        if self.quit_reason == QuitReason::None {
            self.quit_reason = reason;
        }
        self.ctrl_failed = true;
        if let Some(stream) = self.stream.as_mut() {
            stream.set_ctrl_failed();
        }
    }

    /// The ctrl thread ends (closing its socket); `reason` for `ctrl_failed()`.
    fn ctrl_end(&mut self, reason: Option<QuitReason>) {
        let Some(ctrl) = self.ctrl.as_mut() else {
            return;
        };
        if ctrl.socket_open() {
            let channel = ctrl.channel();
            ctrl.state = CtrlConn::Ended;
            self.io.push_back(SessionIo::Close { channel });
        }
        if let Some(r) = reason {
            self.set_ctrl_failed(r);
        }
    }

    fn ctrl_connect_failed(&mut self, refused: bool) {
        // ctrl_connect_tcp's own ctrl_failed() comes first; the thread's CONNECT_FAILED changes
        // nothing after it.
        self.ctrl_end(Some(if refused {
            QuitReason::CtrlConnectionRefused
        } else {
            QuitReason::CtrlUnknown
        }));
    }

    fn ctrl_data(&mut self, channel: RpChannel, data: &[u8]) {
        let now = self.now_us;
        let Some(ctrl) = self.ctrl.as_mut().filter(|c| c.channel() == channel) else {
            return;
        };
        match ctrl.state {
            CtrlConn::AwaitHttp { deadline_ms, .. } => {
                if self.phase == Phase::QuitJoinCtrl {
                    ctrl.machine.feed_bytes(data, now / 1000);
                    if matches!(ctrl.machine.phase(), CtrlPhase::Running | CtrlPhase::Failed(_)) {
                        // The stop flag is seen right after ctrl_connect: nothing is handled.
                        while ctrl.machine.poll_event().is_some() {}
                        while ctrl.machine.poll_transmit().is_some() {}
                        self.quit_join_ctrl_done(false);
                    }
                    return;
                }
                ctrl.machine.feed_bytes(data, now / 1000);
                match ctrl.machine.phase() {
                    CtrlPhase::Running => {
                        // Bytes after the header that are not a whole frame yet stay in the
                        // receive buffer the ctrl loop goes on filling.
                        ctrl.state = CtrlConn::Running;
                        let rest = ctrl.machine.take_partial_frame();
                        ctrl.pending.extend_from_slice(&rest);
                    }
                    CtrlPhase::Failed(_) => {
                        // ctrl_connect's error path closes; the thread reports CONNECT_FAILED.
                        let channel = ctrl.channel();
                        ctrl.state = CtrlConn::Ended;
                        self.io.push_back(SessionIo::Close { channel });
                        // The machine's own Failed event is replaced by the thread's reason.
                        while ctrl.machine.poll_event().is_some() {}
                        self.set_ctrl_failed(QuitReason::CtrlConnectFailed);
                        return;
                    }
                    _ => {
                        let now_ms = now / 1000;
                        if now_ms >= deadline_ms {
                            self.ctrl_http_timeout();
                            return;
                        }
                        ctrl.state = CtrlConn::AwaitHttp {
                            deadline_ms,
                            wake_us: now + (deadline_ms - now_ms) * 1000,
                        };
                    }
                }
                self.drain_ctrl();
                self.ctrl_check_failed();
            }
            CtrlConn::Running => {
                ctrl.pending.extend_from_slice(data);
                self.ctrl_process_pending();
            }
            _ => {}
        }
    }

    /// The session thread holds its state mutex (through Senkusha).
    fn state_mutex_held(&self) -> bool {
        self.phase == Phase::Senkusha
    }

    /// Hands the received frames to the ctrl machine one at a time, stopping at a frame whose
    /// handler waits for the session's state mutex, then the console's close (`ctrl_failed()`
    /// takes the mutex too).
    fn ctrl_process_pending(&mut self) {
        let now_ms = self.now_us / 1000;
        let held = self.state_mutex_held();
        loop {
            let Some(ctrl) = self.ctrl.as_mut() else {
                return;
            };
            if ctrl.state != CtrlConn::Running || ctrl.blocked {
                return;
            }
            if ctrl.pending.len() >= 8 {
                let size = u32::from_be_bytes([
                    ctrl.pending[0],
                    ctrl.pending[1],
                    ctrl.pending[2],
                    ctrl.pending[3],
                ]) as usize;
                let msg_type = u16::from_be_bytes([ctrl.pending[4], ctrl.pending[5]]);
                let total = 8 + size;
                if total > crate::ctrl::CTRL_RECV_BUF_MAX {
                    // Overflow: the machine fails on the header.
                    let head: Vec<u8> = ctrl.pending.drain(..8).collect();
                    ctrl.machine.feed_bytes(&head, now_ms);
                    self.drain_ctrl();
                    self.ctrl_check_failed();
                    return;
                }
                if ctrl.pending.len() >= total {
                    if held && ctrl_type_needs_state_mutex(msg_type) {
                        ctrl.blocked = true;
                        self.mutex_waiters.push(MutexWaiter::Ctrl);
                        return;
                    }
                    let frame: Vec<u8> = ctrl.pending.drain(..total).collect();
                    ctrl.machine.feed_bytes(&frame, now_ms);
                    self.drain_ctrl();
                    self.ctrl_check_failed();
                    continue;
                }
            }
            if ctrl.peer_closed {
                if held {
                    ctrl.blocked = true;
                    self.mutex_waiters.push(MutexWaiter::Ctrl);
                    return;
                }
                // "Ctrl connection was closed by the console"
                self.ctrl_end(Some(QuitReason::CtrlUnknown));
            }
            return;
        }
    }

    /// The session thread released its state mutex: the waiters take it in turn.
    fn release_state_mutex(&mut self) {
        let waiters = std::mem::take(&mut self.mutex_waiters);
        for w in waiters {
            match w {
                MutexWaiter::Stop => self.stop(self.now_us),
                MutexWaiter::Ctrl => {
                    if let Some(ctrl) = self.ctrl.as_mut() {
                        ctrl.blocked = false;
                    }
                    self.ctrl_process_pending();
                }
            }
        }
    }

    /// The ctrl loop ends when the machine hit a fatal error (buffer overflow).
    fn ctrl_check_failed(&mut self) {
        if let Some(ctrl) = self.ctrl.as_ref()
            && matches!(ctrl.machine.phase(), CtrlPhase::Failed(_))
            && ctrl.socket_open()
        {
            // The Failed event was already handled by drain_ctrl.
            self.ctrl_end(None);
        }
    }

    fn ctrl_http_timeout(&mut self) {
        let Some(ctrl) = self.ctrl.as_mut() else {
            return;
        };
        if ctrl.retried {
            self.ctrl_end(Some(QuitReason::CtrlConnectFailed));
            return;
        }
        // "Initial ctrl startup request timed out, resending ..." on a new connection.
        ctrl.retried = true;
        let old = ctrl.channel();
        ctrl.attempt += 1;
        ctrl.state = CtrlConn::Connecting {
            deadline_us: self.now_us + CTRL_EXPECT_TIMEOUT_MS * 1000,
        };
        let channel = ctrl.channel();
        self.io.push_back(SessionIo::Close { channel: old });
        self.io.push_back(SessionIo::Open {
            channel,
            dont_fragment: false,
        });
    }

    fn ctrl_tick(&mut self) {
        let now = self.now_us;
        // PSN: the ctrl loop's HEARTBEAT_REP every 4950 ms (ctrl.c, RUDP only)
        if let Some(ctrl) = self.ctrl.as_mut()
            && ctrl.state == CtrlConn::Running
            && ctrl.machine.next_tick_ms().is_some_and(|t| now / 1000 >= t)
        {
            ctrl.machine.on_tick(now / 1000);
            self.drain_ctrl();
        }
        let Some(ctrl) = self.ctrl.as_ref() else {
            return;
        };
        match ctrl.state {
            CtrlConn::Connecting { deadline_us } if now >= deadline_us => {
                self.ctrl_connect_failed(false);
            }
            CtrlConn::AwaitHttp { wake_us, .. } if now >= wake_us => {
                if self.phase == Phase::QuitJoinCtrl {
                    self.quit_join_ctrl_done(true);
                } else {
                    self.ctrl_http_timeout();
                }
            }
            _ => {}
        }
    }

    // ---- Senkusha -----------------------------------------------------------------------------

    fn start_senkusha(&mut self) {
        let tag = rng_u32(&self.rng);
        let takion = match TakionMachine::new(TakionConfig {
            protocol_version: 7,
            tag_local: tag,
            enable_crypt: false,
            disable_audio_video: DisableAudioVideo::None,
            av_reorder_timeout_us: 0,
        }) {
            Ok(t) => t,
            Err(_) => {
                self.quit(true);
                return;
            }
        };
        let mut machine = SenkushaMachine::new(SenkushaConfig::default(), 0);
        let rng = self.rng.clone();
        machine.set_tag_source(Box::new(move || rng_u32(&rng)));
        self.io.push_back(SessionIo::Open {
            channel: RpChannel::Senkusha,
            dont_fragment: true,
        });
        let mut run = SenkushaRun {
            takion,
            machine,
            socket_open: true,
            result: None,
        };
        run.takion.start(self.now_us);
        run.machine.start(self.now_us);
        self.senkusha = Some(run);
        self.phase = Phase::Senkusha;
        self.events
            .push_back(SessionEvent::Stage(SessionStage::Senkusha));
        self.drive_senkusha();
    }

    /// Sends Senkusha's actions, closes its socket when its Takion connection ends and finishes
    /// the probe when it is done.
    fn drive_senkusha(&mut self) {
        let now = self.now_us;
        let Some(run) = self.senkusha.as_mut() else {
            return;
        };
        loop {
            while let Some(a) = run.machine.poll_action() {
                match a {
                    SenkushaAction::SendTakionData {
                        chunk_flags,
                        channel,
                        payload,
                        expect_data_ack,
                    } => match run
                        .takion
                        .send_message_data_us(chunk_flags, channel, &payload, now)
                    {
                        Ok(seq) if expect_data_ack => run.machine.note_sent_data_seq_num(seq),
                        Ok(_) => {}
                        Err(_) => run.machine.on_send_failed(),
                    },
                    SenkushaAction::SendRawDatagram(d) => {
                        if run.takion.send_raw(d).is_err() {
                            run.machine.on_send_failed();
                        }
                    }
                    SenkushaAction::Completed(r) => run.result = Some(Some(r)),
                    SenkushaAction::Failed(_) => run.result = Some(None),
                }
            }
            if run.result.is_some() && run.takion.phase() != TakionPhase::Disconnected {
                // quit_takion: chiaki_takion_close
                let mut h = SenkushaEvents {
                    machine: &mut run.machine,
                    now_us: now,
                };
                run.takion.close(&mut h);
                continue;
            }
            break;
        }
        while let Some(d) = run.takion.poll_transmit() {
            if run.socket_open {
                self.io.push_back(SessionIo::Send {
                    channel: RpChannel::Senkusha,
                    data: d,
                });
            }
        }
        if run.socket_open && run.takion.phase() == TakionPhase::Disconnected {
            run.socket_open = false;
            self.io.push_back(SessionIo::Close {
                channel: RpChannel::Senkusha,
            });
        }
        if let Some(result) = run.result {
            self.senkusha = None;
            self.senkusha_done(result);
        }
    }

    /// The session thread after `chiaki_senkusha_run` returned.
    fn senkusha_done(&mut self, result: Option<SenkushaResult>) {
        if self.should_stop {
            self.quit_reason = QuitReason::Stopped;
            self.quit(true);
            return;
        }
        if self.ctrl_failed {
            self.quit(true);
            return;
        }
        let measured = result.is_some();
        match result {
            Some(r) => {
                self.mtu_in = r.mtu_in;
                self.mtu_out = r.mtu_out;
                self.rtt_us = r.rtt_us;
            }
            None => {
                self.mtu_in = SENKUSHA_FALLBACK_MTU;
                self.mtu_out = SENKUSHA_FALLBACK_MTU;
                self.rtt_us = SENKUSHA_FALLBACK_RTT_US;
                self.dont_fragment = false;
            }
        }
        self.events.push_back(SessionEvent::NetworkProbe {
            mtu_in: self.mtu_in,
            mtu_out: self.mtu_out,
            rtt_us: self.rtt_us,
            measured,
        });
        if self.config.psn_port.is_some() {
            self.io.push_back(SessionIo::SwitchToStream);
            self.phase = Phase::SwitchWait {
                deadline_us: self.now_us + SESSION_EXPECT_TIMEOUT_MS * 1000,
            };
            self.advance();
            return;
        }
        self.start_stream();
    }

    // ---- stream connection --------------------------------------------------------------------

    fn start_stream(&mut self) {
        let mut handshake_key = [0u8; 16];
        rng_fill(&self.rng, &mut handshake_key);
        let ecdh = match self.rng.lock() {
            Ok(mut r) => r.new_ecdh(),
            Err(_) => Err(ProtoError::RandomError),
        };
        let Ok(ecdh) = ecdh else {
            self.quit(true);
            return;
        };
        let Some(rpcrypt) = self.rpcrypt.clone() else {
            self.quit(true);
            return;
        };
        let tag_local = rng_u32(&self.rng);
        let config = StreamConnectionConfig {
            target: self.target,
            handshake_key,
            session_id: self.session_id().unwrap_or_default().to_owned(),
            mtu_in: self.mtu_in,
            mtu_out: self.mtu_out,
            rtt_us: self.rtt_us,
            video_profile: self.video_profile(),
            adaptive_resolution: self.config.adaptive_resolution,
            enable_dualsense: self.config.enable_dualsense,
            enable_idr_on_fec_failure: self.config.enable_idr_on_fec_failure,
            disable_audio_video: self.config.disable_audio_video,
            packet_loss_max: self.config.packet_loss_max,
            psn: false,
            tag_local,
        };
        let mut stream = match StreamConnection::new(config, rpcrypt, ecdh) {
            Ok(s) => s,
            Err(_) => {
                self.quit(true);
                return;
            }
        };
        if self.ctrl_failed {
            stream.set_ctrl_failed();
        }
        stream.set_controller_state(self.controller_state, self.now_us);
        self.io.push_back(SessionIo::Open {
            channel: RpChannel::Stream,
            dont_fragment: self.dont_fragment,
        });
        self.stream_socket_open = true;
        self.phase = Phase::Stream;
        self.events
            .push_back(SessionEvent::Stage(SessionStage::StreamConnect));
        stream.start(self.now_us);
        self.stream = Some(stream);
        self.drain_stream();
        // `chiaki_mutex_unlock` before `chiaki_stream_connection_run`.
        self.release_state_mutex();
    }

    fn drain_stream(&mut self) {
        let Some(stream) = self.stream.as_mut() else {
            return;
        };
        while let Some(d) = stream.poll_transmit() {
            if self.stream_socket_open {
                self.io.push_back(SessionIo::Send {
                    channel: RpChannel::Stream,
                    data: d,
                });
            }
        }
        if self.stream_socket_open && stream.takion().phase() == TakionPhase::Disconnected {
            self.stream_socket_open = false;
            self.io.push_back(SessionIo::Close {
                channel: RpChannel::Stream,
            });
        }
        let mut finished = None;
        while let Some(e) = stream.poll_event() {
            match e {
                StreamEvent::Finished(reason) => finished = Some(reason),
                StreamEvent::Connected => {
                    self.events
                        .push_back(SessionEvent::Stage(SessionStage::Streaming));
                    self.events.push_back(SessionEvent::Stream(StreamEvent::Connected));
                }
                other => self.events.push_back(SessionEvent::Stream(other)),
            }
        }
        if let Some(reason) = finished
            && self.phase == Phase::Stream
        {
            self.stream_finished(reason);
        }
    }

    /// `session_thread_func` after `chiaki_stream_connection_run` returned.
    fn stream_finished(&mut self, reason: StreamEndReason) {
        let takion_lost = matches!(reason, StreamEndReason::TakionLost);
        match reason {
            StreamEndReason::RemoteDisconnected(text) => {
                self.quit_reason = if text == "Server shutting down" {
                    QuitReason::StreamConnectionRemoteShutdown
                } else {
                    QuitReason::StreamConnectionRemoteDisconnected
                };
                self.quit_reason_str = Some(text);
            }
            StreamEndReason::CtrlLost if !self.should_stop => {
                if matches!(self.quit_reason, QuitReason::None | QuitReason::Stopped) {
                    self.quit_reason = QuitReason::CtrlUnknown;
                }
                if self.quit_reason_str.is_none() {
                    self.quit_reason_str =
                        Some("Connection lost: the control channel to the console closed".to_owned());
                }
            }
            StreamEndReason::Stopped | StreamEndReason::CtrlLost => {
                self.quit_reason = QuitReason::Stopped;
            }
            StreamEndReason::TakionLost
            | StreamEndReason::TakionConnectFailed
            | StreamEndReason::BangFailed
            | StreamEndReason::StreamInfoFailed
            | StreamEndReason::SendBigFailed => {
                self.quit_reason = QuitReason::StreamConnectionUnknown;
                let lost = takion_lost || self.stream.as_ref().is_some_and(|s| s.takion_lost());
                if lost && self.quit_reason_str.is_none() {
                    self.quit_reason_str = Some(
                        "Connection lost: the video stream socket stopped working".to_owned(),
                    );
                }
            }
        }
        self.quit(true);
    }

    // ---- the session thread -------------------------------------------------------------------

    /// Evaluates the session thread's current wait after any input.
    fn advance(&mut self) {
        loop {
            let now = self.now_us;
            match self.phase {
                Phase::PostRequestWait { until_us } => {
                    if self.should_stop || self.ctrl_failed || now >= until_us {
                        self.start_ctrl();
                        self.phase = Phase::CtrlStartWait {
                            deadline_us: now + SESSION_EXPECT_CTRL_START_MS * 1000,
                        };
                        continue;
                    }
                    return;
                }
                Phase::CtrlStartWait { deadline_us } => {
                    // PSN: the session id only comes after the data hole; the login result counts
                    let pred = self.should_stop
                        || self.ctrl_failed
                        || self.session_id_received
                        || self.pin_requested
                        || (self.config.psn_port.is_some() && self.ctrl_login_state.is_some());
                    if !pred && now < deadline_us {
                        return;
                    }
                    if self.should_stop {
                        self.quit_reason = QuitReason::Stopped;
                        self.quit(true);
                        return;
                    }
                    if self.ctrl_failed {
                        self.ctrl_failed_quit();
                        return;
                    }
                    if self.login_refused_at_home() {
                        // A made-up session id leads nowhere and leaves the console "in use" for a while
                        self.quit_reason = QuitReason::PsnCtrlLoginRejected;
                        self.quit_reason_str = Some(format!("ctrl login state {:#x}", self.ctrl_login_state.unwrap_or(0)));
                        self.quit(true);
                        return;
                    }
                    self.after_ctrl_start_wait();
                    continue;
                }
                Phase::PinWait => {
                    if !(self.should_stop || self.ctrl_failed || self.pin_entered.is_some()) {
                        return;
                    }
                    if self.should_stop {
                        self.quit_reason = QuitReason::Stopped;
                        self.quit(true);
                        return;
                    }
                    if self.ctrl_failed {
                        self.ctrl_failed_quit();
                        return;
                    }
                    if let Some(pin) = self.pin_entered.take()
                        && let Some(ctrl) = self.ctrl.as_mut()
                    {
                        let _ = ctrl.machine.send_login_pin(&pin);
                    }
                    self.drain_ctrl();
                    self.phase = Phase::PinSentWait {
                        deadline_us: now + SESSION_EXPECT_CTRL_START_MS * 1000,
                    };
                    continue;
                }
                Phase::PinSentWait { deadline_us } => {
                    let pred = self.should_stop
                        || self.ctrl_failed
                        || self.session_id_received
                        || self.pin_requested;
                    if !pred && now < deadline_us {
                        return;
                    }
                    if self.should_stop {
                        self.quit_reason = QuitReason::Stopped;
                        self.quit(true);
                        return;
                    }
                    self.after_ctrl_start_wait();
                    continue;
                }
                Phase::PostPunchWait { deadline_us } => {
                    let pred = self.should_stop
                        || self.ctrl_failed
                        || self.session_id_received
                        || self.pin_requested;
                    if !pred && now < deadline_us {
                        return;
                    }
                    if self.should_stop {
                        self.quit_reason = QuitReason::Stopped;
                        self.quit(true);
                        return;
                    }
                    self.after_data_hole();
                    continue;
                }
                Phase::SwitchWait { deadline_us } => {
                    if self.should_stop {
                        self.quit_reason = QuitReason::Stopped;
                        self.quit(true);
                        return;
                    }
                    if self.switch_acked {
                        self.start_stream();
                        continue;
                    }
                    if self.ctrl_failed || now >= deadline_us {
                        // "Failed to receive switch to stream connection ack!"
                        if self.quit_reason == QuitReason::None {
                            self.quit_reason = QuitReason::CtrlUnknown;
                        }
                        self.quit(true);
                        return;
                    }
                    return;
                }
                _ => return,
            }
        }
    }

    /// PSN: the data hole punch ended (`chiaki_holepunch_session_punch_hole(DATA)`).
    pub fn on_data_punched(&mut self, ok: bool, now_us: u64) {
        self.now_us = now_us;
        if self.phase != Phase::DataPunch {
            return;
        }
        if !ok {
            if self.should_stop {
                self.quit_reason = QuitReason::Stopped;
            } else if self.ctrl_login_state.is_some_and(|s| s > 1) && !self.ctrl_failed {
                self.quit_reason = QuitReason::PsnCtrlLoginRejected;
                if self.quit_reason_str.is_none() {
                    self.quit_reason_str = Some(format!("ctrl login state {:#x}", self.ctrl_login_state.unwrap_or(0)));
                }
            } else if !self.ctrl_failed || self.quit_reason == QuitReason::None {
                self.quit_reason = QuitReason::PsnDataConnectionFailed;
                if self.quit_reason_str.is_none() {
                    self.quit_reason_str = Some(format!(
                        "psn data connection failed, ctrl login state {}",
                        self.ctrl_login_state.map_or(-1, i32::from)
                    ));
                }
            }
            self.quit(true);
            return;
        }
        if self.should_stop {
            self.quit_reason = QuitReason::Stopped;
            self.quit(true);
            return;
        }
        self.data_punched = true;
        self.phase = Phase::PostPunchWait {
            deadline_us: now_us + SESSION_EXPECT_TIMEOUT_MS * 1000,
        };
        self.advance();
    }

    /// The `while(session->ctrl_login_pin_requested)` loop head and what follows it.
    fn after_ctrl_start_wait(&mut self) {
        if self.config.psn_port.is_some() && !self.data_punched && self.ctrl_login_state.is_some_and(|s| s > 1) {
            // The console refused the login over PSN: it never sends the data OFFER
            self.quit_reason = QuitReason::PsnCtrlLoginRejected;
            if self.quit_reason_str.is_none() {
                self.quit_reason_str = Some(format!("ctrl login state {:#x}", self.ctrl_login_state.unwrap_or(0)));
            }
            self.quit(true);
            return;
        }
        if self.pin_requested {
            self.pin_requested = false;
            let pin_incorrect = self.pin_incorrect;
            self.pin_incorrect = true;
            self.events
                .push_back(SessionEvent::Stage(SessionStage::LoginPin));
            self.events
                .push_back(SessionEvent::LoginPinRequest { pin_incorrect });
            self.phase = Phase::PinWait;
            return;
        }
        if self.config.psn_port.is_some() && !self.data_punched {
            // The data hole is punched without the state mutex (ctrl keeps running meanwhile)
            self.phase = Phase::DataPunch;
            self.io.push_back(SessionIo::PunchData);
            return;
        }
        self.after_data_hole();
    }

    /// The session id check (fallback) and Senkusha, after the ctrl start (LAN) or the data hole (PSN).
    fn after_data_hole(&mut self) {
        if !self.session_id_received {
            // "Ctrl did not receive session id": fallback id + the features burst.
            let now_ms = self.now_us / 1000;
            if let Some(ctrl) = self.ctrl.as_mut() {
                let _ = ctrl.machine.apply_fallback_session_id((now_ms / 1000) as i64);
            }
            self.drain_ctrl();
        }
        if !self.session_id_received {
            self.ctrl_failed_quit();
            return;
        }
        self.start_senkusha();
    }

    fn ctrl_failed_quit(&mut self) {
        if self.quit_reason == QuitReason::None {
            self.quit_reason = QuitReason::CtrlUnknown;
        }
        self.quit(true);
    }

    /// `quit_ctrl:` (stop the ctrl thread) / `quit:` and the QUIT event.
    fn quit(&mut self, stop_ctrl: bool) {
        self.mutex_waiters.clear();
        if stop_ctrl {
            if self
                .ctrl
                .as_ref()
                .is_some_and(|c| matches!(c.state, CtrlConn::AwaitHttp { .. }))
            {
                self.phase = Phase::QuitJoinCtrl;
                return;
            }
            self.ctrl_end(None);
        }
        self.finish_quit();
    }

    /// The ctrl thread's HTTP wait in [`Phase::QuitJoinCtrl`] ended (response or timeout): with
    /// the stop flag set it closes its socket, and the retry connection after a timeout is closed
    /// before it gets anywhere.
    fn quit_join_ctrl_done(&mut self, timed_out: bool) {
        if let Some(ctrl) = self.ctrl.as_mut() {
            let channel = ctrl.channel();
            ctrl.state = CtrlConn::Ended;
            self.io.push_back(SessionIo::Close { channel });
            if timed_out && !ctrl.retried {
                ctrl.retried = true;
                ctrl.attempt += 1;
                self.io.push_back(SessionIo::Close {
                    channel: ctrl.channel(),
                });
            }
        }
        self.finish_quit();
    }

    fn finish_quit(&mut self) {
        self.phase = Phase::Done;
        self.events
            .push_back(SessionEvent::Stage(SessionStage::Finished));
        self.events.push_back(SessionEvent::Quit {
            reason: self.quit_reason,
            reason_str: self.quit_reason_str.clone(),
        });
    }
}
