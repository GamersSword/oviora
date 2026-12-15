//! Sans-IO Senkusha network probe (`senkusha.c`): Takion v7 AV ping/pong/MTU header codec,
//! protobuf message builders/decoders, and the complete sans-IO RTT + inbound/outbound MTU
//! discovery state machine.

use crate::tkproto::{
    BigPayload, DisconnectPayload, SenkushaClientMtuCommand, SenkushaEchoCommand,
    SenkushaMtuCommand, SenkushaPayload, TakionMessage, TakionProtocolRequestPayload,
    senkusha_payload, takion_message,
};
use crate::types::ProtoError;
use prost::Message as _;
use std::collections::VecDeque;

/// Default UDP port for Senkusha probing.
pub const SENKUSHA_PORT: u16 = 9297;

/// Standard response wait timeout in milliseconds (`EXPECT_TIMEOUT_MS`).
pub const SENKUSHA_EXPECT_TIMEOUT_MS: u64 = 5000;

/// Takion handshake timeout in milliseconds (`CONNECT_TIMEOUT_MS`).
pub const SENKUSHA_CONNECT_TIMEOUT_MS: u64 = 30_000;

/// Default number of RTT ping probes (`SENKUSHA_PING_COUNT_DEFAULT`).
pub const SENKUSHA_PING_COUNT_DEFAULT: u16 = 10;

/// Per-ping pong wait timeout in milliseconds (`EXPECT_PONG_TIMEOUT_MS`).
pub const SENKUSHA_EXPECT_PONG_TIMEOUT_MS: u64 = 1000;

/// Total UDP payload size of an RTT ping packet (`0x224` = 548 bytes).
pub const SENKUSHA_RTT_PING_SIZE: usize = 0x224;

/// Default lower bound for MTU binary search (`senkusha.c`).
pub const SENKUSHA_MTU_MIN_DEFAULT: u32 = 576;

/// Default upper bound for MTU binary search (`senkusha.c`).
pub const SENKUSHA_MTU_MAX_DEFAULT: u32 = 1454;

/// Default attempts per MTU probe size.
pub const SENKUSHA_MTU_RETRIES_DEFAULT: u32 = 3;

/// Fallback MTU used by `session.c` when Senkusha fails.
pub const SENKUSHA_FALLBACK_MTU: u32 = 1454;

/// Fallback RTT in microseconds used by `session.c` when Senkusha fails.
pub const SENKUSHA_FALLBACK_RTT_US: u64 = 1000;

/// Assumed IPv4 + UDP header overhead (`MTU_UDP_PACKET_ADD`).
pub const MTU_UDP_PACKET_ADD: usize = 0x1c;

/// Base Takion v7 AV header size (`CHIAKI_TAKION_V7_AV_HEADER_SIZE_BASE`).
pub const TAKION_V7_AV_HEADER_SIZE_BASE: usize = 0x12;

/// Additional bytes in a Takion v7 AV header when `is_video == true`.
pub const TAKION_V7_AV_HEADER_SIZE_VIDEO_ADD: usize = 0x3;

/// Additional bytes in a Takion v7 AV header when `uses_nalu_info_structs == true`.
pub const TAKION_V7_AV_HEADER_SIZE_NALU_INFO_STRUCTS_ADD: usize = 0x3;

/// Combined IPv4/UDP + base v7 AV header overhead subtracted when building MTU ping packets.
pub const MTU_PING_DATA_ADD: usize = MTU_UDP_PACKET_ADD + TAKION_V7_AV_HEADER_SIZE_BASE;

/// Takion base packet type for video AV packets (`TAKION_PACKET_TYPE_VIDEO`).
pub const TAKION_PACKET_TYPE_VIDEO: u8 = 2;

/// Takion base packet type for audio/ping AV packets (`TAKION_PACKET_TYPE_AUDIO`).
pub const TAKION_PACKET_TYPE_AUDIO: u8 = 3;

/// Repeating padding bytes used for outbound MTU ping packets (`senkusha.c:510`).
const MTU_OUT_PADDING: [u8; 6] = *b"CHIAKI";

/// Parsed/formattable Takion v7 AV packet header (`ChiakiTakionAVPacket` in `takion.h`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TakionV7AvHeader {
    pub packet_index: u16,
    pub frame_index: u16,
    pub uses_nalu_info_structs: bool,
    pub is_video: bool,
    pub unit_index: u16,
    pub units_in_frame_total: u16,
    pub units_in_frame_fec: u16,
    pub codec: u8,
    pub word_at_0x18: u16,
    pub adaptive_stream_index: u8,
    pub key_pos: u32,
}

impl TakionV7AvHeader {
    /// Wire length of this v7 AV header in bytes.
    pub const fn wire_len(&self) -> usize {
        let mut len = TAKION_V7_AV_HEADER_SIZE_BASE;
        if self.is_video {
            len += TAKION_V7_AV_HEADER_SIZE_VIDEO_ADD;
        }
        if self.uses_nalu_info_structs {
            len += TAKION_V7_AV_HEADER_SIZE_NALU_INFO_STRUCTS_ADD;
        }
        len
    }

    /// Formats the v7 AV packet header into `out`, matching
    /// `chiaki_takion_v7_av_packet_format_header` (`takion.c:1912-1957`).
    ///
    /// Note: `takion.c:1940` writes `key_pos` in host byte order (always `0` in Senkusha).
    pub fn format_into(&self, out: &mut [u8]) -> Result<usize, ProtoError> {
        let header_size = self.wire_len();
        if out.len() < header_size {
            return Err(ProtoError::BufferTooSmall);
        }

        let mut first = if self.is_video {
            TAKION_PACKET_TYPE_VIDEO
        } else {
            TAKION_PACKET_TYPE_AUDIO
        };
        if self.uses_nalu_info_structs {
            first |= 0x10;
        }
        out[0] = first;
        out[1..3].copy_from_slice(&self.packet_index.to_be_bytes());
        out[3..5].copy_from_slice(&self.frame_index.to_be_bytes());

        let dword_2: u32 = u32::from(self.units_in_frame_fec & 0x3ff)
            | (u32::from(self.units_in_frame_total.wrapping_sub(1) & 0x7ff) << 0x0a)
            | (u32::from(self.unit_index) << 0x15);
        out[5..9].copy_from_slice(&dword_2.to_be_bytes());

        out[9] = self.codec;
        out[0x0a..0x0e].fill(0);
        out[0x0e..0x12].copy_from_slice(&self.key_pos.to_ne_bytes());

        let mut offset = TAKION_V7_AV_HEADER_SIZE_BASE;
        if self.is_video {
            out[offset..offset + 2].copy_from_slice(&self.word_at_0x18.to_be_bytes());
            out[offset + 2] = self.adaptive_stream_index << 5;
            offset += TAKION_V7_AV_HEADER_SIZE_VIDEO_ADD;
        }
        if self.uses_nalu_info_structs {
            out[offset..offset + 3].fill(0);
            offset += TAKION_V7_AV_HEADER_SIZE_NALU_INFO_STRUCTS_ADD;
        }

        Ok(offset)
    }

    /// Parses a Takion v7 AV packet from `buf`, returning `(header, payload_slice)` and matching
    /// `chiaki_takion_v7_av_packet_parse` (`takion.c:1959-2017`).
    pub fn parse(buf: &[u8]) -> Result<(Self, &[u8]), ProtoError> {
        if buf.is_empty() {
            return Err(ProtoError::BufferTooSmall);
        }
        let base_type = buf[0] & 0x0f;
        if base_type != TAKION_PACKET_TYPE_VIDEO && base_type != TAKION_PACKET_TYPE_AUDIO {
            return Err(ProtoError::InvalidData);
        }
        let is_video = base_type == TAKION_PACKET_TYPE_VIDEO;
        let uses_nalu_info_structs = ((buf[0] >> 4) & 1) != 0;

        let mut header_size = TAKION_V7_AV_HEADER_SIZE_BASE;
        if is_video {
            header_size += TAKION_V7_AV_HEADER_SIZE_VIDEO_ADD;
        }
        if uses_nalu_info_structs {
            header_size += TAKION_V7_AV_HEADER_SIZE_NALU_INFO_STRUCTS_ADD;
        }
        if buf.len() < header_size {
            return Err(ProtoError::BufferTooSmall);
        }

        let packet_index = u16::from_be_bytes([buf[1], buf[2]]);
        let frame_index = u16::from_be_bytes([buf[3], buf[4]]);
        let dword_2 = u32::from_be_bytes([buf[5], buf[6], buf[7], buf[8]]);
        let unit_index = ((dword_2 >> 0x15) & 0x7ff) as u16;
        let units_in_frame_total = (((dword_2 >> 0x0a) & 0x7ff) + 1) as u16;
        let units_in_frame_fec = (dword_2 & 0x3ff) as u16;
        let codec = buf[9];
        let key_pos = u32::from_be_bytes([buf[0x0e], buf[0x0f], buf[0x10], buf[0x11]]);

        let mut offset = TAKION_V7_AV_HEADER_SIZE_BASE;
        let mut word_at_0x18 = 0u16;
        let mut adaptive_stream_index = 0u8;
        if is_video {
            word_at_0x18 = u16::from_be_bytes([buf[offset], buf[offset + 1]]);
            adaptive_stream_index = buf[offset + 2] >> 5;
            offset += TAKION_V7_AV_HEADER_SIZE_VIDEO_ADD;
        }
        if uses_nalu_info_structs {
            offset += TAKION_V7_AV_HEADER_SIZE_NALU_INFO_STRUCTS_ADD;
        }

        Ok((
            Self {
                packet_index,
                frame_index,
                uses_nalu_info_structs,
                is_video,
                unit_index,
                units_in_frame_total,
                units_in_frame_fec,
                codec,
                word_at_0x18,
                adaptive_stream_index,
                key_pos,
            },
            &buf[offset..],
        ))
    }
}

/// Encodes `TakionMessage` for `senkusha_set_version` (`supported_takion_versions = [9]`).
pub fn encode_protocol_version_request() -> Vec<u8> {
    let msg = TakionMessage {
        r#type: takion_message::PayloadType::Takionprotocolrequest as i32,
        takion_protocol_request: Some(TakionProtocolRequestPayload {
            supported_takion_versions: vec![9],
        }),
        ..Default::default()
    };
    msg.encode_to_vec()
}

/// Encodes `TakionMessage` for `senkusha_send_big` (`client_version = 9`, empty strings/key).
pub fn encode_senkusha_big() -> Vec<u8> {
    let msg = TakionMessage {
        r#type: takion_message::PayloadType::Big as i32,
        big_payload: Some(BigPayload {
            client_version: 9,
            session_key: String::new(),
            launch_spec: String::new(),
            encrypted_key: Vec::new(),
            ecdh_pub_key: None,
            ecdh_sig: None,
        }),
        ..Default::default()
    };
    msg.encode_to_vec()
}

/// Encodes `TakionMessage` for `senkusha_send_disconnect` (`reason = "Client Disconnecting"`).
pub fn encode_senkusha_disconnect() -> Vec<u8> {
    let msg = TakionMessage {
        r#type: takion_message::PayloadType::Disconnect as i32,
        disconnect_payload: Some(DisconnectPayload {
            reason: "Client Disconnecting".to_owned(),
            extended_info: None,
        }),
        ..Default::default()
    };
    msg.encode_to_vec()
}

/// Encodes `TakionMessage` for `senkusha_send_echo_command`.
pub fn encode_echo_command(enable: bool) -> Vec<u8> {
    let msg = TakionMessage {
        r#type: takion_message::PayloadType::Senkusha as i32,
        senkusha_payload: Some(SenkushaPayload {
            command: senkusha_payload::Command::EchoCommand as i32,
            echo_command: Some(SenkushaEchoCommand { state: enable }),
            ..Default::default()
        }),
        ..Default::default()
    };
    msg.encode_to_vec()
}

/// Encodes `TakionMessage` for `senkusha_send_mtu_command`.
///
/// Note: `senkusha.c:409-413` zero-initializes `tkproto_SenkushaMtuCommand` and sets `mtu_cmd.num = 1`
/// without setting `has_num = true`, so `num` is omitted (`None`) on the wire by nanopb.
pub fn encode_mtu_command(id: u32, mtu_req: u32) -> Vec<u8> {
    let msg = TakionMessage {
        r#type: takion_message::PayloadType::Senkusha as i32,
        senkusha_payload: Some(SenkushaPayload {
            command: senkusha_payload::Command::MtuCommand as i32,
            mtu_command: Some(SenkushaMtuCommand {
                id,
                mtu_req,
                mtu_sent: None,
                num: None,
                send_delay: None,
                delta: None,
            }),
            ..Default::default()
        }),
        ..Default::default()
    };
    msg.encode_to_vec()
}

/// Encodes `TakionMessage` for `senkusha_send_client_mtu_command`.
pub fn encode_client_mtu_command(
    id: u32,
    mtu_req: u32,
    state: bool,
    mtu_down: Option<u32>,
) -> Vec<u8> {
    let msg = TakionMessage {
        r#type: takion_message::PayloadType::Senkusha as i32,
        senkusha_payload: Some(SenkushaPayload {
            command: senkusha_payload::Command::ClientMtuCommand as i32,
            client_mtu_command: Some(SenkushaClientMtuCommand {
                id,
                mtu_req,
                state,
                mtu_down,
            }),
            ..Default::default()
        }),
        ..Default::default()
    };
    msg.encode_to_vec()
}

/// Decodes a `TakionMessage` from protobuf wire bytes.
pub fn decode_takion_message(buf: &[u8]) -> Result<TakionMessage, ProtoError> {
    TakionMessage::decode(buf).map_err(|_| ProtoError::ProtobufError)
}

/// Formats an RTT ping UDP datagram (`0x224` bytes) matching `senkusha.c:312-342`.
pub fn format_rtt_ping_packet(
    ping_test_index: u16,
    ping_index: u16,
    tag: u32,
) -> [u8; SENKUSHA_RTT_PING_SIZE] {
    let mut data = [0u8; SENKUSHA_RTT_PING_SIZE];
    let hdr = TakionV7AvHeader {
        codec: 0xff,
        is_video: false,
        frame_index: ping_test_index,
        unit_index: ping_index,
        units_in_frame_total: 0x800,
        ..Default::default()
    };
    let header_size = hdr
        .format_into(&mut data)
        .expect("0x224 buffer always fits base v7 header");
    data[header_size + 4..header_size + 8].copy_from_slice(&tag.to_be_bytes());
    data
}

/// Formats an outbound MTU ping UDP datagram of length `mtu - MTU_UDP_PACKET_ADD` matching
/// `senkusha.c:505-552`.
pub fn format_mtu_out_ping_packet(
    mtu: u32,
    attempt: u16,
    tag: u32,
) -> Result<Vec<u8>, ProtoError> {
    let min_mtu = (8 + MTU_PING_DATA_ADD) as u32;
    if mtu < min_mtu {
        return Err(ProtoError::InvalidData);
    }
    let packet_len = (mtu as usize) - MTU_UDP_PACKET_ADD;
    let mut data = vec![0u8; packet_len];
    let hdr = TakionV7AvHeader {
        codec: 0xff,
        is_video: false,
        frame_index: 0,
        unit_index: attempt,
        units_in_frame_total: 0x800,
        ..Default::default()
    };
    let header_size = hdr.format_into(&mut data)?;
    data[header_size..header_size + 4].fill(0);
    data[header_size + 4..header_size + 8].copy_from_slice(&tag.to_be_bytes());
    for (i, slot) in data[header_size + 8..].iter_mut().enumerate() {
        *slot = MTU_OUT_PADDING[i % MTU_OUT_PADDING.len()];
    }
    Ok(data)
}

/// Computes the per-probe MTU timeout in ms from average RTT in microseconds (`senkusha.c:260-264`).
pub const fn compute_mtu_timeout_ms(rtt_us: u64) -> u64 {
    let ms = rtt_us.saturating_mul(5) / 1000;
    if ms < 5 {
        5
    } else if ms > 500 {
        500
    } else {
        ms
    }
}

/// Configuration for [`SenkushaMachine`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SenkushaConfig {
    pub ping_test_index: u16,
    pub ping_count: u16,
    pub mtu_min: u32,
    pub mtu_max: u32,
    pub mtu_retries: u32,
}

impl Default for SenkushaConfig {
    fn default() -> Self {
        Self {
            ping_test_index: 0,
            ping_count: SENKUSHA_PING_COUNT_DEFAULT,
            mtu_min: SENKUSHA_MTU_MIN_DEFAULT,
            mtu_max: SENKUSHA_MTU_MAX_DEFAULT,
            mtu_retries: SENKUSHA_MTU_RETRIES_DEFAULT,
        }
    }
}

/// Measured network parameters returned upon completion of [`SenkushaMachine`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SenkushaResult {
    pub rtt_us: u64,
    pub mtu_in: u32,
    pub mtu_out: u32,
}

/// Outbound actions emitted by the sans-IO [`SenkushaMachine`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SenkushaAction {
    /// Send a Takion reliable protobuf data chunk (`chunk_flags`, `channel`, `protobuf_bytes`).
    ///
    /// When `expect_data_ack` is `true`, the transport must supply the assigned Takion `seq_num`
    /// via [`SenkushaMachine::note_sent_data_seq_num`] and later deliver the matching
    /// [`SenkushaMachine::on_data_ack`].
    SendTakionData {
        chunk_flags: u8,
        channel: u16,
        payload: Vec<u8>,
        expect_data_ack: bool,
    },
    /// Send a raw UDP datagram (RTT ping or outbound MTU ping).
    SendRawDatagram(Vec<u8>),
    /// Probe finished successfully with measured `(rtt_us, mtu_in, mtu_out)`.
    Completed(SenkushaResult),
    /// Probe failed; caller may fall back to `(1454, 1454, 1000 us, dontfrag = false)`.
    Failed(ProtoError),
}

/// Current phase of the sans-IO [`SenkushaMachine`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SenkushaPhase {
    Init,
    AwaitingTakionConnect,
    AwaitingProtocolAck,
    AwaitingBang,
    RttEnableEchoAck,
    RttAwaitingPong,
    RttDisableEchoAck,
    MtuInAwaitingProbe,
    MtuOutAwaitingServerCommand,
    MtuOutAwaitingPong,
    MtuOutFinalAck,
    Completed(SenkushaResult),
    Failed,
}

/// Pure sans-IO Senkusha probing state machine matching `senkusha.c`.
///
/// Deterministic: the caller supplies monotonic timestamps (`now_us`) and 32-bit ping tags
/// (e.g. from OS RNG in production or deterministic counters in tests).
pub struct SenkushaMachine {
    config: SenkushaConfig,
    phase: SenkushaPhase,
    actions: VecDeque<SenkushaAction>,
    deadline_us: Option<u64>,

    expected_data_ack_seq: Option<u32>,

    // RTT state
    ping_index: u16,
    ping_tag: u32,
    ping_sent_us: u64,
    rtt_us_acc: u64,
    pings_successful: u64,
    measured_rtt_us: u64,

    // MTU binary search state
    mtu_timeout_ms: u64,
    mtu_min: u32,
    mtu_max: u32,
    mtu_cur: u32,
    mtu_attempt: u32,
    mtu_request_id: u32,
    measured_mtu_in: u32,
    measured_mtu_out: u32,

    next_tag_seed: u32,
    /// Where ping tags come from (`chiaki_random_32()` in C); the seeded generator otherwise.
    tag_source: Option<Box<dyn FnMut() -> u32 + Send>>,
}

impl SenkushaMachine {
    /// Creates a new Senkusha state machine with `config` and an initial `tag_seed` for generating
    /// ping tags (or override per-ping via [`Self::set_next_ping_tag`]).
    pub fn new(config: SenkushaConfig, tag_seed: u32) -> Self {
        Self {
            config,
            phase: SenkushaPhase::Init,
            actions: VecDeque::new(),
            deadline_us: None,
            expected_data_ack_seq: None,
            ping_index: 0,
            ping_tag: 0,
            ping_sent_us: 0,
            rtt_us_acc: 0,
            pings_successful: 0,
            measured_rtt_us: 0,
            mtu_timeout_ms: 0,
            mtu_min: config.mtu_min,
            mtu_max: config.mtu_max,
            mtu_cur: config.mtu_max,
            mtu_attempt: 0,
            mtu_request_id: 0,
            measured_mtu_in: 0,
            measured_mtu_out: 0,
            next_tag_seed: tag_seed,
            tag_source: None,
        }
    }

    /// Takes every ping tag from `source`, in the order C draws them.
    pub fn set_tag_source(&mut self, source: Box<dyn FnMut() -> u32 + Send>) {
        self.tag_source = Some(source);
    }

    pub const fn phase(&self) -> SenkushaPhase {
        self.phase
    }

    /// Returns the absolute monotonic deadline in microseconds for the current wait, if any.
    pub const fn deadline_us(&self) -> Option<u64> {
        self.deadline_us
    }

    /// Overrides the next ping tag that will be stamped into the next RTT or MTU-out ping.
    pub fn set_next_ping_tag(&mut self, tag: u32) {
        self.next_tag_seed = tag;
    }

    /// Pops the next outbound [`SenkushaAction`].
    pub fn poll_action(&mut self) -> Option<SenkushaAction> {
        self.actions.pop_front()
    }

    /// Starts waiting for the Takion UDP handshake to finish (`STATE_TAKION_CONNECT`).
    pub fn start(&mut self, now_us: u64) {
        self.phase = SenkushaPhase::AwaitingTakionConnect;
        self.deadline_us = Some(now_us.saturating_add(SENKUSHA_CONNECT_TIMEOUT_MS * 1000));
    }

    /// Notifies the machine that the underlying Takion session connected.
    pub fn on_takion_connected(&mut self, now_us: u64) {
        if self.phase != SenkushaPhase::AwaitingTakionConnect {
            return;
        }
        self.phase = SenkushaPhase::AwaitingProtocolAck;
        self.deadline_us = Some(now_us.saturating_add(SENKUSHA_EXPECT_TIMEOUT_MS * 1000));
        self.actions.push_back(SenkushaAction::SendTakionData {
            chunk_flags: 1,
            channel: 1,
            payload: encode_protocol_version_request(),
            expect_data_ack: false,
        });
    }

    /// Notifies the machine that the underlying Takion session disconnected unexpectedly.
    ///
    /// Like `senkusha_takion_cb` this ends no wait: a failed handshake only marks the connect as
    /// failed and the run still waits for its 30 s connect timeout.
    pub fn on_takion_disconnected(&mut self) {}

    /// Something could not be sent (the Takion socket is gone): C's `senkusha_send_*` error makes the
    /// whole probe fail at once, without a DISCONNECT that could not be sent either.
    pub fn on_send_failed(&mut self) {
        if !matches!(
            self.phase,
            SenkushaPhase::Completed(_) | SenkushaPhase::Failed
        ) {
            self.fail(ProtoError::Disconnected, false);
        }
    }

    /// Supplies the Takion sequence number assigned to the most recently emitted
    /// `SendTakionData { expect_data_ack: true, .. }`.
    pub fn note_sent_data_seq_num(&mut self, seq_num: u32) {
        self.expected_data_ack_seq = Some(seq_num);
    }

    /// Handles an incoming Takion protobuf data message (`CHIAKI_TAKION_MESSAGE_DATA_TYPE_PROTOBUF`).
    pub fn on_takion_protobuf(&mut self, buf: &[u8], now_us: u64) {
        let Ok(msg) = decode_takion_message(buf) else {
            return;
        };

        match self.phase {
            SenkushaPhase::AwaitingProtocolAck => {
                if msg.r#type == takion_message::PayloadType::Takionprotocolrequestack as i32
                    && msg.takion_protocol_request_ack.is_some()
                {
                    self.phase = SenkushaPhase::AwaitingBang;
                    self.deadline_us =
                        Some(now_us.saturating_add(SENKUSHA_EXPECT_TIMEOUT_MS * 1000));
                    self.actions.push_back(SenkushaAction::SendTakionData {
                        chunk_flags: 1,
                        channel: 1,
                        payload: encode_senkusha_big(),
                        expect_data_ack: false,
                    });
                }
            }
            SenkushaPhase::AwaitingBang => {
                if msg.r#type == takion_message::PayloadType::Bang as i32
                    && msg.bang_payload.is_some()
                {
                    self.start_rtt_test(now_us);
                }
            }
            SenkushaPhase::MtuOutAwaitingServerCommand => {
                let matches_expected = msg.r#type == takion_message::PayloadType::Senkusha as i32
                    && msg.senkusha_payload.as_ref().is_some_and(|sp| {
                        sp.command == senkusha_payload::Command::ClientMtuCommand as i32
                            && sp
                                .client_mtu_command
                                .as_ref()
                                .is_some_and(|cmd| cmd.id == self.mtu_request_id)
                    });
                if matches_expected {
                    self.mtu_min = self.config.mtu_min;
                    self.mtu_max = self.config.mtu_max;
                    self.mtu_cur = self.measured_mtu_in;
                    self.mtu_attempt = 0;
                    self.step_mtu_out(now_us);
                }
            }
            _ => {}
        }
    }

    /// Handles an incoming Takion `DATA_ACK` (`senkusha_takion_data_ack`).
    pub fn on_data_ack(&mut self, seq_num: u32, now_us: u64) {
        if self.expected_data_ack_seq != Some(seq_num) {
            return;
        }
        self.expected_data_ack_seq = None;

        match self.phase {
            SenkushaPhase::RttEnableEchoAck => {
                self.ping_index = 0;
                self.rtt_us_acc = 0;
                self.pings_successful = 0;
                self.send_next_rtt_ping(now_us);
            }
            SenkushaPhase::RttDisableEchoAck => {
                if self.pings_successful < 1 {
                    self.fail(ProtoError::InvalidResponse, true);
                    return;
                }
                self.measured_rtt_us = self.rtt_us_acc / self.pings_successful;
                self.mtu_timeout_ms = compute_mtu_timeout_ms(self.measured_rtt_us);
                self.start_mtu_in_test(now_us);
            }
            SenkushaPhase::MtuOutFinalAck => {
                let result = SenkushaResult {
                    rtt_us: self.measured_rtt_us,
                    mtu_in: self.measured_mtu_in,
                    mtu_out: self.measured_mtu_out,
                };
                self.send_disconnect();
                self.phase = SenkushaPhase::Completed(result);
                self.deadline_us = None;
                self.actions.push_back(SenkushaAction::Completed(result));
            }
            _ => {}
        }
    }

    /// Handles an incoming raw Takion v7 AV packet (RTT pong, inbound MTU probe, or outbound MTU
    /// pong), matching `senkusha_takion_av`.
    pub fn on_av_packet(&mut self, packet_bytes: &[u8], now_us: u64) {
        let Ok((hdr, payload)) = TakionV7AvHeader::parse(packet_bytes) else {
            return;
        };
        self.on_takion_av(hdr.is_video, hdr.frame_index, hdr.unit_index, payload, now_us);
    }

    /// Handles an AV packet the Takion layer already parsed (`senkusha_takion_av`).
    pub fn on_takion_av(
        &mut self,
        is_video: bool,
        frame_index: u16,
        unit_index: u16,
        payload: &[u8],
        now_us: u64,
    ) {
        struct Hdr {
            is_video: bool,
            frame_index: u16,
            unit_index: u16,
        }
        let hdr = Hdr {
            is_video,
            frame_index,
            unit_index,
        };

        match self.phase {
            SenkushaPhase::RttAwaitingPong => {
                if hdr.is_video
                    || hdr.frame_index != self.config.ping_test_index
                    || hdr.unit_index != self.ping_index
                    || payload.len() < 8
                {
                    return;
                }
                let tag = u32::from_be_bytes([payload[4], payload[5], payload[6], payload[7]]);
                if tag != self.ping_tag {
                    return;
                }
                let delta_us = now_us.saturating_sub(self.ping_sent_us);
                self.rtt_us_acc = self.rtt_us_acc.saturating_add(delta_us);
                self.pings_successful += 1;
                self.ping_index += 1;
                self.send_next_rtt_ping(now_us);
            }
            SenkushaPhase::MtuInAwaitingProbe => {
                if !hdr.is_video || u32::from(hdr.frame_index) != self.mtu_request_id {
                    return;
                }
                // Probe succeeded at `mtu_cur`.
                self.mtu_min = self.mtu_cur;
                self.mtu_cur = self.mtu_min + (self.mtu_max - self.mtu_min) / 2;
                self.mtu_attempt = 0;
                self.step_mtu_in(now_us);
            }
            SenkushaPhase::MtuOutAwaitingPong => {
                if hdr.is_video
                    || hdr.frame_index != 0
                    || hdr.unit_index != self.mtu_attempt as u16
                    || payload.len() < 8
                {
                    return;
                }
                let tag = u32::from_be_bytes([payload[4], payload[5], payload[6], payload[7]]);
                if tag != self.ping_tag {
                    return;
                }
                // Outbound probe succeeded at `mtu_cur`.
                self.mtu_min = self.mtu_cur;
                self.mtu_cur = self.mtu_min + (self.mtu_max - self.mtu_min) / 2;
                self.mtu_attempt = 0;
                self.step_mtu_out(now_us);
            }
            _ => {}
        }
    }

    /// Advances timeouts when `now_us >= deadline_us()`.
    pub fn on_timeout(&mut self, now_us: u64) {
        let Some(deadline) = self.deadline_us else {
            return;
        };
        if now_us < deadline {
            return;
        }
        self.deadline_us = None;

        match self.phase {
            SenkushaPhase::AwaitingTakionConnect
            | SenkushaPhase::AwaitingProtocolAck
            | SenkushaPhase::AwaitingBang => {
                self.fail(ProtoError::InvalidResponse, false);
            }
            SenkushaPhase::RttEnableEchoAck
            | SenkushaPhase::RttDisableEchoAck
            | SenkushaPhase::MtuOutAwaitingServerCommand
            | SenkushaPhase::MtuOutFinalAck => {
                self.fail(ProtoError::InvalidResponse, true);
            }
            SenkushaPhase::RttAwaitingPong => {
                // Missed one pong: continue with the next ping (`senkusha.c:362`).
                self.ping_index += 1;
                self.send_next_rtt_ping(now_us);
            }
            SenkushaPhase::MtuInAwaitingProbe => {
                self.mtu_attempt += 1;
                if self.mtu_attempt >= self.config.mtu_retries {
                    self.mtu_max = self.mtu_cur;
                    self.mtu_cur = self.mtu_min + (self.mtu_max - self.mtu_min) / 2;
                    self.mtu_attempt = 0;
                }
                self.step_mtu_in(now_us);
            }
            SenkushaPhase::MtuOutAwaitingPong => {
                self.mtu_attempt += 1;
                if self.mtu_attempt >= self.config.mtu_retries {
                    self.mtu_max = self.mtu_cur;
                    self.mtu_cur = self.mtu_min + (self.mtu_max - self.mtu_min) / 2;
                    self.mtu_attempt = 0;
                }
                self.step_mtu_out(now_us);
            }
            SenkushaPhase::Init | SenkushaPhase::Completed(_) | SenkushaPhase::Failed => {}
        }
    }

    /// Notifies the machine that sending an outbound MTU ping failed immediately (e.g. `EMSGSIZE`
    /// with `IP_DONTFRAG`), matching `senkusha.c:553-557` which treats it as an immediate timeout.
    pub fn on_mtu_out_send_failed(&mut self, now_us: u64) {
        if self.phase == SenkushaPhase::MtuOutAwaitingPong {
            self.deadline_us = Some(now_us);
            self.on_timeout(now_us);
        }
    }

    fn alloc_tag(&mut self) -> u32 {
        if let Some(source) = self.tag_source.as_mut() {
            return source();
        }
        let tag = self.next_tag_seed;
        self.next_tag_seed = self
            .next_tag_seed
            .wrapping_mul(1_664_525)
            .wrapping_add(1_013_904_223);
        tag
    }

    fn start_rtt_test(&mut self, now_us: u64) {
        self.phase = SenkushaPhase::RttEnableEchoAck;
        self.expected_data_ack_seq = None;
        self.deadline_us = Some(now_us.saturating_add(SENKUSHA_EXPECT_TIMEOUT_MS * 1000));
        self.actions.push_back(SenkushaAction::SendTakionData {
            chunk_flags: 1,
            channel: 8,
            payload: encode_echo_command(true),
            expect_data_ack: true,
        });
    }

    fn send_next_rtt_ping(&mut self, now_us: u64) {
        if self.ping_index >= self.config.ping_count {
            self.phase = SenkushaPhase::RttDisableEchoAck;
            self.expected_data_ack_seq = None;
            self.deadline_us = Some(now_us.saturating_add(SENKUSHA_EXPECT_TIMEOUT_MS * 1000));
            self.actions.push_back(SenkushaAction::SendTakionData {
                chunk_flags: 1,
                channel: 8,
                payload: encode_echo_command(false),
                expect_data_ack: true,
            });
            return;
        }

        let tag = self.alloc_tag();
        self.ping_tag = tag;
        self.ping_sent_us = now_us;
        self.phase = SenkushaPhase::RttAwaitingPong;
        self.deadline_us = Some(now_us.saturating_add(SENKUSHA_EXPECT_PONG_TIMEOUT_MS * 1000));
        let pkt = format_rtt_ping_packet(self.config.ping_test_index, self.ping_index, tag);
        self.actions
            .push_back(SenkushaAction::SendRawDatagram(pkt.to_vec()));
    }

    fn start_mtu_in_test(&mut self, now_us: u64) {
        self.mtu_min = self.config.mtu_min;
        self.mtu_max = self.config.mtu_max;
        self.mtu_cur = self.config.mtu_max;
        self.mtu_attempt = 0;
        self.mtu_request_id = 0;
        self.step_mtu_in(now_us);
    }

    fn step_mtu_in(&mut self, now_us: u64) {
        if self.mtu_max.saturating_sub(self.mtu_min) <= 1 {
            self.measured_mtu_in = self.mtu_min;
            self.start_mtu_out_test(now_us);
            return;
        }

        self.mtu_request_id += 1;
        self.phase = SenkushaPhase::MtuInAwaitingProbe;
        self.deadline_us = Some(now_us.saturating_add(self.mtu_timeout_ms * 1000));
        self.actions.push_back(SenkushaAction::SendTakionData {
            chunk_flags: 1,
            channel: 8,
            payload: encode_mtu_command(self.mtu_request_id, self.mtu_cur),
            expect_data_ack: false,
        });
    }

    fn start_mtu_out_test(&mut self, now_us: u64) {
        let min_allowed = (8 + MTU_PING_DATA_ADD) as u32;
        if self.config.mtu_min < min_allowed
            || self.config.mtu_max < self.config.mtu_min
            || self.measured_mtu_in < self.config.mtu_min
            || self.measured_mtu_in > self.config.mtu_max
        {
            self.fail(ProtoError::InvalidData, true);
            return;
        }

        self.mtu_request_id = 1;
        self.phase = SenkushaPhase::MtuOutAwaitingServerCommand;
        self.deadline_us = Some(now_us.saturating_add(SENKUSHA_EXPECT_TIMEOUT_MS * 1000));
        self.actions.push_back(SenkushaAction::SendTakionData {
            chunk_flags: 1,
            channel: 8,
            payload: encode_client_mtu_command(
                1,
                self.measured_mtu_in,
                true,
                Some(self.measured_mtu_in),
            ),
            expect_data_ack: false,
        });
    }

    fn step_mtu_out(&mut self, now_us: u64) {
        if self.mtu_max.saturating_sub(self.mtu_min) <= 1 {
            self.measured_mtu_out = self.mtu_min;
            self.phase = SenkushaPhase::MtuOutFinalAck;
            self.expected_data_ack_seq = None;
            self.deadline_us = Some(now_us.saturating_add(SENKUSHA_EXPECT_TIMEOUT_MS * 1000));
            self.actions.push_back(SenkushaAction::SendTakionData {
                chunk_flags: 1,
                channel: 8,
                payload: encode_client_mtu_command(
                    2,
                    self.mtu_max,
                    false,
                    Some(self.measured_mtu_in),
                ),
                expect_data_ack: true,
            });
            return;
        }

        let tag = self.alloc_tag();
        self.ping_tag = tag;
        self.phase = SenkushaPhase::MtuOutAwaitingPong;
        self.deadline_us = Some(now_us.saturating_add(self.mtu_timeout_ms * 1000));
        match format_mtu_out_ping_packet(self.mtu_cur, self.mtu_attempt as u16, tag) {
            Ok(pkt) => self.actions.push_back(SenkushaAction::SendRawDatagram(pkt)),
            Err(e) => self.fail(e, true),
        }
    }

    fn send_disconnect(&mut self) {
        self.actions.push_back(SenkushaAction::SendTakionData {
            chunk_flags: 1,
            channel: 1,
            payload: encode_senkusha_disconnect(),
            expect_data_ack: false,
        });
    }

    fn fail(&mut self, err: ProtoError, send_disconnect: bool) {
        if send_disconnect {
            self.send_disconnect();
        }
        self.phase = SenkushaPhase::Failed;
        self.deadline_us = None;
        self.actions.push_back(SenkushaAction::Failed(err));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tkproto::{BangPayload, TakionProtocolRequestAckPayload};

    #[test]
    fn full_senkusha_state_machine_walk() {
        let cfg = SenkushaConfig {
            ping_test_index: 0,
            ping_count: 2,
            mtu_min: 576,
            mtu_max: 1454,
            mtu_retries: 2,
        };
        let mut sm = SenkushaMachine::new(cfg, 0x1234_5678);
        let mut now_us = 1_000_000u64;
        let mut seq = 10u32;

        sm.start(now_us);
        assert_eq!(sm.phase(), SenkushaPhase::AwaitingTakionConnect);

        sm.on_takion_connected(now_us);
        assert_eq!(sm.phase(), SenkushaPhase::AwaitingProtocolAck);
        let act = sm.poll_action().unwrap();
        assert!(matches!(act, SenkushaAction::SendTakionData { channel: 1, .. }));

        // Reply TAKIONPROTOCOLREQUESTACK
        let ack = TakionMessage {
            r#type: takion_message::PayloadType::Takionprotocolrequestack as i32,
            takion_protocol_request_ack: Some(TakionProtocolRequestAckPayload {
                takion_protocol_version: Some(9),
            }),
            ..Default::default()
        };
        sm.on_takion_protobuf(&ack.encode_to_vec(), now_us);
        assert_eq!(sm.phase(), SenkushaPhase::AwaitingBang);
        assert!(matches!(
            sm.poll_action(),
            Some(SenkushaAction::SendTakionData { channel: 1, .. })
        ));

        // Reply BANG
        let bang = TakionMessage {
            r#type: takion_message::PayloadType::Bang as i32,
            bang_payload: Some(BangPayload {
                server_version: 9,
                token: 1,
                encrypted_key_accepted: true,
                version_accepted: true,
                session_key: String::new(),
                ..Default::default()
            }),
            ..Default::default()
        };
        sm.on_takion_protobuf(&bang.encode_to_vec(), now_us);
        assert_eq!(sm.phase(), SenkushaPhase::RttEnableEchoAck);
        assert!(matches!(
            sm.poll_action(),
            Some(SenkushaAction::SendTakionData {
                channel: 8,
                expect_data_ack: true,
                ..
            })
        ));
        sm.note_sent_data_seq_num(seq);
        sm.on_data_ack(seq, now_us);
        seq += 1;

        // 2 RTT pings: echo back exact ping packet after 4_000 us and 6_000 us -> avg 5_000 us
        for rtt in [4_000u64, 6_000u64] {
            assert_eq!(sm.phase(), SenkushaPhase::RttAwaitingPong);
            let SenkushaAction::SendRawDatagram(ping) = sm.poll_action().unwrap() else {
                panic!("expected ping datagram");
            };
            assert_eq!(ping.len(), SENKUSHA_RTT_PING_SIZE);
            now_us += rtt;
            sm.on_av_packet(&ping, now_us);
        }

        // Disable echo -> DATA_ACK
        assert_eq!(sm.phase(), SenkushaPhase::RttDisableEchoAck);
        assert!(sm.poll_action().is_some());
        sm.note_sent_data_seq_num(seq);
        sm.on_data_ack(seq, now_us);
        seq += 1;

        // MTU-in: simulate path MTU = 1400 (probes <= 1400 succeed, > 1400 time out)
        while sm.phase() == SenkushaPhase::MtuInAwaitingProbe {
            let SenkushaAction::SendTakionData { payload, .. } = sm.poll_action().unwrap() else {
                panic!("expected mtu command");
            };
            let msg = decode_takion_message(&payload).unwrap();
            let cmd = msg.senkusha_payload.unwrap().mtu_command.unwrap();
            if cmd.mtu_req <= 1400 {
                let hdr = TakionV7AvHeader {
                    is_video: true,
                    frame_index: cmd.id as u16,
                    units_in_frame_total: 1,
                    ..Default::default()
                };
                let mut pkt = vec![0u8; hdr.wire_len() + 10];
                hdr.format_into(&mut pkt).unwrap();
                sm.on_av_packet(&pkt, now_us);
            } else {
                now_us = sm.deadline_us().unwrap();
                sm.on_timeout(now_us);
            }
        }

        // Now waiting for server CLIENT_MTU_COMMAND (id=1)
        assert_eq!(sm.phase(), SenkushaPhase::MtuOutAwaitingServerCommand);
        assert!(sm.poll_action().is_some());
        let srv_cmd = encode_client_mtu_command(1, 1400, true, Some(1400));
        sm.on_takion_protobuf(&srv_cmd, now_us);

        // MTU-out: simulate outbound MTU = 1300
        while sm.phase() == SenkushaPhase::MtuOutAwaitingPong {
            let SenkushaAction::SendRawDatagram(pkt) = sm.poll_action().unwrap() else {
                panic!("expected mtu out ping");
            };
            let full_mtu = (pkt.len() + MTU_UDP_PACKET_ADD) as u32;
            if full_mtu <= 1300 {
                sm.on_av_packet(&pkt, now_us);
            } else {
                now_us = sm.deadline_us().unwrap();
                sm.on_timeout(now_us);
            }
        }

        // Final CLIENT_MTU_COMMAND (id=2) DATA_ACK
        assert_eq!(sm.phase(), SenkushaPhase::MtuOutFinalAck);
        assert!(sm.poll_action().is_some());
        sm.note_sent_data_seq_num(seq);
        sm.on_data_ack(seq, now_us);

        // Disconnect + Completed
        assert!(matches!(
            sm.poll_action(),
            Some(SenkushaAction::SendTakionData { channel: 1, .. })
        ));
        assert_eq!(
            sm.poll_action(),
            Some(SenkushaAction::Completed(SenkushaResult {
                rtt_us: 5_000,
                mtu_in: 1400,
                mtu_out: 1300,
            }))
        );
    }
}
