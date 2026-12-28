//! Drives the sans-IO [`SessionMachine`] over real sockets on a current-thread tokio runtime in its
//! own thread: TCP channels (session request, ctrl) get a connect task, a reader task and a writer
//! task; UDP channels (Senkusha, stream) a connected socket and a reader task. Everything that
//! happens is fed to the machine with the monotonic clock; the machine's timers run at
//! `next_deadline_us`.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::sync::Arc;
use std::sync::mpsc as std_mpsc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use oviora_proto::session_machine::{
    RpChannel, SessionConfig, SessionEvent, SessionIo, SessionMachine,
};
use oviora_proto::stream_connection::StreamEvent;
use oviora_proto::takion::DisableAudioVideo;
use oviora_proto::types::{Codec, QuitReason, VideoFpsPreset, VideoProfile, VideoResolutionPreset};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};
use tokio::sync::mpsc;
use tokio::task::JoinHandle as TaskHandle;

use crate::audio::OpusPcmDecoder;
use crate::{LanTarget, Resolution, RpError, RpEvent, RpInput, StreamProfile};

/// The machine's clock starts here (some C deadlines are relative to a non-zero monotonic time).
const CLOCK_BASE_US: u64 = 1_000_000;
/// Largest datagram the console sends (a Takion packet fits an Ethernet MTU).
const UDP_RECV_BUF: usize = 2048;
const TCP_RECV_BUF: usize = 8192;

/// A running Remote Play session. Dropping it stops the session (the thread ends on its own).
pub struct RemotePlaySession {
    input: mpsc::UnboundedSender<RpInput>,
    events: std_mpsc::Receiver<RpEvent>,
    thread: Option<JoinHandle<()>>,
}

impl RemotePlaySession {
    /// Starts a session with `target` (a registration made earlier). Events come from
    /// [`Self::events`]; the last one is always [`RpEvent::Closed`].
    pub fn connect(target: LanTarget, profile: StreamProfile) -> Result<Self, RpError> {
        let ip = resolve(&target.host)?;
        let (input_tx, input_rx) = mpsc::unbounded_channel();
        let (event_tx, event_rx) = std_mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("oviora-rp".into())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                    Ok(rt) => rt,
                    Err(_) => {
                        let _ = event_tx.send(RpEvent::Closed {
                            reason: QuitReason::SessionRequestUnknown,
                            reason_str: Some("runtime".into()),
                        });
                        return;
                    }
                };
                rt.block_on(Driver::new(target, profile, ip, event_tx).run(input_rx));
            })
            .map_err(|_| RpError::Resolve("thread".into()))?;
        Ok(Self {
            input: input_tx,
            events: event_rx,
            thread: Some(thread),
        })
    }

    /// Starts a session over PSN: `hp` has the control hole punched (create, create_offer, start,
    /// punch_hole(ctrl) done), `account_id` is the console owner's PSN account (8 bytes). The PSN
    /// registration over RUDP gives the keys; the data hole is punched after the ctrl login.
    pub fn connect_psn(hp: crate::psn::session::HolepunchSession, account_id: [u8; 8], profile: StreamProfile) -> Result<Self, RpError> {
        let ip: IpAddr = hp.ps_ip.parse().map_err(|_| RpError::Resolve(hp.ps_ip.clone()))?;
        let port = hp.ctrl_port;
        let target = LanTarget {
            host: hp.ps_ip.clone(),
            ps5: true,
            regist_key: [0; 16],
            morning: [0; 16],
            ports: crate::RpPorts::default(),
        };
        let (input_tx, input_rx) = mpsc::unbounded_channel();
        let (event_tx, event_rx) = std_mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("oviora-rp-psn".into())
            .spawn(move || {
                let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() else {
                    return;
                };
                rt.block_on(async move {
                    let mut d = Driver::new(target, profile, ip, event_tx);
                    d.psn_port = Some(port);
                    d.psn_account = account_id;
                    d.psn = crate::psn::link::PsnLink::new(hp);
                    d.run(input_rx).await;
                });
            })
            .map_err(|_| RpError::Resolve("thread".into()))?;
        Ok(Self { input: input_tx, events: event_rx, thread: Some(thread) })
    }

    /// Hands input to the session (ignored once it ended).
    pub fn send(&self, input: RpInput) {
        let _ = self.input.send(input);
    }

    /// A sender for other threads (the controller loop, the engine's IDR requests).
    pub fn sender(&self) -> RpSender {
        RpSender(self.input.clone())
    }

    /// The session's events.
    pub fn events(&self) -> &std_mpsc::Receiver<RpEvent> {
        &self.events
    }

    /// Stops the session and waits for its thread (a stop during the ctrl handshake can take the
    /// handshake's 5 s timeout, as in C).
    pub fn stop_and_join(mut self) {
        let _ = self.input.send(RpInput::Stop);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Input to a session from any thread; sending after the session ended does nothing.
#[derive(Clone)]
pub struct RpSender(mpsc::UnboundedSender<RpInput>);

impl RpSender {
    pub fn send(&self, input: RpInput) {
        let _ = self.0.send(input);
    }
}

impl Drop for RemotePlaySession {
    fn drop(&mut self) {
        let _ = self.input.send(RpInput::Stop);
    }
}

fn resolve(host: &str) -> Result<IpAddr, RpError> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(ip);
    }
    (host, 0)
        .to_socket_addrs()
        .ok()
        .and_then(|mut a| a.find(|a| a.is_ipv4()).or_else(|| (host, 0).to_socket_addrs().ok()?.next()))
        .map(|a| a.ip())
        .ok_or_else(|| RpError::Resolve(host.to_owned()))
}

fn session_config(target: &LanTarget, profile: &StreamProfile, ip: IpAddr) -> SessionConfig {
    let preset = match profile.resolution {
        Resolution::P360 => VideoResolutionPreset::P360,
        Resolution::P540 => VideoResolutionPreset::P540,
        Resolution::P720 => VideoResolutionPreset::P720,
        Resolution::P1080 => VideoResolutionPreset::P1080,
    };
    let fps = if profile.fps <= 30 { VideoFpsPreset::Fps30 } else { VideoFpsPreset::Fps60 };
    let mut video_profile = VideoProfile::from_preset(preset, fps);
    video_profile.bitrate = profile.bitrate_kbps;
    video_profile.codec = profile.codec;
    SessionConfig {
        host: ip.to_string(),
        ps5: target.ps5,
        regist_key: target.regist_key,
        morning: target.morning,
        video_profile,
        video_profile_auto_downgrade: true,
        enable_keyboard: profile.enable_keyboard,
        enable_dualsense: profile.enable_dualsense,
        packet_loss_max: profile.packet_loss_max,
        enable_idr_on_fec_failure: profile.enable_idr_on_fec_failure,
        adaptive_resolution: profile.adaptive_resolution,
        disable_audio_video: DisableAudioVideo::None,
        psn_port: None,
    }
}

/// What the socket tasks report.
enum Net {
    TcpConnected(RpChannel, mpsc::UnboundedSender<Vec<u8>>, TaskHandle<()>, TaskHandle<()>),
    TcpConnectFailed(RpChannel, bool),
    TcpData(RpChannel, Vec<u8>),
    TcpClosed(RpChannel),
    Datagram(RpChannel, Vec<u8>),
}

enum Chan {
    TcpConnecting(TaskHandle<()>),
    Tcp {
        writer: mpsc::UnboundedSender<Vec<u8>>,
        reader: TaskHandle<()>,
        writer_task: TaskHandle<()>,
    },
    Udp {
        socket: Arc<UdpSocket>,
        reader: TaskHandle<()>,
    },
}

impl Chan {
    fn abort(self) {
        match self {
            Self::TcpConnecting(t) => t.abort(),
            // The writer task ends when its sender is dropped, after sending what was queued.
            Self::Tcp { reader, writer_task, .. } => {
                reader.abort();
                drop(writer_task);
            }
            Self::Udp { reader, .. } => reader.abort(),
        }
    }
}

struct Driver {
    target: LanTarget,
    ip: IpAddr,
    codec: Codec,
    machine: SessionMachine,
    started: Instant,
    events: std_mpsc::Sender<RpEvent>,
    chans: HashMap<RpChannel, Chan>,
    net_tx: mpsc::UnboundedSender<Net>,
    net_rx: mpsc::UnboundedReceiver<Net>,
    audio: Option<OpusPcmDecoder>,
    closed_sent: bool,
    profile: StreamProfile,
    psn: Option<crate::psn::link::PsnLink>,
    psn_port: Option<u16>,
    psn_account: [u8; 8],
    punch_rx: Option<tokio::sync::oneshot::Receiver<(crate::psn::session::HolepunchSession, bool)>>,
}

impl Driver {
    fn new(target: LanTarget, profile: StreamProfile, ip: IpAddr, events: std_mpsc::Sender<RpEvent>) -> Self {
        let config = session_config(&target, &profile, ip);
        let (net_tx, net_rx) = mpsc::unbounded_channel();
        Self {
            target,
            ip,
            codec: profile.codec,
            machine: SessionMachine::with_os_random(config),
            started: Instant::now(),
            events,
            chans: HashMap::new(),
            net_tx,
            net_rx,
            audio: None,
            closed_sent: false,
            profile,
            psn: None,
            psn_port: None,
            psn_account: [0; 8],
            punch_rx: None,
        }
    }

    fn now_us(&self) -> u64 {
        CLOCK_BASE_US + self.started.elapsed().as_micros() as u64
    }

    fn instant_of(&self, us: u64) -> tokio::time::Instant {
        let at = self.started + Duration::from_micros(us.saturating_sub(CLOCK_BASE_US));
        tokio::time::Instant::from_std(at)
    }

    async fn run(mut self, mut input: mpsc::UnboundedReceiver<RpInput>) {
        if self.psn_port.is_some() {
            let Some(link) = self.psn.as_mut() else {
                self.send_event(RpEvent::Closed { reason: QuitReason::PsnRegistFailed, reason_str: Some("no control hole".into()) });
                return;
            };
            let info = link.hp.as_ref().map(|h| h.regist_info());
            let r = match info {
                Some(info) => link.psn_regist(&info, &self.psn_account).await,
                None => Err("no holepunch".into()),
            };
            match r {
                Ok((regist_key, morning)) => {
                    self.target.regist_key = regist_key;
                    self.target.morning = morning;
                    let mut config = session_config(&self.target, &self.profile, self.ip);
                    config.psn_port = self.psn_port;
                    self.machine = SessionMachine::with_os_random(config);
                }
                Err(e) => {
                    self.finish_psn().await;
                    self.send_event(RpEvent::Closed { reason: QuitReason::PsnRegistFailed, reason_str: Some(e) });
                    return;
                }
            }
        }
        let now = self.now_us();
        self.machine.start(now);
        self.pump();
        let mut input_open = true;
        while !self.closed_sent {
            let deadline = self
                .machine
                .next_deadline_us()
                .map(|us| self.instant_of(us))
                .unwrap_or_else(|| tokio::time::Instant::now() + Duration::from_secs(3600));
            let psn_deadline = self.psn.as_ref().and_then(|l| l.deadline());
            tokio::select! {
                biased;
                net = self.net_rx.recv() => {
                    if let Some(net) = net {
                        self.on_net(net);
                    }
                }
                inp = input.recv(), if input_open => {
                    match inp {
                        Some(i) => self.on_input(i),
                        None => {
                            // The handle is gone: stop.
                            input_open = false;
                            let now = self.now_us();
                            self.machine.stop(now);
                        }
                    }
                }
                () = tokio::time::sleep_until(deadline) => {
                    let now = self.now_us();
                    self.machine.on_tick(now);
                }
                d = async { match self.psn.as_mut() { Some(l) => l.rx.recv().await, None => std::future::pending().await } } => {
                    if let (Some(d), Some(l)) = (d, self.psn.as_mut()) {
                        l.on_datagram(&d);
                    }
                }
                () = async {
                    match psn_deadline {
                        Some(t) => tokio::time::sleep_until(t).await,
                        None => std::future::pending().await,
                    }
                } => {
                    if let Some(l) = self.psn.as_mut() {
                        l.on_timeout();
                    }
                }
                r = async { match self.punch_rx.as_mut() { Some(rx) => rx.await.ok(), None => std::future::pending().await } } => {
                    self.punch_rx = None;
                    let ok = match r {
                        Some((hp, ok)) => {
                            if let Some(l) = self.psn.as_mut() {
                                l.data_sock = hp.data_sock.clone();
                                l.hp = Some(hp);
                            }
                            ok
                        }
                        None => false,
                    };
                    let now = self.now_us();
                    self.machine.on_data_punched(ok, now);
                }
            }
            self.pump();
        }
        for (_, c) in self.chans.drain() {
            c.abort();
        }
        self.finish_psn().await;
    }

    /// Leaves the PSN session (`chiaki_holepunch_session_fini`).
    async fn finish_psn(&mut self) {
        if let Some(mut l) = self.psn.take()
            && let Some(mut hp) = l.hp.take()
        {
            hp.fini().await;
        }
    }

    fn on_net(&mut self, net: Net) {
        let now = self.now_us();
        match net {
            Net::TcpConnected(ch, writer, reader, writer_task) => {
                if matches!(self.chans.get(&ch), Some(Chan::TcpConnecting(_))) {
                    self.chans.insert(ch, Chan::Tcp { writer, reader, writer_task });
                    self.machine.on_connected(ch, now);
                } else {
                    reader.abort();
                }
            }
            Net::TcpConnectFailed(ch, refused) => {
                if self.chans.remove(&ch).is_some() {
                    self.machine.on_connect_failed(ch, refused, now);
                }
            }
            Net::TcpData(ch, data) => {
                if matches!(self.chans.get(&ch), Some(Chan::Tcp { .. })) {
                    self.machine.on_tcp_data(ch, &data, now);
                }
            }
            Net::TcpClosed(ch) => {
                if let Some(c) = self.chans.remove(&ch) {
                    c.abort();
                    self.machine.on_tcp_closed(ch, now);
                }
            }
            Net::Datagram(ch, data) => {
                if self.chans.contains_key(&ch) {
                    self.machine.on_udp_datagram(ch, &data, now);
                }
            }
        }
    }

    fn on_input(&mut self, input: RpInput) {
        let now = self.now_us();
        match input {
            RpInput::Controller(state) => self.machine.set_controller_state(state, now),
            RpInput::RequestIdr => self.machine.request_idr(now),
            RpInput::SetDownstreamLoss(p) => self.machine.set_downstream_loss_permille(p),
            RpInput::LoginPin(pin) => self.machine.set_login_pin(pin.as_bytes(), now),
            RpInput::GotoBed => self.machine.goto_bed(),
            RpInput::KeyboardText(t) => self.machine.keyboard_set_text(&t),
            RpInput::KeyboardAccept => self.machine.keyboard_accept(),
            RpInput::KeyboardReject => self.machine.keyboard_reject(),
            // mic: begin
            RpInput::MicConnect => self.machine.mic_connect(),
            RpInput::MicToggle(on) => self.machine.mic_toggle(on),
            RpInput::MicOpus(frame) => {
                let _ = self.machine.push_mic_audio(&frame, now);
            }
            // mic: end
            RpInput::Stop => self.machine.stop(now),
        }
    }

    /// Performs the machine's I/O and forwards its events until both queues are empty.
    fn pump(&mut self) {
        loop {
            let mut any = false;
            while let Some(io) = self.machine.poll_io() {
                any = true;
                self.do_io(io);
            }
            while let Some(ev) = self.machine.poll_event() {
                any = true;
                self.forward(ev);
            }
            if let Some(l) = self.psn.as_mut() {
                let mut out = Vec::new();
                l.events(&mut out);
                l.flush();
                let now = self.now_us();
                for e in out {
                    any = true;
                    match e {
                        crate::psn::link::LinkEvent::Connected(c) => self.machine.on_connected(c, now),
                        crate::psn::link::LinkEvent::ConnectFailed(c) => self.machine.on_connect_failed(c, false, now),
                        crate::psn::link::LinkEvent::Data(c, d) => self.machine.on_tcp_data(c, &d, now),
                        crate::psn::link::LinkEvent::Closed(c) => self.machine.on_tcp_closed(c, now),
                    }
                }
            }
            if !any {
                break;
            }
        }
    }

    fn port_of(&self, ch: RpChannel) -> u16 {
        match ch {
            RpChannel::SessionRequest(_) | RpChannel::Ctrl(_) => self.target.ports.session,
            RpChannel::Senkusha => self.target.ports.senkusha,
            RpChannel::Stream => self.target.ports.stream,
        }
    }

    fn do_io(&mut self, io: SessionIo) {
        if self.psn.is_some() {
            match &io {
                SessionIo::Open { channel: c @ (RpChannel::SessionRequest(_) | RpChannel::Ctrl(_)), .. } => {
                    self.psn.as_mut().unwrap().open(*c);
                    return;
                }
                SessionIo::Send { channel: c @ (RpChannel::SessionRequest(_) | RpChannel::Ctrl(_)), data } => {
                    let mut out = Vec::new();
                    self.psn.as_mut().unwrap().send(*c, data.clone(), &mut out);
                    let now = self.now_us();
                    for e in out {
                        if let crate::psn::link::LinkEvent::Closed(c) = e {
                            self.machine.on_tcp_closed(c, now);
                        }
                    }
                    return;
                }
                SessionIo::Close { channel: c @ (RpChannel::SessionRequest(_) | RpChannel::Ctrl(_)) } => {
                    self.psn.as_mut().unwrap().close(*c);
                    return;
                }
                SessionIo::Open { channel: c @ (RpChannel::Senkusha | RpChannel::Stream), .. } => {
                    // Both run over the punched data hole (already connected to the console)
                    if let Some(old) = self.chans.remove(c) {
                        old.abort();
                    }
                    if let Some(sock) = self.psn.as_ref().unwrap().data_sock.clone() {
                        let reader = tokio::spawn(udp_reader(*c, sock.clone(), self.net_tx.clone()));
                        self.chans.insert(*c, Chan::Udp { socket: sock, reader });
                    }
                    return;
                }
                SessionIo::PunchData => {
                    if let Some(mut hp) = self.psn.as_mut().unwrap().hp.take() {
                        let (tx, rx) = tokio::sync::oneshot::channel();
                        self.punch_rx = Some(rx);
                        tokio::spawn(async move {
                            let ok = match hp.create_offer().await {
                                Ok(()) => hp.punch_hole(crate::psn::session::PortType::Data).await.is_ok(),
                                Err(_) => false,
                            };
                            let _ = tx.send((hp, ok));
                        });
                    } else {
                        let now = self.now_us();
                        self.machine.on_data_punched(false, now);
                    }
                    return;
                }
                SessionIo::SwitchToStream => {
                    let l = self.psn.as_mut().unwrap();
                    l.switch_to_stream();
                    l.flush();
                    return;
                }
                _ => {}
            }
        }
        match io {
            SessionIo::PunchData | SessionIo::SwitchToStream => {}
            SessionIo::Open { channel, dont_fragment } => {
                if let Some(old) = self.chans.remove(&channel) {
                    old.abort();
                }
                let addr = SocketAddr::new(self.ip, self.port_of(channel));
                if channel.is_udp() {
                    // A UDP socket that cannot be opened behaves like one whose packets are lost:
                    // the machine's timeouts end the attempt.
                    if let Ok(socket) = open_udp(addr, dont_fragment) {
                        let socket = Arc::new(socket);
                        let reader = tokio::spawn(udp_reader(channel, socket.clone(), self.net_tx.clone()));
                        self.chans.insert(channel, Chan::Udp { socket, reader });
                    }
                } else {
                    let task = tokio::spawn(tcp_connect(channel, addr, self.net_tx.clone()));
                    self.chans.insert(channel, Chan::TcpConnecting(task));
                }
            }
            SessionIo::Send { channel, data } => match self.chans.get(&channel) {
                Some(Chan::Tcp { writer, .. }) => {
                    let _ = writer.send(data);
                }
                Some(Chan::Udp { socket, .. }) => {
                    // Send errors are packet loss to the protocol.
                    let _ = socket.try_send(&data);
                }
                _ => {}
            },
            SessionIo::Close { channel } => {
                if let Some(c) = self.chans.remove(&channel) {
                    c.abort();
                }
            }
        }
    }

    fn send_event(&mut self, ev: RpEvent) {
        if matches!(ev, RpEvent::Closed { .. }) {
            self.closed_sent = true;
        }
        let _ = self.events.send(ev);
    }

    fn forward(&mut self, ev: SessionEvent) {
        let out = match ev {
            SessionEvent::Stage(s) => RpEvent::Stage(s),
            SessionEvent::LoginPinRequest { pin_incorrect } => RpEvent::LoginPinRequest { pin_incorrect },
            SessionEvent::DisplayRestricted(b) => RpEvent::DisplayRestricted(b),
            SessionEvent::ConsoleEndNotice(c) => RpEvent::ConsoleEndNotice(c),
            SessionEvent::Ctrl(c) => match c {
                oviora_proto::ctrl::CtrlEvent::KeyboardOpen { text, max_length, .. } => {
                    RpEvent::KeyboardOpen { text: text.unwrap_or_default(), max_length }
                }
                oviora_proto::ctrl::CtrlEvent::KeyboardTextChange { text, .. } => RpEvent::KeyboardText(text.unwrap_or_default()),
                oviora_proto::ctrl::CtrlEvent::KeyboardRemoteClose => RpEvent::KeyboardClosed,
                _ => return,
            },
            SessionEvent::NetworkProbe { mtu_in, mtu_out, rtt_us, measured } => {
                RpEvent::NetworkProbe { mtu_in, mtu_out, rtt_us, measured }
            }
            SessionEvent::Quit { reason, reason_str } => RpEvent::Closed { reason, reason_str },
            SessionEvent::Stream(s) => match self.stream_event(s) {
                Some(e) => e,
                None => return,
            },
        };
        self.send_event(out);
    }

    fn stream_event(&mut self, ev: StreamEvent) -> Option<RpEvent> {
        Some(match ev {
            StreamEvent::Connected => RpEvent::Connected,
            StreamEvent::Rumble { left, right, .. } => RpEvent::Rumble { left, right },
            StreamEvent::TriggerEffects { type_left, type_right, left, right } => {
                RpEvent::TriggerEffects { type_left, type_right, left, right }
            }
            StreamEvent::MotionReset => RpEvent::MotionReset,
            StreamEvent::HapticIntensity(v) => RpEvent::HapticIntensity(v),
            StreamEvent::TriggerIntensity(v) => RpEvent::TriggerIntensity(v),
            StreamEvent::LedColor(c) => RpEvent::LedColor(c),
            StreamEvent::PlayerIndex(i) => RpEvent::PlayerIndex(i),
            StreamEvent::VideoConfig(p) => RpEvent::VideoConfig {
                codec: self.codec,
                width: p.width,
                height: p.height,
                data: p.header,
            },
            StreamEvent::VideoFrame { data, info } => {
                let keyframe = oviora_remoteplay::inspect_annex_b(&data, rp_codec(self.codec)).idr;
                RpEvent::VideoFrame {
                    data,
                    frame_index: info.frame_index,
                    frames_lost: info.frames_lost,
                    reference_recovered: info.reference_recovered,
                    keyframe,
                    width: info.width,
                    height: info.height,
                }
            }
            StreamEvent::VideoFecFailure { frame_index, idr_request_sent } => {
                RpEvent::VideoFecFailure { frame_index, idr_request_sent }
            }
            StreamEvent::AudioHeader(h) => {
                self.audio = OpusPcmDecoder::new(&h);
                RpEvent::AudioFormat {
                    channels: u32::from(h.channels),
                    rate: h.rate,
                }
            }
            StreamEvent::AudioFrame(frame) => match self.audio.as_mut() {
                Some(dec) => {
                    let (channels, rate) = (dec.channels(), dec.rate());
                    let pcm = dec.decode(frame.as_deref())?.to_vec();
                    RpEvent::Audio { pcm, channels, rate }
                }
                None => RpEvent::AudioPacket(frame),
            },
            StreamEvent::HapticsFrame(d) => RpEvent::Haptics(d),
            StreamEvent::ConnectionQuality(q) => RpEvent::ConnectionQuality {
                target_bitrate: q.target_bitrate,
                upstream_bitrate: q.upstream_bitrate,
                rtt: q.rtt,
                loss: q.loss,
                measured_bitrate_mbps: q.measured_bitrate,
                packet_loss: q.packet_loss,
            },
            // The machine turns the stream's end into its Quit event.
            StreamEvent::Finished(_) => return None,
        })
    }
}

fn rp_codec(c: Codec) -> oviora_remoteplay::Codec {
    match c {
        Codec::H264 => oviora_remoteplay::Codec::H264,
        Codec::H265 => oviora_remoteplay::Codec::H265,
        Codec::H265Hdr => oviora_remoteplay::Codec::H265Hdr,
    }
}

async fn tcp_connect(ch: RpChannel, addr: SocketAddr, net: mpsc::UnboundedSender<Net>) {
    match TcpStream::connect(addr).await {
        Ok(stream) => {
            let _ = stream.set_nodelay(true);
            let (mut rd, mut wr) = stream.into_split();
            let (wtx, mut wrx) = mpsc::unbounded_channel::<Vec<u8>>();
            let net_r = net.clone();
            let reader = tokio::spawn(async move {
                let mut buf = vec![0u8; TCP_RECV_BUF];
                loop {
                    match rd.read(&mut buf).await {
                        Ok(0) | Err(_) => {
                            let _ = net_r.send(Net::TcpClosed(ch));
                            return;
                        }
                        Ok(n) => {
                            if net_r.send(Net::TcpData(ch, buf[..n].to_vec())).is_err() {
                                return;
                            }
                        }
                    }
                }
            });
            let writer = tokio::spawn(async move {
                while let Some(d) = wrx.recv().await {
                    if wr.write_all(&d).await.is_err() {
                        return;
                    }
                }
                let _ = wr.shutdown().await;
            });
            let _ = net.send(Net::TcpConnected(ch, wtx, reader, writer));
        }
        Err(e) => {
            let refused = e.kind() == std::io::ErrorKind::ConnectionRefused;
            let _ = net.send(Net::TcpConnectFailed(ch, refused));
        }
    }
}

async fn udp_reader(ch: RpChannel, socket: Arc<UdpSocket>, net: mpsc::UnboundedSender<Net>) {
    let mut buf = vec![0u8; UDP_RECV_BUF];
    loop {
        match socket.recv(&mut buf).await {
            Ok(n) => {
                if net.send(Net::Datagram(ch, buf[..n].to_vec())).is_err() {
                    return;
                }
            }
            // ICMP errors of earlier sends (port unreachable) must not end the reader.
            Err(_) => tokio::time::sleep(Duration::from_millis(1)).await,
        }
    }
}

fn open_udp(addr: SocketAddr, dont_fragment: bool) -> std::io::Result<UdpSocket> {
    let bind: SocketAddr = if addr.is_ipv4() {
        "0.0.0.0:0".parse().unwrap()
    } else {
        "[::]:0".parse().unwrap()
    };
    let s = std::net::UdpSocket::bind(bind)?;
    platform::prepare_udp(&s, dont_fragment && addr.is_ipv4());
    s.connect(addr)?;
    s.set_nonblocking(true)?;
    UdpSocket::from_std(s)
}

#[cfg(windows)]
mod platform {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock::{
        IP_DONTFRAGMENT, IPPROTO_IP, SIO_UDP_CONNRESET, SOCKET, WSAIoctl, setsockopt,
    };

    /// DF flag as C sets it, and no WSAECONNRESET on reads after an ICMP port unreachable.
    pub fn prepare_udp(s: &std::net::UdpSocket, dont_fragment: bool) {
        let sock = s.as_raw_socket() as SOCKET;
        // SAFETY: `sock` is a valid socket owned by `s`; the option buffers live for the calls.
        unsafe {
            if dont_fragment {
                let v: u32 = 1;
                setsockopt(sock, IPPROTO_IP, IP_DONTFRAGMENT, (&raw const v).cast(), 4);
            }
        }
        disable_connreset(s);
    }

    /// No WSAECONNRESET on reads after an ICMP port unreachable of an earlier send.
    pub fn disable_connreset(s: &std::net::UdpSocket) {
        let sock = s.as_raw_socket() as SOCKET;
        let off: u32 = 0;
        let mut ret: u32 = 0;
        // SAFETY: `sock` is a valid socket owned by `s`; the buffers live for the call.
        unsafe {
            WSAIoctl(
                sock,
                SIO_UDP_CONNRESET,
                (&raw const off).cast(),
                4,
                std::ptr::null_mut(),
                0,
                &mut ret,
                std::ptr::null_mut(),
                None,
            );
        }
    }
}

#[cfg(windows)]
pub(crate) fn disable_udp_connreset(s: &std::net::UdpSocket) {
    platform::disable_connreset(s);
}

#[cfg(unix)]
mod platform {
    use std::os::fd::AsRawFd;

    pub fn prepare_udp(s: &std::net::UdpSocket, dont_fragment: bool) {
        if !dont_fragment {
            return;
        }
        let fd = s.as_raw_fd();
        // SAFETY: `fd` is a valid socket owned by `s`; the option value lives for the call.
        unsafe {
            #[cfg(any(target_os = "linux", target_os = "android"))]
            {
                let v: libc::c_int = libc::IP_PMTUDISC_DO;
                libc::setsockopt(fd, libc::IPPROTO_IP, libc::IP_MTU_DISCOVER, (&raw const v).cast(), 4);
            }
            #[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
            {
                let v: libc::c_int = 1;
                libc::setsockopt(fd, libc::IPPROTO_IP, libc::IP_DONTFRAG, (&raw const v).cast(), 4);
            }
        }
    }
}
