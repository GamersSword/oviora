//! Sans-IO PSN "SCE RUDP" transport (`remote/rudp.c`, `remote/rudpsendbuffer.c`) and the RUDP
//! receive branch of the ctrl loop (`ctrl.c` `ctrl_thread_func`).
//!
//! Over the internet (PSN, after hole punching) the console's ctrl channel runs over this UDP based
//! protocol instead of TCP. [`Rudp`] is bit-exact with the C code, including its timing:
//! - packet codec: [`parse_message`] (the frame chain of one datagram) and the `build_*` functions;
//! - local counter / header (`chiaki_rudp_reset_counter_header`);
//! - request / response with tries (`chiaki_rudp_send_recv`, used for INIT, COOKIE, the ctrl HTTP
//!   request in a SESSION message and regist's ACK -> FINISH), see [`RudpRequest`];
//! - the resend buffer for ctrl messages (16 slots, resend after > 400 ms checked on a 200 ms grid,
//!   given up after 25 resends), modelled with the timing of its C thread;
//! - the ctrl receive loop: acks, acked counters, ctrl bytes extraction, FINISH, receive errors
//!   (50 ms pause, given up after 10 s).
//!
//! No socket, no thread: feed datagrams with [`Rudp::handle_datagram`], call
//! [`Rudp::handle_timeout`] when [`Rudp::poll_timeout`] is due, send what
//! [`Rudp::poll_transmit`] returns, act on [`Rudp::poll_event`]. Times are monotonic microseconds.

use std::collections::VecDeque;
use std::fmt;

use crate::types::seq_num_16_lt;

/// Constant after the size field of every frame.
pub const RUDP_CONSTANT: u32 = 0x244F_244F;
/// Resend buffer slots (`RUDP_SEND_BUFFER_SIZE`).
pub const RUDP_SEND_BUFFER_SIZE: usize = 16;
/// One receive wait of a request (`RUDP_EXPECT_TIMEOUT_MS`).
pub const RUDP_EXPECT_TIMEOUT_MS: u64 = 1000;
/// How long one try of a request waits for its answer before sending again (`RUDP_TRY_WAIT_MS`).
pub const RUDP_TRY_WAIT_MS: u64 = 3000;
/// A buffered packet is resent when unacked for more than this (`RUDP_DATA_RESEND_TIMEOUT_MS`).
pub const RUDP_DATA_RESEND_TIMEOUT_MS: u64 = 400;
/// Wake-up period of the resend check (`RUDP_DATA_RESEND_WAKEUP_TIMEOUT_MS`).
pub const RUDP_DATA_RESEND_WAKEUP_TIMEOUT_MS: u64 = RUDP_DATA_RESEND_TIMEOUT_MS / 2;
/// Resends before a packet is given up (`RUDP_DATA_RESEND_TRIES_MAX`).
pub const RUDP_DATA_RESEND_TRIES_MAX: u64 = 25;
/// Receive buffer of a request (`chiaki_rudp_select_recv(rudp, 1500, ...)`).
pub const RUDP_REQUEST_RECV_SIZE: usize = 1500;
/// Receive buffer of the ctrl loop (`sizeof(ctrl->rudp_recv_buf)`; ctrl's partial buffer is always
/// empty when it reads, see [`Rudp::handle_datagram`]).
pub const RUDP_CTRL_RECV_SIZE: usize = 4096 + 8;
/// Ctrl loop: receive errors for this long end ctrl (`CTRL_RUDP_ERROR_LIMIT_MS`).
pub const RUDP_CTRL_ERROR_LIMIT_MS: u64 = 10_000;
/// Ctrl loop: pause after a repeated receive error (`CTRL_RUDP_ERROR_RETRY_MS`).
pub const RUDP_CTRL_ERROR_RETRY_MS: u64 = 50;
/// Datagrams kept while nobody reads (the socket's receive buffer); older ones are dropped beyond it.
pub const RUDP_RX_QUEUE_MAX: usize = 1024;

/// Packet types (`RudpPacketType`, the big-endian u16 at offset 6; its high byte is the subtype).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u16)]
pub enum RudpPacketType {
    InitRequest = 0x8030,
    InitResponse = 0xD000,
    CookieRequest = 0x9030,
    CookieResponse = 0xA030,
    SessionMessage = 0x2030,
    StreamConnectionSwitchAck = 0x242E,
    Ack = 0x2430,
    CtrlMessage = 0x0230,
    Unknown = 0x022F,
    Offset8 = 0x1230,
    Offset10 = 0x2630,
    Finish = 0xC000,
}

impl RudpPacketType {
    pub const fn from_u16(v: u16) -> Option<Self> {
        Some(match v {
            0x8030 => Self::InitRequest,
            0xD000 => Self::InitResponse,
            0x9030 => Self::CookieRequest,
            0xA030 => Self::CookieResponse,
            0x2030 => Self::SessionMessage,
            0x242E => Self::StreamConnectionSwitchAck,
            0x2430 => Self::Ack,
            0x0230 => Self::CtrlMessage,
            0x022F => Self::Unknown,
            0x1230 => Self::Offset8,
            0x2630 => Self::Offset10,
            0xC000 => Self::Finish,
            _ => return None,
        })
    }
}

/// Errors with the C error code they stand for ([`RudpError::chiaki_code`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RudpError {
    /// `CHIAKI_ERR_OVERFLOW`: resend buffer full (the packet was still sent).
    Overflow,
    /// `CHIAKI_ERR_NETWORK`: a datagram of 8 bytes or less while a request waited.
    Network,
    /// `CHIAKI_ERR_DISCONNECTED`: closed endpoint, or an empty PSN HTTP answer.
    Disconnected,
    /// `CHIAKI_ERR_INVALID_DATA`: payload too large for the 12 bit size field, duplicate counter.
    InvalidData,
    /// `CHIAKI_ERR_BUF_TOO_SMALL`.
    BufTooSmall,
    /// `CHIAKI_ERR_INVALID_RESPONSE`: no right answer after all tries / malformed answer.
    InvalidResponse,
    /// A request is already running.
    Busy,
}

impl RudpError {
    /// The `ChiakiErrorCode` value.
    pub const fn chiaki_code(self) -> i32 {
        match self {
            Self::Overflow => 5,
            Self::Network => 6,
            Self::Disconnected => 10,
            Self::InvalidData => 11,
            Self::BufTooSmall => 12,
            Self::InvalidResponse => 16,
            Self::Busy => 1,
        }
    }
}

impl fmt::Display for RudpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "rudp error {self:?}")
    }
}

impl std::error::Error for RudpError {}

// ---------------------------------------------------------------- codec

/// One frame of a datagram (`RudpMessage` without its `subMessage` link).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RudpFrame {
    /// Raw size field (with its high nibble, usually `0xC`).
    pub size: u16,
    /// Raw packet type (see [`RudpPacketType::from_u16`]).
    pub packet_type: u16,
    /// High byte of the type.
    pub subtype: u8,
    /// Data after the 8 byte header (length from the size field, clamped to the datagram).
    pub data: Vec<u8>,
    /// First data u16 + 1 (wrapping), 0 when the data has less than 2 bytes.
    pub remote_counter: u16,
}

/// Parses a datagram into its frame chain (`chiaki_rudp_message_parse`). The datagram must hold at
/// least the 8 byte header.
pub fn parse_message(buf: &[u8]) -> Option<Vec<RudpFrame>> {
    if buf.len() < 8 {
        return None;
    }
    let mut frames = Vec::new();
    let mut rest = buf;
    loop {
        let size = u16::from_be_bytes([rest[0], rest[1]]);
        let packet_type = u16::from_be_bytes([rest[6], rest[7]]);
        let length = usize::from(size & 0x0FFF);
        let remaining = rest.len() - 8;
        let data_size = if length > 8 { (length - 8).min(remaining) } else { 0 };
        let data = rest[8..8 + data_size].to_vec();
        let remote_counter = if data_size >= 2 {
            u16::from_be_bytes([data[0], data[1]]).wrapping_add(1)
        } else {
            0
        };
        frames.push(RudpFrame { size, packet_type, subtype: rest[6], data, remote_counter });
        let left = remaining - data_size;
        if left < 8 {
            return Some(frames);
        }
        rest = &rest[8 + data_size..];
    }
}

fn push_frame(out: &mut Vec<u8>, size: u16, packet_type: u16, data: &[u8]) {
    out.extend_from_slice(&size.to_be_bytes());
    out.extend_from_slice(&RUDP_CONSTANT.to_be_bytes());
    out.extend_from_slice(&packet_type.to_be_bytes());
    out.extend_from_slice(data);
}

const fn size_field(len: usize) -> u16 {
    (0xC000 | len) as u16
}

const AFTER_COUNTER: [u8; 6] = [0x0B, 0x01, 0x01, 0x00, 0x01, 0x00];
const AFTER_HEADER: [u8; 2] = [0x05, 0x82];

fn handshake_data(counter: u16, header: u32, extra: &[u8]) -> Vec<u8> {
    let mut d = Vec::with_capacity(14 + extra.len());
    d.extend_from_slice(&counter.to_be_bytes());
    d.extend_from_slice(&AFTER_COUNTER);
    d.extend_from_slice(&header.to_be_bytes());
    d.extend_from_slice(&AFTER_HEADER);
    d.extend_from_slice(extra);
    d
}

/// INIT request (`chiaki_rudp_send_init_message`) with the given counter.
pub fn build_init_message(counter: u16, header: u32) -> Vec<u8> {
    let data = handshake_data(counter, header, &[]);
    let mut out = Vec::with_capacity(22);
    push_frame(&mut out, size_field(8 + data.len()), RudpPacketType::InitRequest as u16, &data);
    out
}

/// COOKIE request carrying the INIT answer's data after its first 8 bytes.
pub fn build_cookie_message(counter: u16, header: u32, response: &[u8]) -> Result<Vec<u8>, RudpError> {
    if response.len() > 0x0FFF - 22 {
        return Err(RudpError::InvalidData);
    }
    let data = handshake_data(counter, header, response);
    let mut out = Vec::with_capacity(8 + data.len());
    push_frame(&mut out, size_field(8 + data.len()), RudpPacketType::CookieRequest as u16, &data);
    Ok(out)
}

/// SESSION message (a SESSION frame followed by a CTRL frame holding `payload`).
pub fn build_session_message(counter: u16, remote_counter: u16, payload: &[u8]) -> Result<Vec<u8>, RudpError> {
    if payload.len() > 0x0FFF - 10 {
        return Err(RudpError::InvalidData);
    }
    let mut out = Vec::with_capacity(20 + payload.len());
    let mut d = [0u8; 4];
    d[..2].copy_from_slice(&counter.to_be_bytes());
    d[2..].copy_from_slice(&remote_counter.to_be_bytes());
    push_frame(&mut out, size_field(12), RudpPacketType::SessionMessage as u16, &d);
    let mut sub = Vec::with_capacity(2 + payload.len());
    sub.extend_from_slice(&counter.to_be_bytes());
    sub.extend_from_slice(payload);
    push_frame(&mut out, size_field(8 + sub.len()), RudpPacketType::CtrlMessage as u16, &sub);
    Ok(out)
}

/// ACK (`chiaki_rudp_send_ack_message`): the counter is not advanced by it.
pub fn build_ack_message(counter: u16, remote_counter: u16) -> Vec<u8> {
    let mut d = [0u8; 6];
    d[..2].copy_from_slice(&counter.to_be_bytes());
    d[2..4].copy_from_slice(&remote_counter.to_be_bytes());
    d[4..].copy_from_slice(&[0x00, 0x92]);
    let mut out = Vec::with_capacity(14);
    push_frame(&mut out, size_field(14), RudpPacketType::Ack as u16, &d);
    out
}

/// CTRL message carrying one ctrl frame (`chiaki_rudp_send_ctrl_message`).
pub fn build_ctrl_message(counter: u16, ctrl: &[u8]) -> Result<Vec<u8>, RudpError> {
    if ctrl.len() > 0x0FFF - 10 {
        return Err(RudpError::InvalidData);
    }
    let mut d = Vec::with_capacity(2 + ctrl.len());
    d.extend_from_slice(&counter.to_be_bytes());
    d.extend_from_slice(ctrl);
    let mut out = Vec::with_capacity(8 + d.len());
    push_frame(&mut out, size_field(8 + d.len()), RudpPacketType::CtrlMessage as u16, &d);
    Ok(out)
}

/// Switch to the stream connection (`chiaki_rudp_send_switch_to_stream_connection_message`);
/// `random` = `chiaki_random_bytes_crypt` output.
pub fn build_switch_to_stream_message(counter: u16, random: &[u8; 16]) -> Vec<u8> {
    let mut d = Vec::with_capacity(26);
    d.extend_from_slice(&counter.to_be_bytes());
    d.extend_from_slice(&[0x00, 0x00, 0x00, 0x10, 0x00, 0x0D, 0x00, 0x00]);
    d.extend_from_slice(random);
    let mut out = Vec::with_capacity(34);
    push_frame(&mut out, size_field(34), RudpPacketType::CtrlMessage as u16, &d);
    out
}

/// Counter from the first `chiaki_random_32` value of `chiaki_rudp_reset_counter_header`.
pub const fn counter_from_random(r: u32) -> u16 {
    (r % 0x5E00 + 0x1FF) as u16
}

/// Header from the second random value.
pub const fn header_from_random(r: u32) -> u32 {
    r.wrapping_add(0x8000)
}

/// The cookie the COOKIE request carries: the INIT answer's data after 8 bytes (`ctrl_connect`).
pub fn init_response_cookie(frame: &RudpFrame) -> Result<Vec<u8>, RudpError> {
    if frame.data.len() < 8 {
        return Err(RudpError::InvalidResponse);
    }
    Ok(frame.data[8..].to_vec())
}

/// HTTP answer received over RUDP (`chiaki_send_recv_http_header_psn`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PsnHttpResponse {
    /// All received bytes (header and what follows it).
    pub received: Vec<u8>,
    /// Header length up to and including `\r\n\r\n`.
    pub header_size: usize,
    /// Remote counter to ack the answer with.
    pub remote_counter: u16,
}

/// Extracts the HTTP answer from the CTRL frame a SESSION request got (`buf_size` = the C buffer,
/// 512 for ctrl).
pub fn psn_http_response(frame: &RudpFrame, buf_size: usize) -> Result<PsnHttpResponse, RudpError> {
    let received = frame.data.get(2..).unwrap_or(&[]);
    if received.len() > buf_size {
        return Err(RudpError::BufTooSmall);
    }
    if received.is_empty() {
        return Err(RudpError::Disconnected);
    }
    const TR: [u8; 4] = [1, 1, 3, 1];
    const TN: [u8; 4] = [0, 2, 0, 4];
    let mut state = 0u8;
    let mut header_size = None;
    for (i, &b) in received.iter().enumerate() {
        state = match b {
            b'\r' => TR[usize::from(state)],
            b'\n' => TN[usize::from(state)],
            _ => 0,
        };
        if state == 4 {
            header_size = Some(i + 1);
            break;
        }
    }
    let header_size = header_size.ok_or(RudpError::InvalidResponse)?;
    Ok(PsnHttpResponse { received: received.to_vec(), header_size, remote_counter: frame.remote_counter })
}

// ---------------------------------------------------------------- send buffer

/// A ctrl message waiting for its ack.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RudpSendBufferPacket {
    pub seq_num: u16,
    pub tries: u64,
    pub last_send_ms: u64,
    pub buf: Vec<u8>,
}

/// Resend buffer (`ChiakiRudpSendBuffer`) with the timing of its thread: idle while empty, woken by
/// the first push, then a check every 200 ms until it is empty at a check.
#[derive(Debug, Clone)]
pub struct RudpSendBuffer {
    packets: Vec<RudpSendBufferPacket>,
    capacity: usize,
    wake_us: Option<u64>,
}

impl RudpSendBuffer {
    pub fn new(capacity: usize) -> Self {
        Self { packets: Vec::new(), capacity, wake_us: None }
    }

    pub fn packets(&self) -> &[RudpSendBufferPacket] {
        &self.packets
    }

    /// Next check of the resend thread.
    pub const fn next_wake_us(&self) -> Option<u64> {
        self.wake_us
    }

    /// `chiaki_rudp_send_buffer_push`.
    pub fn push(&mut self, seq_num: u16, buf: Vec<u8>, now_us: u64) -> Result<(), RudpError> {
        if self.packets.len() >= self.capacity {
            return Err(RudpError::Overflow);
        }
        if self.packets.iter().any(|p| p.seq_num == seq_num) {
            return Err(RudpError::InvalidData);
        }
        self.packets.push(RudpSendBufferPacket { seq_num, tries: 0, last_send_ms: now_us / 1000, buf });
        if self.packets.len() == 1 && self.wake_us.is_none() {
            self.wake_us = Some(now_us);
        }
        Ok(())
    }

    /// `chiaki_rudp_send_buffer_ack`: drops `seq_num` and every older packet; returns the dropped ones.
    pub fn ack(&mut self, seq_num: u16) -> Vec<u16> {
        let mut acked = Vec::new();
        self.packets.retain(|p| {
            let hit = p.seq_num == seq_num || seq_num_16_lt(p.seq_num, seq_num);
            if hit {
                acked.push(p.seq_num);
            }
            !hit
        });
        acked
    }

    /// Runs the thread's check if due: pushes resends to `out`, returns given up seq nums.
    fn on_wake(&mut self, now_us: u64, out: &mut VecDeque<Vec<u8>>) -> Vec<u16> {
        let mut gave_up = Vec::new();
        match self.wake_us {
            Some(w) if w <= now_us => {}
            _ => return gave_up,
        }
        let now_ms = now_us / 1000;
        let mut i = 0;
        while i < self.packets.len() {
            let p = &mut self.packets[i];
            if now_ms.wrapping_sub(p.last_send_ms) > RUDP_DATA_RESEND_TIMEOUT_MS {
                if p.tries >= RUDP_DATA_RESEND_TRIES_MAX {
                    let seq = p.seq_num;
                    gave_up.push(seq);
                    self.ack(seq);
                    // C: `if(i > 0) i -= 1; continue;` and the loop's i++
                    if i == 0 {
                        i = 1;
                    }
                    continue;
                }
                p.last_send_ms = now_ms;
                out.push_back(p.buf.clone());
                p.tries += 1;
            }
            i += 1;
        }
        self.wake_us = if self.packets.is_empty() {
            None
        } else {
            Some(now_us + RUDP_DATA_RESEND_WAKEUP_TIMEOUT_MS * 1000)
        };
        gave_up
    }
}

// ---------------------------------------------------------------- requests

/// What a request sends (each try).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RudpSend {
    Init,
    Cookie(Vec<u8>),
    Session { remote_counter: u16, payload: Vec<u8> },
    Ack { remote_counter: u16 },
}

/// What a request waits for (matched on the subtype along the frame chain).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RudpExpect {
    /// Subtype 0xD0.
    InitResponse,
    /// Subtype 0xA0.
    CookieResponse,
    /// Subtype low nibble 2 or 6.
    CtrlMessage,
    /// Subtype 0xC0.
    Finish,
}

impl RudpExpect {
    const fn matches(self, subtype: u8) -> bool {
        match self {
            Self::InitResponse => subtype == 0xD0,
            Self::CookieResponse => subtype == 0xA0,
            Self::CtrlMessage => subtype & 0x0F == 0x2 || subtype & 0x0F == 0x6,
            Self::Finish => subtype == 0xC0,
        }
    }
}

/// `chiaki_rudp_send_recv` arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RudpRequest {
    pub send: RudpSend,
    pub expect: RudpExpect,
    pub min_data_size: usize,
    pub tries: usize,
}

impl RudpRequest {
    /// INIT -> INIT RESPONSE (min 8 bytes, 3 tries), as ctrl and regist use it.
    pub const fn init() -> Self {
        Self { send: RudpSend::Init, expect: RudpExpect::InitResponse, min_data_size: 8, tries: 3 }
    }
    /// COOKIE -> COOKIE RESPONSE (min 2, 3 tries).
    pub fn cookie(cookie: Vec<u8>) -> Self {
        Self { send: RudpSend::Cookie(cookie), expect: RudpExpect::CookieResponse, min_data_size: 2, tries: 3 }
    }
    /// SESSION (HTTP request) -> CTRL (min 2, 3 tries), `chiaki_send_recv_http_header_psn`.
    pub fn session(remote_counter: u16, payload: Vec<u8>) -> Self {
        Self {
            send: RudpSend::Session { remote_counter, payload },
            expect: RudpExpect::CtrlMessage,
            min_data_size: 2,
            tries: 3,
        }
    }
    /// ACK -> FINISH (min 0, 3 tries), end of regist.
    pub const fn finish(remote_counter: u16) -> Self {
        Self { send: RudpSend::Ack { remote_counter }, expect: RudpExpect::Finish, min_data_size: 0, tries: 3 }
    }
}

#[derive(Debug, Clone)]
struct RequestState {
    req: RudpRequest,
    i: usize,
    resend: bool,
    sent_at_ms: u64,
    unexpected: usize,
    deadline_us: u64,
}

#[derive(Debug, Clone)]
enum Reader {
    /// Nobody reads: datagrams wait in the socket queue.
    Idle,
    Request(Box<RequestState>),
    Ctrl { error_since_ms: u64, paused_until_us: Option<u64> },
    /// Ctrl gave up on receive errors.
    Stopped,
}

/// Something for the owner of the endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RudpEvent {
    /// The request finished: the matching frame, or the error.
    RequestDone(Result<RudpFrame, RudpError>),
    /// One whole ctrl frame (`[size][type][0][payload]`, still encrypted): feed to
    /// [`crate::ctrl::CtrlMachine::feed_bytes`].
    CtrlData(Vec<u8>),
    /// A FINISH frame arrived in the ctrl loop (C: `ctrl_failed(CTRL_UNKNOWN)`, reading goes on).
    Finish,
    /// Receive errors for 10 s: the ctrl loop ended (C: `ctrl_failed(CTRL_UNKNOWN)`).
    CtrlRecvFailed,
    /// A ctrl message was resent 25 times without an ack and dropped (with every older one).
    ResendGaveUp { seq_num: u16 },
}

/// Sans-IO RUDP endpoint.
#[derive(Debug, Clone)]
pub struct Rudp {
    counter: u16,
    header: u32,
    send_buffer: RudpSendBuffer,
    rx_queue: VecDeque<Vec<u8>>,
    reader: Reader,
    transmits: VecDeque<Vec<u8>>,
    events: VecDeque<RudpEvent>,
    closed: bool,
}

impl Rudp {
    /// `chiaki_rudp_init`; `rand_counter`, `rand_header` = two `chiaki_random_32` values.
    pub fn new(rand_counter: u32, rand_header: u32) -> Self {
        Self {
            counter: counter_from_random(rand_counter),
            header: header_from_random(rand_header),
            send_buffer: RudpSendBuffer::new(RUDP_SEND_BUFFER_SIZE),
            rx_queue: VecDeque::new(),
            reader: Reader::Idle,
            transmits: VecDeque::new(),
            events: VecDeque::new(),
            closed: false,
        }
    }

    /// `chiaki_rudp_reset_counter_header`.
    pub fn reset_counter_header(&mut self, rand_counter: u32, rand_header: u32) {
        self.counter = counter_from_random(rand_counter);
        self.header = header_from_random(rand_header);
    }

    /// `chiaki_rudp_get_local_counter`.
    pub const fn local_counter(&self) -> u16 {
        self.counter
    }

    pub const fn header(&self) -> u32 {
        self.header
    }

    pub const fn send_buffer(&self) -> &RudpSendBuffer {
        &self.send_buffer
    }

    /// True while a request waits for its answer.
    pub const fn request_pending(&self) -> bool {
        matches!(self.reader, Reader::Request(_))
    }

    fn next_counter(&mut self) -> u16 {
        let c = self.counter;
        self.counter = c.wrapping_add(1);
        c
    }

    fn transmit(&mut self, d: Vec<u8>) {
        if !self.closed {
            self.transmits.push_back(d);
        }
    }

    /// Sends an ACK for `remote_counter` (`chiaki_rudp_send_ack_message`).
    pub fn send_ack(&mut self, remote_counter: u16) {
        let d = build_ack_message(self.counter, remote_counter);
        self.transmit(d);
    }

    /// Sends a ctrl frame and keeps it for resending (`chiaki_rudp_send_ctrl_message`). On
    /// [`RudpError::Overflow`] the datagram was still sent (as in C). After the ctrl loop gave up
    /// ([`RudpEvent::CtrlRecvFailed`]) nothing is sent and [`RudpError::Disconnected`] is returned:
    /// in C ctrl messages are sent by the ctrl thread, which has ended then.
    pub fn send_ctrl_message(&mut self, ctrl: &[u8], now_us: u64) -> Result<(), RudpError> {
        if self.closed || matches!(self.reader, Reader::Stopped) {
            return Err(RudpError::Disconnected);
        }
        if ctrl.len() > 0x0FFF - 10 {
            return Err(RudpError::InvalidData);
        }
        let counter = self.next_counter();
        let d = build_ctrl_message(counter, ctrl)?;
        let r = self.send_buffered(d, now_us);
        self.wake_ctrl_pause(now_us);
        r
    }

    /// Sends the switch to the stream connection (`random` = 16 random bytes) and keeps it for resending.
    pub fn send_switch_to_stream_connection(&mut self, random: &[u8; 16], now_us: u64) -> Result<(), RudpError> {
        if self.closed {
            return Err(RudpError::Disconnected);
        }
        let counter = self.next_counter();
        let d = build_switch_to_stream_message(counter, random);
        self.send_buffered(d, now_us)
    }

    fn send_buffered(&mut self, d: Vec<u8>, now_us: u64) -> Result<(), RudpError> {
        self.transmit(d.clone());
        self.send_buffer.push(self.counter, d, now_us)
    }

    /// Acks our buffered packets up to `counter` (`chiaki_rudp_ack_packet`).
    pub fn ack_packet(&mut self, counter: u16) {
        self.send_buffer.ack(counter);
    }

    /// Starts a request (`chiaki_rudp_send_recv`); its result comes as [`RudpEvent::RequestDone`].
    /// Datagrams that arrived while nobody read are taken first, as the C select would.
    pub fn start_request(&mut self, req: RudpRequest, now_us: u64) -> Result<(), RudpError> {
        if self.closed {
            return Err(RudpError::Disconnected);
        }
        if !matches!(self.reader, Reader::Idle) {
            return Err(RudpError::Busy);
        }
        self.reader = Reader::Request(Box::new(RequestState {
            req,
            i: 0,
            resend: true,
            sent_at_ms: 0,
            unexpected: 0,
            deadline_us: 0,
        }));
        self.request_iterate(now_us);
        Ok(())
    }

    /// Starts the ctrl receive loop (after the ctrl HTTP answer was acked).
    pub fn start_ctrl(&mut self, now_us: u64) {
        if self.closed || !matches!(self.reader, Reader::Idle) {
            return;
        }
        self.reader = Reader::Ctrl { error_since_ms: 0, paused_until_us: None };
        self.drain_ctrl(now_us);
    }

    /// Ends the ctrl loop (datagrams queue again).
    pub fn stop_ctrl(&mut self) {
        if matches!(self.reader, Reader::Ctrl { .. } | Reader::Stopped) {
            self.reader = Reader::Idle;
        }
    }

    /// `chiaki_rudp_fini`: nothing is sent or read any more.
    pub fn close(&mut self) {
        self.closed = true;
        self.reader = Reader::Stopped;
        self.rx_queue.clear();
        self.send_buffer.wake_us = None;
    }

    /// A datagram from the console.
    pub fn handle_datagram(&mut self, datagram: &[u8], now_us: u64) {
        if self.closed {
            return;
        }
        if self.rx_queue.len() >= RUDP_RX_QUEUE_MAX {
            self.rx_queue.pop_front();
        }
        self.rx_queue.push_back(datagram.to_vec());
        match self.reader {
            Reader::Request(_) => self.request_iterate_rx(now_us),
            Reader::Ctrl { .. } => self.drain_ctrl(now_us),
            _ => {}
        }
    }

    /// Earliest time [`Self::handle_timeout`] has work.
    pub fn poll_timeout(&self) -> Option<u64> {
        if self.closed {
            return None;
        }
        let r = match &self.reader {
            Reader::Request(s) => Some(s.deadline_us),
            Reader::Ctrl { paused_until_us, .. } => *paused_until_us,
            _ => None,
        };
        match (r, self.send_buffer.wake_us) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// Runs what is due at `now_us`.
    pub fn handle_timeout(&mut self, now_us: u64) {
        if self.closed {
            return;
        }
        if let Reader::Request(s) = &mut self.reader
            && s.deadline_us <= now_us
        {
            if (now_us / 1000).wrapping_sub(s.sent_at_ms) < RUDP_TRY_WAIT_MS {
                s.resend = false;
            } else {
                s.resend = true;
                s.i += 1;
            }
            self.request_iterate(now_us);
        }
        let gave_up = self.send_buffer.on_wake(now_us, &mut self.transmits);
        for seq_num in gave_up {
            self.events.push_back(RudpEvent::ResendGaveUp { seq_num });
        }
        if let Reader::Ctrl { paused_until_us: Some(t), .. } = self.reader
            && t <= now_us
        {
            self.wake_ctrl_pause(now_us);
        }
    }

    pub fn poll_transmit(&mut self) -> Option<Vec<u8>> {
        self.transmits.pop_front()
    }

    pub fn poll_event(&mut self) -> Option<RudpEvent> {
        self.events.pop_front()
    }

    // ---- request loop

    /// Top of the `for` loop of `chiaki_rudp_send_recv`, then its select.
    fn request_iterate(&mut self, now_us: u64) {
        let Reader::Request(s) = &mut self.reader else { return };
        if s.i >= s.req.tries {
            self.finish_request(Err(RudpError::InvalidResponse));
            return;
        }
        if s.resend {
            s.sent_at_ms = now_us / 1000;
            let send = s.req.send.clone();
            let d = match send {
                RudpSend::Init => {
                    let c = self.next_counter();
                    build_init_message(c, self.header)
                }
                RudpSend::Cookie(cookie) => {
                    let c = self.next_counter();
                    match build_cookie_message(c, self.header, &cookie) {
                        Ok(d) => d,
                        Err(_) => {
                            // C: the send fails before taking a counter and is ignored
                            self.counter = c;
                            Vec::new()
                        }
                    }
                }
                RudpSend::Session { remote_counter, payload } => {
                    if payload.len() > 0x0FFF - 10 {
                        Vec::new()
                    } else {
                        let c = self.next_counter();
                        build_session_message(c, remote_counter, &payload).unwrap_or_default()
                    }
                }
                RudpSend::Ack { remote_counter } => build_ack_message(self.counter, remote_counter),
            };
            if !d.is_empty() {
                self.transmit(d);
            }
        }
        if let Reader::Request(s) = &mut self.reader {
            s.deadline_us = now_us + RUDP_EXPECT_TIMEOUT_MS * 1000;
        }
        self.request_iterate_rx(now_us);
    }

    /// The select found a datagram.
    fn request_iterate_rx(&mut self, now_us: u64) {
        let Some(d) = self.rx_queue.pop_front() else { return };
        if d.len() <= 8 {
            self.finish_request(Err(RudpError::Network));
            return;
        }
        let d = &d[..d.len().min(RUDP_REQUEST_RECV_SIZE)];
        let frames = parse_message(d).unwrap_or_default();
        let Reader::Request(s) = &mut self.reader else { return };
        match frames.into_iter().find(|f| s.req.expect.matches(f.subtype)) {
            None => {
                if s.unexpected < 8 {
                    s.resend = false;
                } else {
                    s.resend = true;
                    s.i += 1;
                }
                s.unexpected += 1;
            }
            Some(f) => {
                s.resend = true;
                if f.data.len() >= s.req.min_data_size {
                    self.finish_request(Ok(f));
                    return;
                }
                s.i += 1;
            }
        }
        self.request_iterate(now_us);
    }

    fn finish_request(&mut self, r: Result<RudpFrame, RudpError>) {
        self.reader = Reader::Idle;
        self.events.push_back(RudpEvent::RequestDone(r));
    }

    // ---- ctrl loop

    fn wake_ctrl_pause(&mut self, now_us: u64) {
        if let Reader::Ctrl { paused_until_us, .. } = &mut self.reader
            && paused_until_us.is_some()
        {
            *paused_until_us = None;
            self.drain_ctrl(now_us);
        }
    }

    fn drain_ctrl(&mut self, now_us: u64) {
        loop {
            let Reader::Ctrl { paused_until_us: None, .. } = self.reader else { return };
            let Some(d) = self.rx_queue.pop_front() else { return };
            self.ctrl_datagram(&d, now_us);
        }
    }

    /// One pass of the RUDP branch of `ctrl_thread_func`.
    fn ctrl_datagram(&mut self, d: &[u8], now_us: u64) {
        let Reader::Ctrl { error_since_ms, paused_until_us } = &mut self.reader else { return };
        if d.len() <= 8 {
            let now_ms = now_us / 1000;
            if *error_since_ms == 0 {
                *error_since_ms = now_ms;
                return;
            }
            if now_ms.wrapping_sub(*error_since_ms) >= RUDP_CTRL_ERROR_LIMIT_MS {
                self.reader = Reader::Stopped;
                self.events.push_back(RudpEvent::CtrlRecvFailed);
                return;
            }
            *paused_until_us = Some(now_us + RUDP_CTRL_ERROR_RETRY_MS * 1000);
            return;
        }
        *error_since_ms = 0;
        let d = &d[..d.len().min(RUDP_CTRL_RECV_SIZE)];
        let frames = parse_message(d).unwrap_or_default();
        let Some(remote_counter) = frames.first().map(|f| f.remote_counter) else { return };
        for f in &frames {
            let data = &f.data;
            if data.len() < 4 && f.subtype != 0xC0 {
                continue;
            }
            let ack_counter = || u16::from_be_bytes([data[2], data[3]]);
            match f.subtype {
                0x12 | 0x26 | 0x36 | 0x02 => {
                    if f.subtype != 0x02 {
                        self.send_buffer.ack(ack_counter());
                    }
                    self.send_ack(remote_counter);
                    self.ctrl_extract(data, crate::ctrl::rudp_packet_type_data_offset(f.subtype));
                }
                0x24 => {
                    self.send_buffer.ack(ack_counter());
                }
                0xC0 => self.events.push_back(RudpEvent::Finish),
                _ => {
                    self.send_ack(remote_counter);
                    self.ctrl_extract(data, 4);
                }
            }
        }
    }

    fn ctrl_extract(&mut self, data: &[u8], offset: usize) {
        if data.len() < offset + 8 {
            return;
        }
        let size = u32::from_be_bytes([data[offset], data[offset + 1], data[offset + 2], data[offset + 3]]);
        if (data.len() - offset - 8) as u64 == u64::from(size) {
            self.events.push_back(RudpEvent::CtrlData(data[offset..].to_vec()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counter_wraps() {
        let mut r = Rudp::new(0, 0);
        r.counter = 0xFFFF;
        assert_eq!(r.next_counter(), 0xFFFF);
        assert_eq!(r.local_counter(), 0);
    }

    #[test]
    fn ack_drops_older() {
        let mut b = RudpSendBuffer::new(4);
        for s in [1u16, 2, 3] {
            b.push(s, vec![], 0).unwrap();
        }
        assert_eq!(b.push(2, vec![], 0), Err(RudpError::InvalidData));
        assert_eq!(b.ack(2), vec![1, 2]);
        assert_eq!(b.packets().len(), 1);
    }
}
