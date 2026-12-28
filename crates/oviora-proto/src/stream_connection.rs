//! Sans-IO stream connection (`streamconnection.c`): Takion connect, BIG / BANG key exchange,
//! StreamInfo, heartbeats, congestion reports, controller feedback, and the audio / video / haptics
//! receivers fed from decrypted AV packets.
//!
//! The C version runs `chiaki_stream_connection_run` on its own thread and waits on condition
//! variables between the steps; here the same steps run when the event that ends each wait
//! arrives, and the waits' timeouts become deadlines checked in [`StreamConnection::on_tick`].

use std::collections::VecDeque;

use prost::Message as _;

use crate::audio_sender::AudioSender;
use crate::audio_receiver::{AUDIO_HEADER_SIZE, AudioHeader, AudioOutput, AudioReceiver};
use crate::congestion::{CongestionControl, PacketStats};
use crate::ecdh::Ecdh;
use crate::feedback::{FeedbackAction, FeedbackThread, ProtocolControllerState};
use crate::launchspec::LaunchSpec;
use crate::rpcrypt::RpCrypt;
use crate::rpcrypt::gkcrypt::{GkCrypt, HANDSHAKE_KEY_SIZE};
use crate::takion::{
    DisableAudioVideo, TakionConfig, TakionEvent, TakionHandler, TakionMachine,
    TakionMessageDataType, TakionPhase,
};
use crate::tkproto::{
    BigPayload, ControllerConnectionPayload, CorruptFramePayload, DisconnectPayload,
    StreamInfoPayload, TakionMessage, controller_connection_payload, takion_message,
};
use crate::types::{ProtoError, Target, VideoProfile};
use crate::video_receiver::{
    StreamVideoProfile, VIDEO_PROFILES_MAX, VideoFrameInfo, VideoReceiver, VideoReceiverHost,
};

/// UDP port of the stream connection (`STREAM_CONNECTION_PORT`).
pub const STREAM_CONNECTION_PORT: u16 = 9296;
/// Wait for BANG and for StreamInfo (`EXPECT_TIMEOUT_MS`).
pub const STREAM_EXPECT_TIMEOUT_MS: u64 = 5000;
/// Wait for the Takion handshake (`TAKION_CONNECT_TIMEOUT_MS`).
pub const STREAM_TAKION_CONNECT_TIMEOUT_MS: u64 = 14_000;
/// Heartbeat period while streaming (`HEARTBEAT_INTERVAL_MS`).
pub const STREAM_HEARTBEAT_INTERVAL_MS: u64 = 1000;
/// Video reorder wait on internet (PSN) streams, ~2 frames.
pub const STREAM_PSN_AV_REORDER_TIMEOUT_US: u32 = 32_000;
/// Reason sent in the client's DISCONNECT message.
pub const STREAM_CLIENT_DISCONNECT_REASON: &str = "Client Disconnecting";

const ECDH_PUB_KEY_MAX: usize = 128;
const ECDH_SIG_MAX: usize = 32;
const DISCONNECT_REASON_MAX: usize = 255;

/// Stream connection parameters taken from the session (`ChiakiSession` / `ChiakiConnectInfo`).
#[derive(Debug, Clone)]
pub struct StreamConnectionConfig {
    pub target: Target,
    pub handshake_key: [u8; HANDSHAKE_KEY_SIZE],
    /// Session id from the ctrl channel (sent as `BigPayload.session_key`).
    pub session_id: String,
    pub mtu_in: u32,
    pub mtu_out: u32,
    pub rtt_us: u64,
    pub video_profile: VideoProfile,
    pub adaptive_resolution: bool,
    pub enable_dualsense: bool,
    pub enable_idr_on_fec_failure: bool,
    pub disable_audio_video: DisableAudioVideo,
    /// Highest packet loss share reported to the console.
    pub packet_loss_max: f64,
    /// The socket came from PSN hole punching (internet stream): longer video reorder wait.
    pub psn: bool,
    /// Takion local tag (`chiaki_random_32()`).
    pub tag_local: u32,
}

/// Where the connection stands (`StreamConnectionState` plus the run loop's position).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamConnectionState {
    Idle,
    TakionConnect,
    ExpectBang,
    ExpectStreamInfo,
    Running,
    Closed,
}

/// Why the connection ended (the return value of `chiaki_stream_connection_run`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamEndReason {
    /// [`StreamConnection::stop`] (`CHIAKI_ERR_CANCELED`).
    Stopped,
    /// The console sent DISCONNECT (`CHIAKI_ERR_DISCONNECTED`).
    RemoteDisconnected(String),
    /// The ctrl channel ended (`CHIAKI_ERR_CANCELED`).
    CtrlLost,
    /// The Takion connection ended on its own (`CHIAKI_ERR_NETWORK`).
    TakionLost,
    /// The Takion handshake did not finish in time.
    TakionConnectFailed,
    /// No usable BANG.
    BangFailed,
    /// No usable StreamInfo.
    StreamInfoFailed,
    /// BIG could not be built or sent.
    SendBigFailed,
}

/// Console connection quality report (`CONNECTIONQUALITY`).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct ConnectionQuality {
    pub target_bitrate: u32,
    pub upstream_bitrate: u32,
    pub upstream_loss: f32,
    pub disable_upstream_audio: bool,
    pub rtt: f64,
    pub loss: u64,
    /// Our own measured video bitrate since the previous report, in Mbit/s.
    pub measured_bitrate: f64,
    /// Our own measured packet loss (0..1), the congestion control's latest window.
    pub packet_loss: f64,
}

/// Output of a [`StreamConnection`] (session events and media samples).
#[derive(Debug, Clone, PartialEq)]
pub enum StreamEvent {
    /// Streaming started (`CHIAKI_EVENT_CONNECTED`).
    Connected,
    Rumble {
        unknown: u8,
        left: u8,
        right: u8,
    },
    TriggerEffects {
        type_left: u8,
        type_right: u8,
        left: [u8; 10],
        right: [u8; 10],
    },
    MotionReset,
    HapticIntensity(u8),
    TriggerIntensity(u8),
    LedColor([u8; 3]),
    PlayerIndex(u8),
    VideoConfig(StreamVideoProfile),
    VideoFrame {
        data: Vec<u8>,
        info: VideoFrameInfo,
    },
    VideoFecFailure {
        frame_index: i32,
        idr_request_sent: bool,
    },
    AudioHeader(AudioHeader),
    /// `None`: conceal one lost frame.
    AudioFrame(Option<Vec<u8>>),
    HapticsFrame(Vec<u8>),
    ConnectionQuality(ConnectionQuality),
    Finished(StreamEndReason),
}

/// Encodes a `TakionMessage` of `payload_type` without payload (heartbeat, IDR request, ...).
pub fn encode_simple_message(payload_type: takion_message::PayloadType) -> Vec<u8> {
    TakionMessage {
        r#type: payload_type as i32,
        ..Default::default()
    }
    .encode_to_vec()
}

/// `stream_connection_send_corrupt_frame` payload.
pub fn encode_corrupt_frame(start: u16, end: u16) -> Vec<u8> {
    TakionMessage {
        r#type: takion_message::PayloadType::Corruptframe as i32,
        corrupt_payload: Some(CorruptFramePayload {
            start: u32::from(start),
            end: u32::from(end),
        }),
        ..Default::default()
    }
    .encode_to_vec()
}

/// `stream_connection_send_disconnect` payload.
pub fn encode_client_disconnect() -> Vec<u8> {
    TakionMessage {
        r#type: takion_message::PayloadType::Disconnect as i32,
        disconnect_payload: Some(DisconnectPayload {
            reason: STREAM_CLIENT_DISCONNECT_REASON.to_owned(),
            extended_info: None,
        }),
        ..Default::default()
    }
    .encode_to_vec()
}

/// `stream_connection_send_controller_connection` payload.
pub fn encode_controller_connection(enable_dualsense: bool) -> Vec<u8> {
    let controller_type = if enable_dualsense {
        controller_connection_payload::ControllerType::Dualsense
    } else {
        controller_connection_payload::ControllerType::Dualshock4
    };
    TakionMessage {
        r#type: takion_message::PayloadType::Controllerconnection as i32,
        controller_connection_payload: Some(ControllerConnectionPayload {
            controller_id: None,
            connected: Some(true),
            controller_type: Some(controller_type as i32),
        }),
        ..Default::default()
    }
    .encode_to_vec()
}

/// `stream_connection_enable_microphone` payload: a StreamInfo carrying the microphone format.
pub fn encode_enable_microphone() -> Vec<u8> {
    let header = AudioHeader::new(16, 1, 48_000, 480).save();
    TakionMessage {
        r#type: takion_message::PayloadType::Streaminfo as i32,
        stream_info_payload: Some(StreamInfoPayload {
            audio_header: header.to_vec(),
            ..Default::default()
        }),
        ..Default::default()
    }
    .encode_to_vec()
}

/// Encodes the BIG message (`stream_connection_send_big`).
pub fn encode_big(
    takion_version: u8,
    session_id: &str,
    launch_spec_b64: &str,
    ecdh_pub_key: &[u8],
    ecdh_sig: &[u8],
) -> Vec<u8> {
    TakionMessage {
        r#type: takion_message::PayloadType::Big as i32,
        big_payload: Some(BigPayload {
            client_version: u32::from(takion_version),
            session_key: session_id.to_owned(),
            launch_spec: launch_spec_b64.to_owned(),
            encrypted_key: vec![0, 0, 0, 0],
            ecdh_pub_key: Some(ecdh_pub_key.to_vec()),
            ecdh_sig: Some(ecdh_sig.to_vec()),
        }),
        ..Default::default()
    }
    .encode_to_vec()
}

/// Splits BIG into DATA chunks that fit the MTU (`stream_connection_send_big`): returns
/// `(chunk_flags, is_continuation, range)` per datagram.
pub fn split_big(
    total: usize,
    mtu_in: u32,
    mtu_out: u32,
) -> Vec<(u8, bool, core::ops::Range<usize>)> {
    let mut out = Vec::new();
    let mut total_size = total as i32;
    let mtu = mtu_in.min(mtu_out).wrapping_sub(50);
    let mut buf_pos = 0usize;
    let mut first = true;
    // C compares the unsigned MTU with signed sums, i.e. as unsigned.
    while mtu < (total_size + 26) as u32 || (mtu < (total_size + 25) as u32 && !first) {
        let buf_size = if first {
            mtu.wrapping_sub(26)
        } else {
            mtu.wrapping_sub(25)
        } as usize;
        if buf_size == 0 || buf_pos + buf_size > total {
            break; // only with absurd MTUs, where C would read past its buffer
        }
        out.push((0, !first, buf_pos..buf_pos + buf_size));
        first = false;
        buf_pos += buf_size;
        total_size -= buf_size as i32;
    }
    if total_size > 0 {
        out.push((1, !first, buf_pos..buf_pos + total_size as usize));
    }
    out
}

struct StreamInner {
    config: StreamConnectionConfig,
    rpcrypt: RpCrypt,
    ecdh: Ecdh,
    now_us: u64,
    state: StreamConnectionState,
    state_finished: bool,
    state_failed: bool,
    /// End of the run loop's current wait (C waits `timeout_ms` from the moment it starts waiting).
    deadline_us: u64,
    should_stop: bool,
    remote_disconnected: bool,
    remote_disconnect_reason: Option<String>,
    takion_lost: bool,
    ctrl_failed: bool,
    ctrl_failed_ticks: u32,
    ctrl_lost: bool,
    ecdh_secret: Option<[u8; 32]>,
    streaminfo_early_buf: Option<Vec<u8>>,
    led_state: [u8; 3],
    player_index: u8,
    haptic_intensity: u8,
    trigger_intensity: u8,
    packet_stats: PacketStats,
    congestion: CongestionControl,
    /// The congestion control thread's next report (every 200 ms from its start).
    congestion_next_us: Option<u64>,
    feedback: Option<FeedbackThread>,
    controller_state: ProtocolControllerState,
    heartbeat_next_us: u64,
    video_receiver: VideoReceiver,
    audio_receiver: AudioReceiver,
    haptics_receiver: AudioReceiver,
    quality: ConnectionQuality,
    quality_reports: u64,
    events: VecDeque<StreamEvent>,
    finished: bool,
}

/// Sans-IO port of `ChiakiStreamConnection`.
pub struct StreamConnection {
    takion: TakionMachine,
    inner: StreamInner,
    // mic: upstream microphone packets (`ChiakiAudioSender`)
    mic_sender: AudioSender,
}

impl StreamConnection {
    /// `chiaki_stream_connection_init` plus the receivers created at the start of `run`.
    ///
    /// `rpcrypt` encrypts the LaunchSpec; `ecdh` is the session's key pair.
    pub fn new(
        config: StreamConnectionConfig,
        rpcrypt: RpCrypt,
        ecdh: Ecdh,
    ) -> Result<Self, ProtoError> {
        let takion = TakionMachine::new(TakionConfig {
            protocol_version: if config.target.is_ps5() { 12 } else { 9 },
            tag_local: config.tag_local,
            enable_crypt: true,
            disable_audio_video: config.disable_audio_video,
            av_reorder_timeout_us: if config.psn {
                STREAM_PSN_AV_REORDER_TIMEOUT_US
            } else {
                0
            },
        })?;
        let inner = StreamInner {
            video_receiver: VideoReceiver::new(
                config.video_profile.codec,
                config.enable_idr_on_fec_failure,
            ),
            congestion: CongestionControl::new(config.packet_loss_max),
            config,
            rpcrypt,
            ecdh,
            now_us: 0,
            state: StreamConnectionState::Idle,
            state_finished: false,
            state_failed: false,
            deadline_us: 0,
            should_stop: false,
            remote_disconnected: false,
            remote_disconnect_reason: None,
            takion_lost: false,
            ctrl_failed: false,
            ctrl_failed_ticks: 0,
            ctrl_lost: false,
            ecdh_secret: None,
            streaminfo_early_buf: None,
            led_state: [0; 3],
            player_index: 0,
            haptic_intensity: 1, // Strong
            trigger_intensity: 1,
            packet_stats: PacketStats::new(),
            congestion_next_us: None,
            feedback: None,
            controller_state: ProtocolControllerState::idle(),
            heartbeat_next_us: 0,
            audio_receiver: AudioReceiver::new(),
            haptics_receiver: AudioReceiver::new(),
            quality: ConnectionQuality::default(),
            quality_reports: 0,
            events: VecDeque::new(),
            finished: false,
        };
        // mic: the sender is made with the session (`chiaki_audio_sender_init`)
        let mic_sender = AudioSender::new(inner.config.target.is_ps5());
        Ok(Self {
            takion,
            inner,
            mic_sender,
        })
    }

    #[inline]
    pub const fn state(&self) -> StreamConnectionState {
        self.inner.state
    }

    #[inline]
    pub const fn takion(&self) -> &TakionMachine {
        &self.takion
    }

    #[inline]
    pub const fn video_receiver(&self) -> &VideoReceiver {
        &self.inner.video_receiver
    }

    #[inline]
    pub const fn packet_stats(&self) -> &PacketStats {
        &self.inner.packet_stats
    }

    /// Latest console connection quality report.
    #[inline]
    pub const fn connection_quality(&self) -> &ConnectionQuality {
        &self.inner.quality
    }

    /// The shared ECDH secret after BANG.
    #[inline]
    pub const fn ecdh_secret(&self) -> Option<&[u8; 32]> {
        self.inner.ecdh_secret.as_ref()
    }

    /// Next datagram to send to the console.
    pub fn poll_transmit(&mut self) -> Option<Vec<u8>> {
        self.takion.poll_transmit()
    }

    /// Next session event or media sample.
    pub fn poll_event(&mut self) -> Option<StreamEvent> {
        self.inner.events.pop_front()
    }

    /// Starts the Takion handshake and the congestion reports (start of `run`).
    pub fn start(&mut self, now_us: u64) {
        if self.inner.state != StreamConnectionState::Idle {
            return;
        }
        self.inner.now_us = now_us;
        self.inner.state = StreamConnectionState::TakionConnect;
        self.inner.state_finished = false;
        self.inner.state_failed = false;
        self.inner.deadline_us = now_us + STREAM_TAKION_CONNECT_TIMEOUT_MS * 1000;
        self.takion.start(now_us);
        // The congestion thread starts with the Takion connect.
        self.inner.congestion_next_us =
            Some(now_us + crate::congestion::CONGESTION_CONTROL_INTERVAL_MS * 1000);
        // A stop that came before `run` ends the wait for the Takion connect at once.
        self.inner.check_run_progress(&mut self.takion);
    }

    /// One received datagram from the console.
    pub fn on_datagram(&mut self, datagram: &[u8], now_us: u64) {
        self.inner.now_us = now_us;
        self.takion.on_datagram(datagram, now_us, &mut self.inner);
        self.inner.check_run_progress(&mut self.takion);
    }

    /// Takion receive timeout only (handshake retries, video reorder timeout).
    pub fn on_takion_timeout(&mut self, now_us: u64) {
        self.inner.now_us = now_us;
        self.takion.on_timeout(now_us, &mut self.inner);
        self.inner.check_run_progress(&mut self.takion);
    }

    /// Drives every timer that is due at `now_us`: the Takion receive timeout, the send buffer
    /// thread, the congestion thread, the feedback thread, heartbeats and the run loop's waits.
    pub fn on_tick(&mut self, now_us: u64) {
        self.inner.now_us = now_us;
        if self.takion.next_timeout_us().is_some_and(|t| now_us >= t) {
            self.takion.on_timeout(now_us, &mut self.inner);
            self.inner.check_run_progress(&mut self.takion);
        }
        self.takion.on_resend_timer(now_us);

        if let Some(next) = self.inner.congestion_next_us
            && now_us >= next
        {
            let packet = self.inner.congestion.step(&mut self.inner.packet_stats);
            let _ = self.takion.send_congestion(&packet);
            self.inner.congestion_next_us =
                Some(now_us + crate::congestion::CONGESTION_CONTROL_INTERVAL_MS * 1000);
        }

        if let Some(fb) = self.inner.feedback.as_mut() {
            let actions = fb.poll(now_us);
            send_feedback_actions(&mut self.takion, actions);
        }
        if self.inner.finished {
            return;
        }

        match self.inner.state {
            StreamConnectionState::TakionConnect
            | StreamConnectionState::ExpectBang
            | StreamConnectionState::ExpectStreamInfo => {
                if now_us >= self.inner.deadline_us {
                    self.inner.on_wait_timeout(&mut self.takion);
                }
            }
            StreamConnectionState::Running => {
                if now_us >= self.inner.heartbeat_next_us {
                    self.inner.heartbeat_next_us = now_us + STREAM_HEARTBEAT_INTERVAL_MS * 1000;
                    if self.inner.ctrl_failed {
                        self.inner.ctrl_failed_ticks += 1;
                        if self.inner.ctrl_failed_ticks >= 2 {
                            self.inner.ctrl_lost = true;
                            self.inner.check_run_progress(&mut self.takion);
                            return;
                        }
                    }
                    let _ = self.inner.send_heartbeat(&mut self.takion);
                }
            }
            StreamConnectionState::Idle | StreamConnectionState::Closed => {}
        }
    }

    /// The earliest time (us) [`Self::on_tick`] has something to do.
    pub fn next_deadline_us(&self) -> Option<u64> {
        let mut best: Option<u64> = None;
        let mut consider = |t: Option<u64>| {
            if let Some(t) = t {
                best = Some(best.map_or(t, |b| b.min(t)));
            }
        };
        consider(self.takion.next_timeout_us());
        consider(self.takion.next_resend_us());
        consider(self.inner.congestion_next_us);
        if let Some(fb) = &self.inner.feedback {
            consider(fb.next_wake_us());
        }
        if !self.inner.finished {
            match self.inner.state {
                StreamConnectionState::TakionConnect
                | StreamConnectionState::ExpectBang
                | StreamConnectionState::ExpectStreamInfo => consider(Some(self.inner.deadline_us)),
                StreamConnectionState::Running => consider(Some(self.inner.heartbeat_next_us)),
                _ => {}
            }
        }
        best
    }

    /// Updates the controller state sent as feedback (`chiaki_session_set_controller_state`).
    pub fn set_controller_state(&mut self, state: ProtocolControllerState, now_us: u64) {
        self.inner.now_us = now_us;
        self.inner.controller_state = state;
        if let Some(fb) = self.inner.feedback.as_mut() {
            let actions = fb.set_controller_state(state, now_us);
            send_feedback_actions(&mut self.takion, actions);
        }
    }

    /// The Takion connection ended on its own after the connect (also set when it is closed after
    /// the run loop already ended, as in C).
    #[inline]
    pub const fn takion_lost(&self) -> bool {
        self.inner.takion_lost
    }

    /// Whether the run loop has returned (the session moves on), see [`StreamEvent::Finished`].
    #[inline]
    pub const fn is_finished(&self) -> bool {
        self.inner.finished
    }

    /// The ctrl channel failed (`session->ctrl_failed`): streaming ends two heartbeats later.
    pub fn set_ctrl_failed(&mut self) {
        self.inner.ctrl_failed = true;
    }

    /// Test runs only: report synthetic loss in these windows (`OVIORA_TEST_REPORT_LOSS`, parsed
    /// with [`crate::congestion::parse_test_loss_windows`]).
    pub fn set_test_loss_windows(&mut self, windows: Vec<crate::congestion::TestLossWindow>) {
        self.inner.congestion.set_test_windows(windows);
    }

    /// Reports downstream (gateway) packet loss in 1/1000 to the console.
    pub fn set_downstream_loss_permille(&mut self, permille: i32) {
        self.inner.congestion.set_downstream_loss_permille(permille);
    }

    /// Requests an IDR frame (`stream_connection_send_idr_request`).
    pub fn send_idr_request(&mut self, now_us: u64) -> Result<(), ProtoError> {
        self.inner.now_us = now_us;
        self.takion
            .send_message_data_us(
                1,
                2,
                &encode_simple_message(takion_message::PayloadType::Idrrequest),
                now_us,
            )
            .map(|_| ())
    }

    // mic: begin
    /// Sends one 40-byte Opus microphone frame (`chiaki_audio_sender_opus_data` +
    /// `chiaki_takion_send_mic_packet`). Frames of another size are dropped as in C. Returns
    /// whether a datagram was queued; nothing is sent before the stream runs (the local key
    /// exists only after BANG).
    pub fn send_mic_audio(&mut self, opus_frame: &[u8], now_us: u64) -> bool {
        self.inner.now_us = now_us;
        if self.inner.state != StreamConnectionState::Running || !self.takion.has_crypt() {
            return false;
        }
        let ps5 = self.mic_sender.ps5();
        match self.mic_sender.opus_data(opus_frame) {
            Some(pkt) => self.takion.send_mic_packet(pkt, ps5).is_ok(),
            None => false,
        }
    }

    /// The microphone packet builder (frame index, history).
    #[inline]
    pub const fn mic_sender(&self) -> &AudioSender {
        &self.mic_sender
    }
    // mic: end

    /// Asks the connection to end (`chiaki_stream_connection_stop`).
    pub fn stop(&mut self, now_us: u64) {
        self.inner.now_us = now_us;
        self.inner.should_stop = true;
        self.inner.check_run_progress(&mut self.takion);
    }
}

fn send_feedback_actions(takion: &mut TakionMachine, actions: Vec<FeedbackAction>) {
    for action in actions {
        match action {
            FeedbackAction::State { seq_num, state } => {
                let _ = takion.send_feedback_state(seq_num, &state);
            }
            FeedbackAction::History {
                seq_num,
                event_count,
                payload,
            } => {
                let _ = takion.send_feedback_history(seq_num, event_count, &payload);
            }
        }
    }
}

impl StreamInner {
    fn now_ms(&self) -> u64 {
        self.now_us / 1000
    }

    /// Continues the run loop once its wait ends (`state_finished_cond_check` became true). As in C
    /// the run thread only gets here after the Takion thread finished handling the packet that
    /// ended the wait (so e.g. the DATA ACK for BANG leaves before what `run` sends next).
    fn check_run_progress(&mut self, takion: &mut TakionMachine) {
        loop {
            if self.finished {
                return;
            }
            let interrupted = self.should_stop || self.remote_disconnected || self.takion_lost;
            match self.state {
                StreamConnectionState::Idle | StreamConnectionState::Closed => return,
                StreamConnectionState::TakionConnect => {
                    if self.should_stop {
                        // CHECK_STOP(close_takion): no DISCONNECT, run returns success.
                        self.finish(takion, StreamEndReason::Stopped);
                    } else if self.state_finished {
                        self.enter_expect_bang(takion);
                        continue;
                    }
                    // A failed connect waits for the deadline.
                    return;
                }
                StreamConnectionState::ExpectBang | StreamConnectionState::ExpectStreamInfo => {
                    if self.should_stop {
                        self.disconnect(takion, StreamEndReason::Stopped);
                    } else if self.state_finished {
                        if self.state == StreamConnectionState::ExpectBang {
                            self.enter_expect_streaminfo(takion);
                        } else {
                            self.enter_running(takion);
                        }
                        continue;
                    } else if interrupted {
                        let reason = if self.state == StreamConnectionState::ExpectBang {
                            StreamEndReason::BangFailed
                        } else {
                            StreamEndReason::StreamInfoFailed
                        };
                        self.disconnect(takion, reason);
                    }
                    return;
                }
                StreamConnectionState::Running => {
                    if interrupted || self.ctrl_lost {
                        self.feedback = None;
                        self.disconnect(takion, StreamEndReason::Stopped);
                    }
                    return;
                }
            }
        }
    }

    fn on_wait_timeout(&mut self, takion: &mut TakionMachine) {
        match self.state {
            StreamConnectionState::TakionConnect => {
                self.finish(takion, StreamEndReason::TakionConnectFailed);
            }
            StreamConnectionState::ExpectBang => {
                self.disconnect(takion, StreamEndReason::BangFailed)
            }
            StreamConnectionState::ExpectStreamInfo => {
                self.disconnect(takion, StreamEndReason::StreamInfoFailed)
            }
            _ => {}
        }
    }

    /// The `disconnect:` label: tell the console, then pick the end reason.
    fn disconnect(&mut self, takion: &mut TakionMachine, fallback: StreamEndReason) {
        self.streaminfo_early_buf = None;
        let _ = takion.send_message_data_us(1, 1, &encode_client_disconnect(), self.now_us);
        let reason = if self.should_stop {
            StreamEndReason::Stopped
        } else if self.remote_disconnected {
            StreamEndReason::RemoteDisconnected(
                self.remote_disconnect_reason.clone().unwrap_or_default(),
            )
        } else if self.ctrl_lost {
            StreamEndReason::CtrlLost
        } else if self.takion_lost {
            StreamEndReason::TakionLost
        } else {
            fallback
        };
        self.finish(takion, reason);
    }

    fn finish(&mut self, takion: &mut TakionMachine, reason: StreamEndReason) {
        self.finished = true;
        self.state = StreamConnectionState::Closed;
        self.congestion_next_us = None;
        self.feedback = None;
        if takion.phase() != TakionPhase::Disconnected {
            // Closing Takion reports DISCONNECT; after the run loop that only marks takion_lost.
            takion.close(self);
        }
        self.events.push_back(StreamEvent::Finished(reason));
    }

    fn send_heartbeat(&mut self, takion: &mut TakionMachine) -> Result<u32, ProtoError> {
        takion.send_message_data_us(
            1,
            1,
            &encode_simple_message(takion_message::PayloadType::Heartbeat),
            self.now_us,
        )
    }

    fn send_big(&mut self, takion: &mut TakionMachine) -> Result<(), ProtoError> {
        let vp = self.config.video_profile;
        let launch_spec = LaunchSpec {
            target: self.config.target,
            mtu: self.config.mtu_in,
            rtt: (self.config.rtt_us / 1000) as u32,
            handshake_key: self.config.handshake_key,
            width: vp.width,
            height: vp.height,
            max_fps: vp.max_fps,
            codec: vp.codec,
            bw_kbps_sent: vp.bitrate,
            adaptive_resolutions: self.config.adaptive_resolution,
        };
        let b64 = launch_spec.format_encrypted_base64(&self.rpcrypt);
        let (pub_key, sig) = self
            .ecdh
            .local_public_key_and_sig(&self.config.handshake_key);
        let msg = encode_big(
            takion.version(),
            &self.config.session_id,
            &b64,
            &pub_key,
            &sig,
        );

        let now_us = self.now_us;
        let mut result = Ok(());
        for (flags, cont, range) in split_big(msg.len(), self.config.mtu_in, self.config.mtu_out) {
            let r = if cont {
                takion.send_message_data_cont_us(flags, 1, &msg[range], now_us)
            } else {
                takion.send_message_data_us(flags, 1, &msg[range], now_us)
            };
            result = r.map(|_| ());
        }
        result
    }

    /// `run` after the Takion CONNECTED callback.
    fn enter_expect_bang(&mut self, takion: &mut TakionMachine) {
        self.state = StreamConnectionState::ExpectBang;
        self.state_finished = false;
        self.state_failed = false;
        self.deadline_us = self.now_us + STREAM_EXPECT_TIMEOUT_MS * 1000;
        if self.send_big(takion).is_err() {
            self.disconnect(takion, StreamEndReason::SendBigFailed);
        }
    }

    /// `run` after BANG was handled.
    fn enter_expect_streaminfo(&mut self, takion: &mut TakionMachine) {
        self.state = StreamConnectionState::ExpectStreamInfo;
        self.state_finished = false;
        self.state_failed = false;
        self.deadline_us = self.now_us + STREAM_EXPECT_TIMEOUT_MS * 1000;
        if let Some(buf) = self.streaminfo_early_buf.take() {
            self.data_expect_streaminfo(takion, &buf);
        }
        // `state_finished` set here makes `check_run_progress` go on to `enter_running` at once.
    }

    /// `run` after StreamInfo: feedback sender up, CONNECTED, heartbeat loop.
    fn enter_running(&mut self, takion: &mut TakionMachine) {
        let mut fb = FeedbackThread::new();
        let now_us = self.now_us;
        let _ = fb.set_controller_state(self.controller_state, now_us);
        self.state = StreamConnectionState::Running;
        self.state_finished = false;
        self.state_failed = false;
        self.heartbeat_next_us = now_us + STREAM_HEARTBEAT_INTERVAL_MS * 1000;
        self.events.push_back(StreamEvent::Connected);
        // The sender thread starts once `run` waits for its first heartbeat tick.
        let actions = fb.start(now_us);
        self.feedback = Some(fb);
        send_feedback_actions(takion, actions);
    }

    fn data_protobuf(&mut self, takion: &mut TakionMachine, buf: &[u8]) {
        match self.state {
            StreamConnectionState::ExpectBang => self.data_expect_bang(takion, buf),
            StreamConnectionState::ExpectStreamInfo => self.data_expect_streaminfo(takion, buf),
            _ => self.data_idle(buf),
        }
    }

    fn data_rumble(&mut self, buf: &[u8]) {
        if buf.len() < 3 {
            return;
        }
        self.events.push_back(StreamEvent::Rumble {
            unknown: buf[0],
            left: buf[1],
            right: buf[2],
        });
    }

    fn data_trigger_effects(&mut self, buf: &[u8]) {
        if buf.len() < 25 {
            return;
        }
        let mut left = [0u8; 10];
        let mut right = [0u8; 10];
        left.copy_from_slice(&buf[5..15]);
        right.copy_from_slice(&buf[15..25]);
        self.events.push_back(StreamEvent::TriggerEffects {
            type_left: buf[1],
            type_right: buf[2],
            left,
            right,
        });
    }

    fn data_pad_info(&mut self, buf: &[u8]) {
        let (haptic, trigger, motion, player, led) = match buf.len() {
            0x19 => (
                buf[20],
                buf[21],
                buf[12],
                buf[8],
                [buf[9], buf[10], buf[11]],
            ),
            0x11 => (buf[12], buf[13], buf[4], buf[0], [buf[1], buf[2], buf[3]]),
            _ => return,
        };
        let haptic_intensity_changed = self.haptic_intensity != haptic;
        self.haptic_intensity = haptic;
        let trigger_intensity_changed = self.trigger_intensity != trigger;
        self.trigger_intensity = trigger;
        let motion_reset = motion != 0;
        let player_index_changed = player != self.player_index;
        self.player_index = player;
        let led_changed = led != self.led_state;
        self.led_state = led;

        if motion_reset {
            self.events.push_back(StreamEvent::MotionReset);
        }
        if haptic_intensity_changed {
            self.events
                .push_back(StreamEvent::HapticIntensity(self.haptic_intensity));
        }
        if trigger_intensity_changed {
            self.events
                .push_back(StreamEvent::TriggerIntensity(self.trigger_intensity));
        }
        if led_changed {
            self.events.push_back(StreamEvent::LedColor(self.led_state));
        }
        if player_index_changed {
            self.events
                .push_back(StreamEvent::PlayerIndex(self.player_index));
        }
    }

    fn handle_disconnect(&mut self, msg: &TakionMessage) {
        let reason = msg
            .disconnect_payload
            .as_ref()
            .map(|d| d.reason.clone())
            .unwrap_or_default();
        if reason.len() > DISCONNECT_REASON_MAX {
            return; // nanopb's fixed buffer rejects the whole message
        }
        self.remote_disconnected = true;
        self.remote_disconnect_reason = Some(reason);
    }

    fn data_idle(&mut self, buf: &[u8]) {
        let Ok(msg) = TakionMessage::decode(buf) else {
            return;
        };
        if msg.r#type == takion_message::PayloadType::Disconnect as i32 {
            self.handle_disconnect(&msg);
        } else if msg.r#type == takion_message::PayloadType::Connectionquality as i32 {
            let q = msg.connection_quality_payload.unwrap_or_default();
            let stats = self.video_receiver.frame_processor_mut().stream_stats_mut();
            let measured_bitrate =
                stats.bitrate(u64::from(self.config.video_profile.max_fps)) as f64 / 1_000_000.0;
            stats.reset();
            self.quality = ConnectionQuality {
                target_bitrate: q.target_bitrate.unwrap_or(0),
                upstream_bitrate: q.upstream_bitrate.unwrap_or(0),
                upstream_loss: q.upstream_loss.unwrap_or(0.0),
                disable_upstream_audio: q.disable_upstream_audio.unwrap_or(false),
                rtt: q.rtt.unwrap_or(0.0),
                loss: q.loss.unwrap_or(0),
                measured_bitrate,
                packet_loss: self.congestion.packet_loss(),
            };
            self.quality_reports += 1;
            self.events
                .push_back(StreamEvent::ConnectionQuality(self.quality));
        }
    }

    fn data_expect_bang(&mut self, takion: &mut TakionMachine, buf: &[u8]) {
        let Ok(msg) = TakionMessage::decode(buf) else {
            return;
        };
        let bang = msg.bang_payload.as_ref();
        if let Some(b) = bang {
            // nanopb decodes into fixed buffers and rejects longer fields.
            if b.ecdh_pub_key
                .as_ref()
                .is_some_and(|k| k.len() > ECDH_PUB_KEY_MAX)
                || b.ecdh_sig.as_ref().is_some_and(|s| s.len() > ECDH_SIG_MAX)
            {
                return;
            }
        }
        let Some(bang) = bang.filter(|_| msg.r#type == takion_message::PayloadType::Bang as i32)
        else {
            if msg.r#type == takion_message::PayloadType::Disconnect as i32 {
                self.handle_disconnect(&msg);
            } else if msg.r#type == takion_message::PayloadType::Streaminfo as i32
                && self.streaminfo_early_buf.is_none()
            {
                self.streaminfo_early_buf = Some(buf.to_vec());
            }
            return;
        };

        let pub_key = bang.ecdh_pub_key.clone().unwrap_or_default();
        let sig = bang.ecdh_sig.clone().unwrap_or_default();
        if !bang.version_accepted
            || !bang.encrypted_key_accepted
            || pub_key.is_empty()
            || sig.is_empty()
        {
            self.state_failed = true;
            return;
        }
        // Like ecdh.c, the signature is only required to be present, not checked.
        let Ok(secret) = self.ecdh.derive_secret(&pub_key) else {
            self.state_failed = true;
            return;
        };
        self.ecdh_secret = Some(secret);
        let local = GkCrypt::new(2, &self.config.handshake_key, &secret);
        let remote = GkCrypt::new(3, &self.config.handshake_key, &secret);
        takion.set_crypt(local, remote);
        self.state_finished = true;
    }

    fn data_expect_streaminfo(&mut self, takion: &mut TakionMachine, buf: &[u8]) {
        let Ok(msg) = TakionMessage::decode(buf) else {
            return;
        };
        if let Some(info) = &msg.stream_info_payload
            && info.audio_header.len() > AUDIO_HEADER_SIZE
        {
            return; // too long for nanopb's buffer: decode fails
        }
        let Some(info) = msg
            .stream_info_payload
            .as_ref()
            .filter(|_| msg.r#type == takion_message::PayloadType::Streaminfo as i32)
        else {
            if msg.r#type == takion_message::PayloadType::Disconnect as i32 {
                self.handle_disconnect(&msg);
            }
            return;
        };

        let Ok(header_bytes) = <[u8; AUDIO_HEADER_SIZE]>::try_from(info.audio_header.as_slice())
        else {
            self.state_failed = true;
            return;
        };
        let audio_header = AudioHeader::load(&header_bytes);
        let events = &mut self.events;
        self.audio_receiver
            .stream_info(&audio_header, &mut |out| push_audio_output(events, out));

        let profiles: Vec<StreamVideoProfile> = info
            .resolution
            .iter()
            .take(VIDEO_PROFILES_MAX)
            .map(|r| StreamVideoProfile {
                width: r.width,
                height: r.height,
                header: r.video_header.clone(),
            })
            .collect();
        self.video_receiver.stream_info(profiles);

        let now_us = self.now_us;
        let _ = takion.send_message_data_us(
            1,
            9,
            &encode_simple_message(takion_message::PayloadType::Streaminfoack),
            now_us,
        );
        if takion
            .send_message_data_us(
                1,
                1,
                &encode_controller_connection(self.config.enable_dualsense),
                now_us,
            )
            .is_err()
            || takion
                .send_message_data_us(1, 1, &encode_enable_microphone(), now_us)
                .is_err()
        {
            self.state_failed = true;
            return;
        }
        self.state_finished = true;
    }

    /// `stream_connection_takion_av`.
    fn takion_av(&mut self, takion: &mut TakionMachine, mut packet: crate::takion::TakionAvPacket) {
        let _ = takion.decrypt_av_payload(packet.key_pos, &mut packet.data);
        let now_ms = self.now_ms();
        if packet.is_video {
            let mut host = VideoHost {
                takion,
                events: &mut self.events,
                now_us: self.now_us,
            };
            self.video_receiver
                .av_packet(&packet, Some(&mut self.packet_stats), now_ms, &mut host);
        } else if packet.is_haptics {
            let events = &mut self.events;
            self.haptics_receiver
                .av_packet(&packet, None, &mut |out| push_audio_output(events, out));
        } else {
            let events = &mut self.events;
            self.audio_receiver
                .av_packet(&packet, Some(&mut self.packet_stats), &mut |out| {
                    push_audio_output(events, out)
                });
        }
    }
}

fn push_audio_output(events: &mut VecDeque<StreamEvent>, out: AudioOutput) {
    events.push_back(match out {
        AudioOutput::Header(h) => StreamEvent::AudioHeader(h),
        AudioOutput::Frame(f) => StreamEvent::AudioFrame(f),
        AudioOutput::Haptics(h) => StreamEvent::HapticsFrame(h),
    });
}

struct VideoHost<'a> {
    takion: &'a mut TakionMachine,
    events: &'a mut VecDeque<StreamEvent>,
    now_us: u64,
}

impl VideoReceiverHost for VideoHost<'_> {
    fn send_corrupt_frame(&mut self, start: u16, end: u16) -> Result<(), ProtoError> {
        self.takion
            .send_message_data_us(1, 2, &encode_corrupt_frame(start, end), self.now_us)
            .map(|_| ())
    }

    fn send_idr_request(&mut self) -> Result<(), ProtoError> {
        self.takion
            .send_message_data_us(
                1,
                2,
                &encode_simple_message(takion_message::PayloadType::Idrrequest),
                self.now_us,
            )
            .map(|_| ())
    }

    fn video_config(&mut self, profile: &StreamVideoProfile) {
        self.events
            .push_back(StreamEvent::VideoConfig(profile.clone()));
    }

    fn video_frame(&mut self, frame: &[u8], info: &VideoFrameInfo) -> bool {
        self.events.push_back(StreamEvent::VideoFrame {
            data: frame.to_vec(),
            info: *info,
        });
        true
    }

    fn video_fec_failure(&mut self, frame_index: i32, idr_request_sent: bool) {
        self.events.push_back(StreamEvent::VideoFecFailure {
            frame_index,
            idr_request_sent,
        });
    }
}

impl TakionHandler for StreamInner {
    fn on_takion_event(&mut self, takion: &mut TakionMachine, event: TakionEvent) {
        match event {
            TakionEvent::Connected | TakionEvent::Disconnect => {
                if self.state == StreamConnectionState::TakionConnect {
                    // `run` sends BIG once the Takion thread waits again (`check_run_progress`).
                    self.state_finished = event == TakionEvent::Connected;
                    self.state_failed = event == TakionEvent::Disconnect;
                } else if event == TakionEvent::Disconnect && !self.should_stop {
                    self.takion_lost = true;
                }
            }
            TakionEvent::Data { data_type, payload } => match data_type {
                TakionMessageDataType::Protobuf => self.data_protobuf(takion, &payload),
                TakionMessageDataType::Rumble => self.data_rumble(&payload),
                TakionMessageDataType::PadInfo => self.data_pad_info(&payload),
                TakionMessageDataType::TriggerEffects => self.data_trigger_effects(&payload),
            },
            TakionEvent::DataAck { .. } => {}
            TakionEvent::Av(packet) => self.takion_av(takion, packet),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Codec;

    fn test_connection() -> StreamConnection {
        let config = StreamConnectionConfig {
            target: Target::Ps5_1,
            handshake_key: [7; HANDSHAKE_KEY_SIZE],
            session_id: "0123456789ABCDEF".to_owned(),
            mtu_in: 1454,
            mtu_out: 1454,
            rtt_us: 5000,
            video_profile: VideoProfile {
                width: 1920,
                height: 1080,
                max_fps: 60,
                bitrate: 15000,
                codec: Codec::H265,
            },
            adaptive_resolution: false,
            enable_dualsense: true,
            enable_idr_on_fec_failure: true,
            disable_audio_video: DisableAudioVideo::None,
            packet_loss_max: 0.2,
            psn: false,
            tag_local: 0x1234_5678,
        };
        let rpcrypt = RpCrypt::from_raw(Target::Ps5_1, [1; 16], [2; 16]);
        StreamConnection::new(config, rpcrypt, Ecdh::generate().unwrap()).unwrap()
    }

    #[test]
    fn big_split_matches_mtu() {
        // mtu 1000 -> 950 usable: first chunk 924, then 925 per continuation, rest with flag 1.
        let parts = split_big(2500, 1000, 1200);
        assert_eq!(parts[0], (0, false, 0..924));
        assert_eq!(parts[1], (0, true, 924..1849));
        assert_eq!(parts[2], (1, true, 1849..2500));
        assert_eq!(split_big(100, 1454, 1454), vec![(1, false, 0..100)]);
    }

    #[test]
    fn takion_connect_retries_reports_congestion_and_times_out() {
        let mut sc = test_connection();
        sc.start(1_000_000);
        let init = sc.poll_transmit().unwrap();
        assert_eq!((init.len(), init[13]), (33, 1));

        // Congestion reports start with the connect, every 200 ms.
        sc.on_tick(1_200_000);
        let congestion = sc.poll_transmit().unwrap();
        assert_eq!((congestion.len(), congestion[0]), (15, 5));

        // INIT is sent again every 2 s, three times in all.
        sc.on_tick(3_000_000);
        assert!(std::iter::from_fn(|| sc.poll_transmit()).any(|p| p.len() == 33));
        sc.on_tick(5_000_000);
        sc.on_tick(7_000_000);
        while sc.poll_transmit().is_some() {}
        // Like C, a failed handshake only ends the connection at the 14 s wait's end.
        assert!(sc.poll_event().is_none());
        sc.on_tick(15_000_000);
        assert_eq!(
            sc.poll_event(),
            Some(StreamEvent::Finished(StreamEndReason::TakionConnectFailed))
        );
        assert_eq!(sc.state(), StreamConnectionState::Closed);
        assert!(sc.next_deadline_us().is_none());
    }
}
