//! Sans-IO Takion UDP transport protocol (`takion.c`): SCTP-like handshake, packet codecs,
//! v7/v9/v12 AV headers, GMAC authentication, reliable DATA/SACK channel, and AV reordering.

pub mod send_buffer;

use std::collections::VecDeque;

use crate::congestion::TakionCongestionPacket;
use crate::feedback::{
    FEEDBACK_STATE_V9_LEN, FEEDBACK_STATE_V12_LEN, FeedbackState, format_feedback_state_v9,
    format_feedback_state_v12,
};
use crate::reorder::{DropStrategy, ReorderQueue, Seq16, Seq32, SeqWidth};
use crate::rpcrypt::gkcrypt::{GKCRYPT_BLOCK_SIZE, GKCRYPT_GMAC_SIZE, GkCrypt, KeyState};
use crate::senkusha::TakionV7AvHeader;
use crate::takion::send_buffer::{TAKION_SEND_BUFFER_SIZE, TakionSendBuffer};
use crate::types::ProtoError;

pub use send_buffer::{
    TAKION_DATA_RESEND_TIMEOUT_MS, TAKION_DATA_RESEND_TRIES_MAX,
    TAKION_DATA_RESEND_WAKEUP_TIMEOUT_MS, TakionSendBufferPacket,
};

/// Advertised receiver window credit (`TAKION_A_RWND`).
pub const TAKION_A_RWND: u32 = 0x1_9000;

/// Number of outbound streams advertised in `INIT` (`TAKION_OUTBOUND_STREAMS`).
pub const TAKION_OUTBOUND_STREAMS: u16 = 0x64;

/// Number of inbound streams advertised in `INIT` (`TAKION_INBOUND_STREAMS`).
pub const TAKION_INBOUND_STREAMS: u16 = 0x64;

/// Reorder queue exponent for reliable DATA packets (`1 << 4 = 16`).
pub const TAKION_REORDER_QUEUE_SIZE_EXP: usize = 4;

/// Reorder queue exponent for video AV packets (`1 << 6 = 64`).
pub const TAKION_AV_VIDEO_REORDER_QUEUE_SIZE_EXP: usize = 6;

/// Default video AV reorder timeout in microseconds (~1 frame at 60 fps).
pub const TAKION_AV_REORDER_TIMEOUT_US: u32 = 16_000;

/// Maximum postponed AV packets while waiting for `gkcrypt_remote` (`TAKION_POSTPONE_PACKETS_SIZE`).
pub const TAKION_POSTPONE_PACKETS_SIZE: usize = 32;

/// Control message header size following the 1-byte packet base type (`TAKION_MESSAGE_HEADER_SIZE`).
pub const TAKION_MESSAGE_HEADER_SIZE: usize = 0x10;

/// Mask for the packet base type in byte 0 (`TAKION_PACKET_BASE_TYPE_MASK`).
pub const TAKION_PACKET_BASE_TYPE_MASK: u8 = 0x0f;

/// Cookie length in `INIT_ACK` / `COOKIE` (`TAKION_COOKIE_SIZE`).
pub const TAKION_COOKIE_SIZE: usize = 0x20;

/// Single handshake attempt timeout in ms (`TAKION_CONNECT_TRY_TIMEOUT_MS`).
pub const TAKION_CONNECT_TRY_TIMEOUT_MS: u64 = 2000;

/// Extended timeout after a duplicate `INIT_ACK` (`TAKION_EXPECT_TIMEOUT_MS`).
pub const TAKION_EXPECT_TIMEOUT_MS: u64 = 5000;

/// Maximum handshake attempts per stage (`MAX_CONNECT_RESEND_TRIES`).
pub const TAKION_MAX_CONNECT_RESEND_TRIES: u32 = 3;

/// Wire size of a congestion control datagram (`CHIAKI_TAKION_CONGESTION_PACKET_SIZE`).
pub const TAKION_CONGESTION_PACKET_SIZE: usize = 0x0f;

/// Wire header sizes for Takion v9/v12 AV packets (excluding byte 0).
pub const TAKION_V9_AV_HEADER_SIZE_VIDEO: usize = 0x17;
pub const TAKION_V9_AV_HEADER_SIZE_AUDIO: usize = 0x12;
pub const TAKION_V12_AV_HEADER_SIZE_VIDEO: usize = 0x17;
pub const TAKION_V12_AV_HEADER_SIZE_AUDIO: usize = 0x13;

/// Takion base packet type stored in the low nibble of datagram byte 0 (`TakionPacketType`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum TakionPacketType {
    Control = 0,
    FeedbackHistory = 1,
    Video = 2,
    Audio = 3,
    Handshake = 4,
    Congestion = 5,
    FeedbackState = 6,
    ClientInfo = 8,
}

impl TakionPacketType {
    pub const fn from_byte(byte0: u8) -> Option<Self> {
        match byte0 & TAKION_PACKET_BASE_TYPE_MASK {
            0 => Some(Self::Control),
            1 => Some(Self::FeedbackHistory),
            2 => Some(Self::Video),
            3 => Some(Self::Audio),
            4 => Some(Self::Handshake),
            5 => Some(Self::Congestion),
            6 => Some(Self::FeedbackState),
            8 => Some(Self::ClientInfo),
            _ => None,
        }
    }
}

/// SCTP-like control chunk type (`TakionChunkType`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum TakionChunkType {
    Data = 0,
    Init = 1,
    InitAck = 2,
    DataAck = 3,
    Cookie = 0x0a,
    CookieAck = 0x0b,
}

impl TakionChunkType {
    pub const fn from_raw(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Data),
            1 => Some(Self::Init),
            2 => Some(Self::InitAck),
            3 => Some(Self::DataAck),
            0x0a => Some(Self::Cookie),
            0x0b => Some(Self::CookieAck),
            _ => None,
        }
    }
}

/// Payload subtype inside a reliable `DATA` chunk (`ChiakiTakionMessageDataType`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum TakionMessageDataType {
    Protobuf = 0,
    Rumble = 7,
    PadInfo = 9,
    TriggerEffects = 11,
}

impl TakionMessageDataType {
    pub const fn from_raw(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Protobuf),
            7 => Some(Self::Rumble),
            9 => Some(Self::PadInfo),
            11 => Some(Self::TriggerEffects),
            _ => None,
        }
    }
}

/// Selective A/V receive disable flags (`ChiakiDisableAudioVideo`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum DisableAudioVideo {
    #[default]
    None = 0,
    Audio = 1,
    Video = 2,
    AudioVideo = 3,
}

impl DisableAudioVideo {
    #[inline]
    pub const fn audio_disabled(self) -> bool {
        ((self as u8) & 1) != 0
    }

    #[inline]
    pub const fn video_disabled(self) -> bool {
        ((self as u8) & 2) != 0
    }
}

/// Offset of the 4-byte GMAC inside a packet of `packet_type` (`takion_packet_type_mac_offset`).
pub const fn packet_type_mac_offset(packet_type: TakionPacketType) -> Option<usize> {
    match packet_type {
        TakionPacketType::Control => Some(5),
        TakionPacketType::Video | TakionPacketType::Audio => Some(0x0a),
        TakionPacketType::Congestion => Some(7),
        _ => None,
    }
}

/// Offset of the 4-byte `key_pos` inside a packet of `packet_type` (`takion_packet_type_key_pos_offset`).
pub const fn packet_type_key_pos_offset(packet_type: TakionPacketType) -> Option<usize> {
    match packet_type {
        TakionPacketType::Control => Some(0x09),
        TakionPacketType::Video | TakionPacketType::Audio => Some(0x0e),
        TakionPacketType::Congestion => Some(0x0b),
        _ => None,
    }
}

/// Advances the local `key_pos` cursor matching `chiaki_takion_crypt_advance_key_pos` (`takion.c:506`).
///
/// Preserves the exact C formula `data_size += data_size % 16` (note: not upward alignment).
pub fn advance_key_pos(current: &mut u64, data_size: usize) -> Result<u64, ProtoError> {
    let delta = data_size
        .checked_add(data_size % GKCRYPT_BLOCK_SIZE)
        .ok_or(ProtoError::BufferOverflow)?;
    let prev = *current;
    *current = prev
        .checked_add(delta as u64)
        .ok_or(ProtoError::BufferOverflow)?;
    Ok(prev)
}

/// Reads the 32-bit `key_pos` field from `buf` and extends it via `key_state` without committing
/// (`chiaki_takion_packet_read_key_pos`).
pub fn read_packet_key_pos(buf: &[u8], key_state: &mut KeyState) -> Result<u64, ProtoError> {
    if buf.is_empty() {
        return Err(ProtoError::BufferTooSmall);
    }
    let base_type = TakionPacketType::from_byte(buf[0]).ok_or(ProtoError::InvalidData)?;
    let offset = packet_type_key_pos_offset(base_type).ok_or(ProtoError::InvalidData)?;
    if buf.len() < offset + 4 {
        return Err(ProtoError::BufferTooSmall);
    }
    let low = u32::from_be_bytes([
        buf[offset],
        buf[offset + 1],
        buf[offset + 2],
        buf[offset + 3],
    ]);
    Ok(key_state.request_pos(low, false))
}

/// Computes and writes the 4-byte GMAC for a Control, Video, Audio, or Congestion packet
/// (`chiaki_takion_packet_mac`).
///
/// Returns `(computed_mac, previous_mac_in_buffer)`. When `crypt` is `None`, zeroes the MAC field
/// and returns `([0; 4], previous_mac)`.
pub fn compute_packet_mac(
    crypt: Option<&mut GkCrypt>,
    buf: &mut [u8],
    key_pos: u64,
) -> Result<([u8; GKCRYPT_GMAC_SIZE], [u8; GKCRYPT_GMAC_SIZE]), ProtoError> {
    if buf.is_empty() {
        return Err(ProtoError::BufferTooSmall);
    }
    let base_type = TakionPacketType::from_byte(buf[0]).ok_or(ProtoError::InvalidData)?;
    let mac_off = packet_type_mac_offset(base_type).ok_or(ProtoError::InvalidData)?;
    let key_off = packet_type_key_pos_offset(base_type).ok_or(ProtoError::InvalidData)?;
    if buf.len() < mac_off + GKCRYPT_GMAC_SIZE || buf.len() < key_off + 4 {
        return Err(ProtoError::BufferTooSmall);
    }

    let mut old_mac = [0u8; GKCRYPT_GMAC_SIZE];
    old_mac.copy_from_slice(&buf[mac_off..mac_off + GKCRYPT_GMAC_SIZE]);
    buf[mac_off..mac_off + GKCRYPT_GMAC_SIZE].fill(0);

    let new_mac = if let Some(gk) = crypt {
        let zero_key_pos = matches!(
            base_type,
            TakionPacketType::Control | TakionPacketType::Congestion
        );
        let mut saved_key_pos = [0u8; 4];
        if zero_key_pos {
            saved_key_pos.copy_from_slice(&buf[key_off..key_off + 4]);
            buf[key_off..key_off + 4].fill(0);
        }
        let tag = gk.gmac(key_pos, buf);
        buf[mac_off..mac_off + GKCRYPT_GMAC_SIZE].copy_from_slice(&tag);
        if zero_key_pos {
            buf[key_off..key_off + 4].copy_from_slice(&saved_key_pos);
        }
        tag
    } else {
        [0u8; GKCRYPT_GMAC_SIZE]
    };

    Ok((new_mac, old_mac))
}

/// Formats a 15-byte congestion packet with zeroed GMAC (`chiaki_takion_format_congestion`).
pub fn format_congestion_packet(
    packet: &TakionCongestionPacket,
    key_pos: u64,
) -> [u8; TAKION_CONGESTION_PACKET_SIZE] {
    let mut buf = [0u8; TAKION_CONGESTION_PACKET_SIZE];
    buf[0] = TakionPacketType::Congestion as u8;
    buf[1..3].copy_from_slice(&packet.word_0.to_be_bytes());
    buf[3..5].copy_from_slice(&packet.received.to_be_bytes());
    buf[5..7].copy_from_slice(&packet.lost.to_be_bytes());
    buf[7..11].fill(0);
    buf[11..15].copy_from_slice(&(key_pos as u32).to_be_bytes());
    buf
}

/// Writes the 16-byte Takion control message header (`takion_write_message_header`).
pub fn write_message_header(
    out: &mut [u8],
    tag: u32,
    key_pos: u64,
    chunk_type: u8,
    chunk_flags: u8,
    payload_data_size: usize,
) -> Result<(), ProtoError> {
    if out.len() < TAKION_MESSAGE_HEADER_SIZE {
        return Err(ProtoError::BufferTooSmall);
    }
    out[0..4].copy_from_slice(&tag.to_be_bytes());
    out[4..8].fill(0);
    out[8..12].copy_from_slice(&(key_pos as u32).to_be_bytes());
    out[12] = chunk_type;
    out[13] = chunk_flags;
    let wire_len = u16::try_from(payload_data_size + 4).map_err(|_| ProtoError::BufferOverflow)?;
    out[14..16].copy_from_slice(&wire_len.to_be_bytes());
    Ok(())
}

/// Parsed Takion control message header + borrowed payload slice (`TakionMessage`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedControlMessage<'a> {
    pub tag: u32,
    pub key_pos: u64,
    pub chunk_type: u8,
    pub chunk_flags: u8,
    pub payload: &'a [u8],
}

/// Parses a Takion control message (after byte 0) matching `takion_parse_message`.
pub fn parse_control_message<'a>(
    buf: &'a [u8],
    expected_tag: u32,
    key_state: &mut KeyState,
) -> Result<ParsedControlMessage<'a>, ProtoError> {
    if buf.len() < TAKION_MESSAGE_HEADER_SIZE {
        return Err(ProtoError::InvalidData);
    }
    let tag = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]);
    let key_pos_low = u32::from_be_bytes([buf[8], buf[9], buf[10], buf[11]]);
    let key_pos = key_state.request_pos(key_pos_low, true);
    let chunk_type = buf[0x0c];
    let chunk_flags = buf[0x0d];
    let payload_size_wire = u16::from_be_bytes([buf[0x0e], buf[0x0f]]) as usize;

    if tag != expected_tag {
        return Err(ProtoError::InvalidData);
    }
    if payload_size_wire < 4 || buf.len() != payload_size_wire + 0x0c {
        return Err(ProtoError::InvalidData);
    }

    let payload_len = payload_size_wire - 4;
    Ok(ParsedControlMessage {
        tag,
        key_pos,
        chunk_type,
        chunk_flags,
        payload: &buf[0x10..0x10 + payload_len],
    })
}

/// `INIT` chunk payload (`TakionMessagePayloadInit`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TakionInitPayload {
    pub tag: u32,
    pub a_rwnd: u32,
    pub outbound_streams: u16,
    pub inbound_streams: u16,
    pub initial_seq_num: u32,
}

/// `INIT_ACK` chunk payload (`TakionMessagePayloadInitAck`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TakionInitAckPayload {
    pub tag: u32,
    pub a_rwnd: u32,
    pub outbound_streams: u16,
    pub inbound_streams: u16,
    pub initial_seq_num: u32,
    pub cookie: [u8; TAKION_COOKIE_SIZE],
}

/// Encodes a complete `INIT` datagram (33 bytes, `takion_send_message_init`).
pub fn encode_init_packet(remote_tag: u32, payload: &TakionInitPayload) -> [u8; 33] {
    let mut msg = [0u8; 1 + TAKION_MESSAGE_HEADER_SIZE + 0x10];
    msg[0] = TakionPacketType::Control as u8;
    let _ = write_message_header(
        &mut msg[1..],
        remote_tag,
        0,
        TakionChunkType::Init as u8,
        0,
        0x10,
    );
    let pl = &mut msg[1 + TAKION_MESSAGE_HEADER_SIZE..];
    pl[0..4].copy_from_slice(&payload.tag.to_be_bytes());
    pl[4..8].copy_from_slice(&payload.a_rwnd.to_be_bytes());
    pl[8..10].copy_from_slice(&payload.outbound_streams.to_be_bytes());
    pl[10..12].copy_from_slice(&payload.inbound_streams.to_be_bytes());
    pl[12..16].copy_from_slice(&payload.initial_seq_num.to_be_bytes());
    msg
}

/// Encodes a complete `COOKIE` datagram (49 bytes, `takion_send_message_cookie`).
pub fn encode_cookie_packet(remote_tag: u32, cookie: &[u8; TAKION_COOKIE_SIZE]) -> [u8; 49] {
    let mut msg = [0u8; 1 + TAKION_MESSAGE_HEADER_SIZE + TAKION_COOKIE_SIZE];
    msg[0] = TakionPacketType::Control as u8;
    let _ = write_message_header(
        &mut msg[1..],
        remote_tag,
        0,
        TakionChunkType::Cookie as u8,
        0,
        TAKION_COOKIE_SIZE,
    );
    msg[1 + TAKION_MESSAGE_HEADER_SIZE..].copy_from_slice(cookie);
    msg
}

/// Decodes an `INIT_ACK` datagram (65 bytes, `takion_recv_message_init_ack`).
pub fn decode_init_ack_packet(
    datagram: &[u8],
    expected_local_tag: u32,
    key_state: &mut KeyState,
) -> Result<TakionInitAckPayload, ProtoError> {
    const EXPECTED_LEN: usize = 1 + TAKION_MESSAGE_HEADER_SIZE + 0x10 + TAKION_COOKIE_SIZE;
    if datagram.len() < EXPECTED_LEN || datagram[0] != TakionPacketType::Control as u8 {
        return Err(ProtoError::InvalidResponse);
    }
    let msg = parse_control_message(&datagram[1..], expected_local_tag, key_state)
        .map_err(|_| ProtoError::InvalidResponse)?;
    if msg.chunk_type != TakionChunkType::InitAck as u8
        || msg.chunk_flags != 0
        || msg.payload.len() != 0x10 + TAKION_COOKIE_SIZE
    {
        return Err(ProtoError::InvalidResponse);
    }
    let pl = msg.payload;
    let mut cookie = [0u8; TAKION_COOKIE_SIZE];
    cookie.copy_from_slice(&pl[0x10..0x10 + TAKION_COOKIE_SIZE]);
    Ok(TakionInitAckPayload {
        tag: u32::from_be_bytes([pl[0], pl[1], pl[2], pl[3]]),
        a_rwnd: u32::from_be_bytes([pl[4], pl[5], pl[6], pl[7]]),
        outbound_streams: u16::from_be_bytes([pl[8], pl[9]]),
        inbound_streams: u16::from_be_bytes([pl[10], pl[11]]),
        initial_seq_num: u32::from_be_bytes([pl[12], pl[13], pl[14], pl[15]]),
        cookie,
    })
}

/// Decodes a `COOKIE_ACK` datagram (17 bytes, `takion_recv_message_cookie_ack`).
pub fn decode_cookie_ack_packet(
    datagram: &[u8],
    expected_local_tag: u32,
    key_state: &mut KeyState,
) -> Result<(), ProtoError> {
    const EXPECTED_LEN: usize = 1 + TAKION_MESSAGE_HEADER_SIZE;
    if datagram.len() < EXPECTED_LEN || datagram[0] != TakionPacketType::Control as u8 {
        return Err(ProtoError::InvalidResponse);
    }
    let msg = parse_control_message(&datagram[1..], expected_local_tag, key_state)
        .map_err(|_| ProtoError::InvalidResponse)?;
    if msg.chunk_type != TakionChunkType::CookieAck as u8
        || msg.chunk_flags != 0
        || !msg.payload.is_empty()
    {
        return Err(ProtoError::InvalidResponse);
    }
    Ok(())
}

/// Parsed Takion A/V packet (v7, v9, or v12) matching `ChiakiTakionAVPacket`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TakionAvPacket {
    pub packet_index: u16,
    pub frame_index: u16,
    pub uses_nalu_info_structs: bool,
    pub is_video: bool,
    pub is_haptics: bool,
    pub unit_index: u16,
    pub units_in_frame_total: u16,
    pub units_in_frame_fec: u16,
    pub codec: u8,
    pub word_at_0x18: u16,
    pub adaptive_stream_index: u8,
    pub byte_at_0x2c: u8,
    pub key_pos: u64,
    pub data: Vec<u8>,
}

impl TakionAvPacket {
    /// Audio unit byte size (`chiaki_takion_av_packet_audio_unit_size`).
    #[inline]
    pub const fn audio_unit_size(&self) -> u8 {
        (self.units_in_frame_fec >> 8) as u8
    }

    /// Audio source unit count (`chiaki_takion_av_packet_audio_source_units_count`).
    #[inline]
    pub const fn audio_source_units_count(&self) -> u8 {
        (self.units_in_frame_fec & 0x0f) as u8
    }

    /// Audio FEC unit count (`chiaki_takion_av_packet_audio_fec_units_count`).
    #[inline]
    pub const fn audio_fec_units_count(&self) -> u8 {
        ((self.units_in_frame_fec >> 4) & 0x0f) as u8
    }

    /// Parses a Takion v7 AV packet (`chiaki_takion_v7_av_packet_parse`).
    pub fn parse_v7(buf: &[u8]) -> Result<Self, ProtoError> {
        let (hdr, payload) = TakionV7AvHeader::parse(buf)?;
        Ok(Self {
            packet_index: hdr.packet_index,
            frame_index: hdr.frame_index,
            uses_nalu_info_structs: hdr.uses_nalu_info_structs,
            is_video: hdr.is_video,
            is_haptics: false,
            unit_index: hdr.unit_index,
            units_in_frame_total: hdr.units_in_frame_total,
            units_in_frame_fec: hdr.units_in_frame_fec,
            codec: hdr.codec,
            word_at_0x18: hdr.word_at_0x18,
            adaptive_stream_index: hdr.adaptive_stream_index,
            byte_at_0x2c: 0,
            key_pos: u64::from(hdr.key_pos),
            data: payload.to_vec(),
        })
    }

    /// Parses a Takion v9 AV packet (`chiaki_takion_v9_av_packet_parse`).
    pub fn parse_v9(buf: &[u8], key_state: &mut KeyState) -> Result<Self, ProtoError> {
        parse_av_v9_v12(false, buf, key_state)
    }

    /// Parses a Takion v12 (PS5) AV packet (`chiaki_takion_v12_av_packet_parse`).
    pub fn parse_v12(buf: &[u8], key_state: &mut KeyState) -> Result<Self, ProtoError> {
        parse_av_v9_v12(true, buf, key_state)
    }
}

fn parse_av_v9_v12(
    v12: bool,
    buf: &[u8],
    key_state: &mut KeyState,
) -> Result<TakionAvPacket, ProtoError> {
    if buf.is_empty() {
        return Err(ProtoError::BufferTooSmall);
    }
    let base_type = buf[0] & TAKION_PACKET_BASE_TYPE_MASK;
    if base_type != TakionPacketType::Video as u8 && base_type != TakionPacketType::Audio as u8 {
        return Err(ProtoError::InvalidData);
    }
    let is_video = base_type == TakionPacketType::Video as u8;
    let uses_nalu_info_structs = ((buf[0] >> 4) & 1) != 0;

    let av = &buf[1..];
    let av_header_size = if v12 {
        if is_video {
            TAKION_V12_AV_HEADER_SIZE_VIDEO
        } else {
            TAKION_V12_AV_HEADER_SIZE_AUDIO
        }
    } else if is_video {
        TAKION_V9_AV_HEADER_SIZE_VIDEO
    } else {
        TAKION_V9_AV_HEADER_SIZE_AUDIO
    };
    if av.len() < av_header_size + 1 {
        return Err(ProtoError::BufferTooSmall);
    }

    let packet_index = u16::from_be_bytes([av[0], av[1]]);
    let frame_index = u16::from_be_bytes([av[2], av[3]]);
    let dword_2 = u32::from_be_bytes([av[4], av[5], av[6], av[7]]);
    let (unit_index, units_in_frame_total, units_in_frame_fec) = if is_video {
        (
            ((dword_2 >> 0x15) & 0x7ff) as u16,
            (((dword_2 >> 0x0a) & 0x7ff) + 1) as u16,
            (dword_2 & 0x3ff) as u16,
        )
    } else {
        (
            ((dword_2 >> 0x18) & 0xff) as u16,
            (((dword_2 >> 0x10) & 0xff) + 1) as u16,
            (dword_2 & 0xffff) as u16,
        )
    };

    let codec = av[8];
    let key_pos_low = u32::from_be_bytes([av[0x0d], av[0x0e], av[0x0f], av[0x10]]);
    let key_pos = key_state.request_pos(key_pos_low, true);

    let mut cur = &av[0x11..];
    let mut word_at_0x18 = 0u16;
    let mut adaptive_stream_index = 0u8;
    let mut byte_at_0x2c = 0u8;
    let mut is_haptics = false;

    if is_video {
        word_at_0x18 = u16::from_be_bytes([cur[0], cur[1]]);
        adaptive_stream_index = cur[2] >> 5;
        cur = &cur[3..];
        byte_at_0x2c = cur[0];
    } else {
        cur = &cur[1..];
    }

    if uses_nalu_info_structs {
        if cur.len() < 3 {
            return Err(ProtoError::BufferTooSmall);
        }
        cur = &cur[3..];
    }

    if v12 && !is_video {
        if cur.is_empty() {
            return Err(ProtoError::BufferTooSmall);
        }
        is_haptics = cur[0] == 0x02;
        cur = &cur[1..];
    }

    Ok(TakionAvPacket {
        packet_index,
        frame_index,
        uses_nalu_info_structs,
        is_video,
        is_haptics,
        unit_index,
        units_in_frame_total,
        units_in_frame_fec,
        codec,
        word_at_0x18,
        adaptive_stream_index,
        byte_at_0x2c,
        key_pos,
        data: cur.to_vec(),
    })
}

/// Encrypts payload and computes GMAC for a feedback state or history datagram
/// (`takion_send_feedback_packet`, `takion.c:784-814`).
pub fn seal_feedback_packet(
    buf: &mut [u8],
    crypt: &mut GkCrypt,
    key_pos_local: &mut u64,
) -> Result<u64, ProtoError> {
    if buf.len() < 0x0c {
        return Err(ProtoError::BufferTooSmall);
    }
    let payload_size = buf.len() - 0x0c;
    let key_pos = advance_key_pos(key_pos_local, payload_size + GKCRYPT_BLOCK_SIZE)?;
    crypt.encrypt_in_place(key_pos + GKCRYPT_BLOCK_SIZE as u64, &mut buf[0x0c..]);
    buf[4..8].copy_from_slice(&(key_pos as u32).to_be_bytes());
    // The GMAC covers bytes 8..12 as built (zero in both feedback packet formats).
    let tag = crypt.gmac(key_pos, buf);
    buf[8..12].copy_from_slice(&tag);
    Ok(key_pos)
}

/// Builds and seals a feedback state UDP datagram (`chiaki_takion_send_feedback_state`).
pub fn encode_feedback_state_packet(
    version: u8,
    seq_num: u16,
    state: &FeedbackState,
    crypt: Option<&mut GkCrypt>,
    key_pos_local: &mut u64,
) -> Result<Vec<u8>, ProtoError> {
    let payload_len = if version <= 9 {
        FEEDBACK_STATE_V9_LEN
    } else {
        FEEDBACK_STATE_V12_LEN
    };
    let mut buf = vec![0u8; 0x0c + payload_len];
    buf[0] = TakionPacketType::FeedbackState as u8;
    buf[1..3].copy_from_slice(&seq_num.to_be_bytes());
    buf[3] = 0;
    if version <= 9 {
        buf[0x0c..].copy_from_slice(&format_feedback_state_v9(state));
    } else {
        buf[0x0c..].copy_from_slice(&format_feedback_state_v12(state));
    }
    if let Some(gk) = crypt {
        seal_feedback_packet(&mut buf, gk, key_pos_local)?;
    }
    Ok(buf)
}

/// Builds and seals a feedback history UDP datagram (`chiaki_takion_send_feedback_history`).
pub fn encode_feedback_history_packet(
    seq_num: u16,
    event_count: u8,
    payload: &[u8],
    crypt: Option<&mut GkCrypt>,
    key_pos_local: &mut u64,
) -> Result<Vec<u8>, ProtoError> {
    let mut buf = vec![0u8; 0x0c + payload.len()];
    buf[0] = TakionPacketType::FeedbackHistory as u8;
    buf[1..3].copy_from_slice(&seq_num.to_be_bytes());
    buf[3] = event_count.saturating_sub(1);
    buf[0x0c..].copy_from_slice(payload);
    if let Some(gk) = crypt {
        seal_feedback_packet(&mut buf, gk, key_pos_local)?;
    }
    Ok(buf)
}

/// Encrypts payload and computes GMAC for an upstream microphone audio packet in-place
/// (`chiaki_takion_send_mic_packet`, `takion.c:838-868`).
pub fn seal_mic_packet(
    buf: &mut [u8],
    ps5: bool,
    crypt: &mut GkCrypt,
    key_pos_local: &mut u64,
) -> Result<u64, ProtoError> {
    let header_len = 19 + usize::from(ps5);
    if buf.len() < header_len {
        return Err(ProtoError::BufferTooSmall);
    }
    let payload_size = buf.len() - header_len;
    let key_pos = advance_key_pos(key_pos_local, payload_size + GKCRYPT_BLOCK_SIZE)?;
    crypt.encrypt_in_place(key_pos + GKCRYPT_BLOCK_SIZE as u64, &mut buf[header_len..]);
    buf[14..18].copy_from_slice(&(key_pos as u32).to_be_bytes());
    // The GMAC covers bytes 10..14 as the caller left them (the audio sender writes zeros).
    let tag = crypt.gmac(key_pos, buf);
    buf[10..14].copy_from_slice(&tag);
    Ok(key_pos)
}

/// Configuration for [`TakionMachine`] (`ChiakiTakionConnectInfo`).
#[derive(Debug, Clone)]
pub struct TakionConfig {
    /// Takion protocol version (`7`, `9`, or `12`).
    pub protocol_version: u8,
    /// Local verification tag (`chiaki_random_32()` in C), also the initial local sequence number.
    pub tag_local: u32,
    /// Whether encryption/GMAC enforcement is enabled (`true` for the stream connection).
    pub enable_crypt: bool,
    /// Selective audio/video disable mask.
    pub disable_audio_video: DisableAudioVideo,
    /// Video AV reorder head-wait timeout in microseconds (`0` uses [`TAKION_AV_REORDER_TIMEOUT_US`]).
    pub av_reorder_timeout_us: u32,
}

impl Default for TakionConfig {
    fn default() -> Self {
        Self {
            protocol_version: 12,
            tag_local: 0x4823,
            enable_crypt: true,
            disable_audio_video: DisableAudioVideo::None,
            av_reorder_timeout_us: 0,
        }
    }
}

/// Lifecycle phase of [`TakionMachine`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TakionPhase {
    Idle,
    WaitInitAck,
    WaitCookieAck,
    Connected,
    Disconnected,
}

/// Events emitted by [`TakionMachine`] (`ChiakiTakionEvent`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TakionEvent {
    Connected,
    Disconnect,
    Data {
        data_type: TakionMessageDataType,
        payload: Vec<u8>,
    },
    DataAck {
        seq_num: u32,
    },
    Av(TakionAvPacket),
}

/// Receives Takion events synchronously, like the C callback (`ChiakiTakionCallback`): the
/// handler may send data or install crypt contexts on `takion` before the machine continues
/// (e.g. the DATA ACK for a BANG message is sent after the handler set up encryption).
pub trait TakionHandler {
    fn on_takion_event(&mut self, takion: &mut TakionMachine, event: TakionEvent);
}

/// A [`TakionHandler`] that only collects events, for callers that do not react inside the callback.
#[derive(Debug, Default)]
pub struct TakionEventQueue {
    pub events: VecDeque<TakionEvent>,
}

impl TakionHandler for TakionEventQueue {
    fn on_takion_event(&mut self, _takion: &mut TakionMachine, event: TakionEvent) {
        self.events.push_back(event);
    }
}

#[derive(Debug, Clone)]
struct DataPacketEntry {
    packet_buf: Vec<u8>,
    payload_offset: usize,
    payload_size: usize,
}

/// Sans-IO port of the Takion connection (`takion.c`): handshake, MAC checks, reliable DATA with
/// reordering and acknowledgements, and the video reorder queue with its head-of-line timeout.
///
/// Drive it with [`Self::start`], [`Self::on_datagram`], [`Self::on_timeout`] (at
/// [`Self::next_timeout_us`]) and [`Self::poll_resends`]; send what [`Self::poll_transmit`] returns.
pub struct TakionMachine {
    version: u8,
    av_reorder_timeout_us: u32,
    disable_audio_video: DisableAudioVideo,
    enable_crypt: bool,
    phase: TakionPhase,

    tag_local: u32,
    tag_remote: u32,
    seq_num_local: u32,
    a_rwnd: u32,

    handshake_tries: u32,
    /// The pending handshake `recv` ends here (C waits `timeout_ms` from each call).
    handshake_deadline_us: u64,
    handshake_cookie: [u8; TAKION_COOKIE_SIZE],
    /// After a repeated INIT_ACK the cookie ack is awaited once more (`takion.c:1664`).
    handshake_second_recv: bool,

    gkcrypt_local: Option<GkCrypt>,
    key_pos_local: u64,
    gkcrypt_remote: Option<GkCrypt>,
    key_state: KeyState,
    crypt_available: bool,

    postponed_packets: Option<Vec<Vec<u8>>>,
    data_queue: Option<ReorderQueue<Seq32, DataPacketEntry>>,
    video_queue: Option<ReorderQueue<Seq16, TakionAvPacket>>,
    /// Monotonic microseconds when the missing video head started being waited for; `0` = not waiting.
    video_head_wait_start_us: i64,
    video_head_wait_seq_num: u64,
    send_buffer: TakionSendBuffer,
    send_buffer_active: bool,
    /// When the C send buffer thread next wakes for resends: it sleeps without a timeout while the
    /// buffer is empty, wakes when the first packet is pushed and then every 100 ms while packets
    /// remain (`takionsendbuffer.c`).
    resend_wake_us: Option<u64>,
    /// When the receive loop's `select` times out for the video reorder head wait.
    av_wake_us: Option<u64>,

    tx_queue: VecDeque<Vec<u8>>,
}

impl TakionMachine {
    /// Creates a new sans-IO Takion state machine in [`TakionPhase::Idle`].
    pub fn new(config: TakionConfig) -> Result<Self, ProtoError> {
        if !matches!(config.protocol_version, 7 | 9 | 12) {
            return Err(ProtoError::InvalidData);
        }
        let av_reorder_timeout_us = if config.av_reorder_timeout_us == 0 {
            TAKION_AV_REORDER_TIMEOUT_US
        } else {
            config.av_reorder_timeout_us
        };
        Ok(Self {
            version: config.protocol_version,
            av_reorder_timeout_us,
            disable_audio_video: config.disable_audio_video,
            enable_crypt: config.enable_crypt,
            phase: TakionPhase::Idle,
            tag_local: config.tag_local,
            tag_remote: 0,
            seq_num_local: config.tag_local,
            a_rwnd: TAKION_A_RWND,
            handshake_tries: 0,
            handshake_deadline_us: 0,
            handshake_cookie: [0u8; TAKION_COOKIE_SIZE],
            handshake_second_recv: false,
            gkcrypt_local: None,
            key_pos_local: 0,
            gkcrypt_remote: None,
            key_state: KeyState::new(),
            crypt_available: false,
            postponed_packets: None,
            data_queue: None,
            video_queue: None,
            video_head_wait_start_us: 0,
            video_head_wait_seq_num: 0,
            send_buffer: TakionSendBuffer::new(TAKION_SEND_BUFFER_SIZE),
            send_buffer_active: false,
            resend_wake_us: None,
            av_wake_us: None,
            tx_queue: VecDeque::new(),
        })
    }

    #[inline]
    pub const fn phase(&self) -> TakionPhase {
        self.phase
    }

    #[inline]
    pub const fn version(&self) -> u8 {
        self.version
    }

    #[inline]
    pub const fn tag_local(&self) -> u32 {
        self.tag_local
    }

    #[inline]
    pub const fn tag_remote(&self) -> u32 {
        self.tag_remote
    }

    #[inline]
    pub const fn seq_num_local(&self) -> u32 {
        self.seq_num_local
    }

    #[inline]
    pub const fn key_pos_local(&self) -> u64 {
        self.key_pos_local
    }

    #[inline]
    pub const fn key_state(&self) -> &KeyState {
        &self.key_state
    }

    #[inline]
    pub const fn has_crypt(&self) -> bool {
        self.gkcrypt_local.is_some() && self.gkcrypt_remote.is_some()
    }

    /// Packets waiting for an acknowledgement.
    #[inline]
    pub const fn send_buffer(&self) -> &TakionSendBuffer {
        &self.send_buffer
    }

    /// Pops the next outbound UDP datagram to send to the peer.
    pub fn poll_transmit(&mut self) -> Option<Vec<u8>> {
        self.tx_queue.pop_front()
    }

    /// Starts the handshake by queuing the first `INIT` datagram.
    pub fn start(&mut self, now_us: u64) {
        if self.phase != TakionPhase::Idle {
            return;
        }
        self.phase = TakionPhase::WaitInitAck;
        self.handshake_tries = 1;
        self.handshake_deadline_us = now_us + TAKION_CONNECT_TRY_TIMEOUT_MS * 1000;
        self.queue_init();
    }

    fn queue_init(&mut self) {
        let init = TakionInitPayload {
            tag: self.tag_local,
            a_rwnd: TAKION_A_RWND,
            outbound_streams: TAKION_OUTBOUND_STREAMS,
            inbound_streams: TAKION_INBOUND_STREAMS,
            initial_seq_num: self.seq_num_local,
        };
        let pkt = encode_init_packet(self.tag_remote, &init);
        self.tx_queue.push_back(pkt.to_vec());
    }

    fn queue_cookie(&mut self) {
        let pkt = encode_cookie_packet(self.tag_remote, &self.handshake_cookie);
        self.tx_queue.push_back(pkt.to_vec());
    }

    /// Installs the local and remote [`GkCrypt`] contexts (`chiaki_takion_set_crypt`).
    ///
    /// As in C, queued control packets are re-checked and postponed AV packets are handled at the
    /// start of the next [`Self::on_datagram`] / [`Self::on_timeout`] (the receive loop's top).
    pub fn set_crypt(&mut self, local: GkCrypt, remote: GkCrypt) {
        self.gkcrypt_local = Some(local);
        self.gkcrypt_remote = Some(remote);
    }

    /// Decrypts an AV payload with the remote context at `key_pos + 16`
    /// (`stream_connection_takion_av`).
    pub fn decrypt_av_payload(&self, key_pos: u64, payload: &mut [u8]) -> Result<(), ProtoError> {
        let Some(gk) = &self.gkcrypt_remote else {
            return Err(ProtoError::InvalidData);
        };
        gk.decrypt_in_place(key_pos + GKCRYPT_BLOCK_SIZE as u64, payload);
        Ok(())
    }

    /// Feeds one received UDP datagram.
    pub fn on_datagram(&mut self, datagram: &[u8], now_us: u64, handler: &mut dyn TakionHandler) {
        match self.phase {
            TakionPhase::Idle | TakionPhase::Disconnected => {}
            TakionPhase::WaitInitAck => {
                // The C receive buffer holds exactly one INIT_ACK; longer datagrams are cut.
                let dg = &datagram[..datagram
                    .len()
                    .min(1 + TAKION_MESSAGE_HEADER_SIZE + 0x10 + TAKION_COOKIE_SIZE)];
                match decode_init_ack_packet(dg, self.tag_local, &mut self.key_state) {
                    Ok(init_ack) => {
                        if init_ack.tag == 0 {
                            self.fail_handshake(handler);
                            return;
                        }
                        self.tag_remote = init_ack.tag;
                        if init_ack.outbound_streams == 0
                            || init_ack.inbound_streams == 0
                            || init_ack.outbound_streams > TAKION_INBOUND_STREAMS
                            || init_ack.inbound_streams < TAKION_OUTBOUND_STREAMS
                        {
                            self.fail_handshake(handler);
                            return;
                        }
                        self.handshake_cookie = init_ack.cookie;
                        self.handshake_tries = 1;
                        self.handshake_second_recv = false;
                        self.handshake_deadline_us = now_us + TAKION_CONNECT_TRY_TIMEOUT_MS * 1000;
                        self.phase = TakionPhase::WaitCookieAck;
                        self.queue_cookie();
                    }
                    Err(_) => self.handshake_try_failed(now_us, handler),
                }
            }
            TakionPhase::WaitCookieAck => {
                let dg = &datagram[..datagram.len().min(1 + TAKION_MESSAGE_HEADER_SIZE)];
                if !self.handshake_second_recv
                    && dg.len() > 0x0d
                    && dg[0x0d] == TakionChunkType::InitAck as u8
                {
                    // A repeated INIT_ACK: wait once more for the cookie ack.
                    self.handshake_second_recv = true;
                    self.handshake_deadline_us = now_us + TAKION_EXPECT_TIMEOUT_MS * 1000;
                    return;
                }
                if decode_cookie_ack_packet(dg, self.tag_local, &mut self.key_state).is_ok() {
                    self.on_handshake_done(now_us, handler);
                } else {
                    self.handshake_try_failed(now_us, handler);
                }
            }
            TakionPhase::Connected => {
                if datagram.is_empty() {
                    // recv() returning 0 ends the C receive loop.
                    self.close(handler);
                    return;
                }
                self.handle_packet(datagram.to_vec(), now_us, handler);
                self.loop_bottom(now_us, handler);
            }
        }
    }

    /// Handles a receive timeout at `now_us`: handshake retries, or the video reorder timeout.
    pub fn on_timeout(&mut self, now_us: u64, handler: &mut dyn TakionHandler) {
        match self.phase {
            TakionPhase::Idle | TakionPhase::Disconnected => {}
            TakionPhase::WaitInitAck | TakionPhase::WaitCookieAck => {
                if now_us >= self.handshake_deadline_us {
                    self.handshake_try_failed(now_us, handler);
                }
            }
            TakionPhase::Connected => {
                // `takion_recv` timed out: flush with timeout, then back to the loop's top.
                self.flush_video_queue_with_timeout(now_us, handler);
                self.loop_bottom(now_us, handler);
            }
        }
    }

    /// Retransmits unacknowledged DATA packets (`takion_send_buffer_resend`) right now, regardless of
    /// the send buffer thread's schedule.
    pub fn poll_resends(&mut self, now_ms: u64) {
        if !self.send_buffer_active {
            return;
        }
        let (resends, _given_up) = self.send_buffer.poll_resends(now_ms);
        self.tx_queue.extend(resends);
    }

    /// The send buffer thread's wake-up (`takion_send_buffer_thread_func`): resends what is overdue
    /// once its 100 ms wait ends at [`Self::next_resend_us`].
    pub fn on_resend_timer(&mut self, now_us: u64) {
        let Some(wake) = self.resend_wake_us else {
            return;
        };
        if now_us < wake || !self.send_buffer_active {
            return;
        }
        self.poll_resends(now_us / 1000);
        self.resend_wake_us = if self.send_buffer.is_empty() {
            None
        } else {
            Some(now_us + TAKION_DATA_RESEND_WAKEUP_TIMEOUT_MS * 1000)
        };
    }

    /// [`Self::on_timeout`] and [`Self::on_resend_timer`] when due.
    pub fn on_tick(&mut self, now_us: u64, handler: &mut dyn TakionHandler) {
        if self.next_timeout_us().is_some_and(|t| now_us >= t) {
            self.on_timeout(now_us, handler);
        }
        self.on_resend_timer(now_us);
    }

    /// When [`Self::on_timeout`] has work to do: the end of the handshake `recv`, or of the receive
    /// loop's `select` while a missing video packet is waited for. C waits whole milliseconds
    /// (rounded up) from the loop's last pass; landing exactly on the reorder deadline it spins
    /// until 1 us later, when the head finally counts as overdue.
    pub fn next_timeout_us(&self) -> Option<u64> {
        match self.phase {
            TakionPhase::Idle | TakionPhase::Disconnected => None,
            TakionPhase::WaitInitAck | TakionPhase::WaitCookieAck => Some(self.handshake_deadline_us),
            TakionPhase::Connected => self.av_wake_us,
        }
    }

    /// When the send buffer thread next wakes up to resend.
    pub fn next_resend_us(&self) -> Option<u64> {
        if self.send_buffer_active {
            self.resend_wake_us
        } else {
            None
        }
    }

    /// The earliest time (ms) a buffered DATA packet may be resent.
    pub fn next_resend_ms(&self) -> Option<u64> {
        if self.send_buffer_active {
            self.send_buffer.next_resend_deadline_ms()
        } else {
            None
        }
    }

    /// Ends the connection and reports [`TakionEvent::Disconnect`] (`chiaki_takion_close`).
    ///
    /// During the handshake the stopped `recv` counts as a failed try, so C sends the INIT (or
    /// COOKIE) again until its tries are used up before the thread ends.
    pub fn close(&mut self, handler: &mut dyn TakionHandler) {
        if self.phase == TakionPhase::Disconnected {
            return;
        }
        if matches!(
            self.phase,
            TakionPhase::WaitInitAck | TakionPhase::WaitCookieAck
        ) {
            while self.handshake_tries < TAKION_MAX_CONNECT_RESEND_TRIES {
                self.handshake_tries += 1;
                if self.phase == TakionPhase::WaitInitAck {
                    self.queue_init();
                } else {
                    self.queue_cookie();
                }
            }
            self.fail_handshake(handler);
            return;
        }
        self.phase = TakionPhase::Disconnected;
        self.send_buffer_active = false;
        self.resend_wake_us = None;
        self.av_wake_us = None;
        self.video_queue = None;
        self.data_queue = None;
        handler.on_takion_event(self, TakionEvent::Disconnect);
    }

    fn fail_handshake(&mut self, handler: &mut dyn TakionHandler) {
        self.phase = TakionPhase::Disconnected;
        handler.on_takion_event(self, TakionEvent::Disconnect);
    }

    /// One handshake try failed (timeout or unexpected packet): send again or give up.
    fn handshake_try_failed(&mut self, now_us: u64, handler: &mut dyn TakionHandler) {
        if self.handshake_tries >= TAKION_MAX_CONNECT_RESEND_TRIES {
            self.fail_handshake(handler);
            return;
        }
        self.handshake_tries += 1;
        self.handshake_second_recv = false;
        self.handshake_deadline_us = now_us + TAKION_CONNECT_TRY_TIMEOUT_MS * 1000;
        if self.phase == TakionPhase::WaitInitAck {
            self.queue_init();
        } else {
            self.queue_cookie();
        }
    }

    fn on_handshake_done(&mut self, now_us: u64, handler: &mut dyn TakionHandler) {
        self.data_queue = Some(ReorderQueue::new(
            TAKION_REORDER_QUEUE_SIZE_EXP,
            u64::from(self.tag_remote),
        ));
        self.send_buffer = TakionSendBuffer::new(TAKION_SEND_BUFFER_SIZE);
        self.send_buffer_active = true;
        self.resend_wake_us = None;
        self.phase = TakionPhase::Connected;
        handler.on_takion_event(self, TakionEvent::Connected);
        self.crypt_available = self.gkcrypt_remote.is_some();
        self.loop_bottom(now_us, handler);
    }

    /// What the C receive loop does after each packet or timeout before it waits again: the loop's
    /// top (crypt checks, postponed packets), then the video reorder head wait, flushing at once
    /// when it is overdue (`takion_av_queues_next_timeout_ms` returning 0).
    fn loop_bottom(&mut self, now_us: u64, handler: &mut dyn TakionHandler) {
        loop {
            if self.phase != TakionPhase::Connected {
                self.av_wake_us = None;
                return;
            }
            self.loop_top(now_us, handler);
            if self.video_queue.is_none() || self.video_head_wait_start_us == 0 {
                self.av_wake_us = None;
                return;
            }
            let deadline =
                self.video_head_wait_start_us as u64 + u64::from(self.av_reorder_timeout_us);
            let remaining = deadline as i64 - now_us as i64;
            if remaining > 0 {
                let mut wake = now_us + (remaining as u64).div_ceil(1000) * 1000;
                if wake == deadline {
                    // Waking exactly on the deadline the head is not overdue yet: C spins 1 us.
                    wake += 1;
                }
                self.av_wake_us = Some(wake);
                return;
            }
            if remaining == 0 {
                self.av_wake_us = Some(now_us + 1);
                return;
            }
            self.flush_video_queue_with_timeout(now_us, handler);
        }
    }

    /// The top of the C receive loop (`takion.c:1163-1200`).
    fn loop_top(&mut self, now_us: u64, handler: &mut dyn TakionHandler) {
        if self.enable_crypt && !self.crypt_available && self.gkcrypt_remote.is_some() {
            self.crypt_available = true;
            if let Some(mut queue) = self.data_queue.take() {
                let mut i = 0u64;
                while i < queue.count() {
                    let valid = match queue.peek_mut(i) {
                        Some((_, entry)) if !entry.packet_buf.is_empty() => {
                            let mut buf = core::mem::take(&mut entry.packet_buf);
                            let ok = self.verify_packet_mac(&mut buf).is_ok();
                            if let Some((_, entry)) = queue.peek_mut(i) {
                                entry.packet_buf = buf;
                            }
                            ok
                        }
                        _ => true,
                    };
                    if !valid {
                        queue.drop_at(i);
                    }
                    i += 1;
                }
                self.data_queue = Some(queue);
            }
        }

        if self.postponed_packets.is_some() && self.gkcrypt_remote.is_some() {
            let postponed = self.postponed_packets.take().unwrap_or_default();
            for pkt in postponed {
                self.handle_packet(pkt, now_us, handler);
            }
        }
    }

    /// `takion_handle_packet_mac`: checks the GMAC once the remote context exists.
    fn verify_packet_mac(&mut self, buf: &mut [u8]) -> Result<(), ProtoError> {
        if self.gkcrypt_remote.is_none() {
            return Ok(());
        }
        let key_pos = read_packet_key_pos(buf, &mut self.key_state)?;
        let (expected, got) = compute_packet_mac(self.gkcrypt_remote.as_mut(), buf, key_pos)?;
        if expected != got {
            return Err(ProtoError::InvalidMac);
        }
        self.key_state.commit(key_pos);
        Ok(())
    }

    /// `takion_handle_packet`.
    fn handle_packet(&mut self, mut buf: Vec<u8>, now_us: u64, handler: &mut dyn TakionHandler) {
        if buf.is_empty() || self.verify_packet_mac(&mut buf).is_err() {
            return;
        }
        match TakionPacketType::from_byte(buf[0]) {
            Some(TakionPacketType::Control) => self.handle_control_packet(buf, handler),
            Some(TakionPacketType::Video) | Some(TakionPacketType::Audio) => {
                if self.enable_crypt && self.gkcrypt_remote.is_none() {
                    let postponed = self.postponed_packets.get_or_insert_with(Vec::new);
                    if postponed.len() < TAKION_POSTPONE_PACKETS_SIZE {
                        postponed.push(buf);
                    }
                } else {
                    self.handle_av_packet(&buf, now_us, handler);
                }
            }
            _ => {}
        }
    }

    fn handle_control_packet(&mut self, buf: Vec<u8>, handler: &mut dyn TakionHandler) {
        let (chunk_type, payload_len) =
            match parse_control_message(&buf[1..], self.tag_local, &mut self.key_state) {
                Ok(m) => (m.chunk_type, m.payload.len()),
                Err(_) => return,
            };
        let payload_offset = 1 + TAKION_MESSAGE_HEADER_SIZE;

        match TakionChunkType::from_raw(chunk_type) {
            Some(TakionChunkType::Data) => {
                if payload_len < 9 {
                    return;
                }
                let p = &buf[payload_offset..];
                let seq_num = u32::from_be_bytes([p[0], p[1], p[2], p[3]]);
                let entry = DataPacketEntry {
                    packet_buf: buf,
                    payload_offset,
                    payload_size: payload_len,
                };
                if let Some(queue) = &mut self.data_queue {
                    queue.push(u64::from(seq_num), entry);
                }
                self.flush_data_queue(handler);
            }
            Some(TakionChunkType::DataAck) => {
                let ack = buf[payload_offset..payload_offset + payload_len].to_vec();
                self.handle_data_ack(&ack, handler);
            }
            _ => {}
        }
    }

    /// `takion_flush_data_queue`: delivers in-order DATA and acknowledges the last one.
    fn flush_data_queue(&mut self, handler: &mut dyn TakionHandler) {
        let mut last_seq: Option<u32> = None;
        loop {
            let pulled = self.data_queue.as_mut().and_then(|q| q.pull());
            let Some((seq_num, entry)) = pulled else {
                break;
            };
            last_seq = Some(seq_num as u32);
            if entry.payload_size < 9 {
                continue;
            }
            let payload =
                &entry.packet_buf[entry.payload_offset..entry.payload_offset + entry.payload_size];
            if let Some(data_type) = TakionMessageDataType::from_raw(payload[8]) {
                let event = TakionEvent::Data {
                    data_type,
                    payload: payload[9..].to_vec(),
                };
                handler.on_takion_event(self, event);
            }
        }
        if let Some(seq_num) = last_seq {
            let _ = self.send_message_data_ack(seq_num);
        }
    }

    fn handle_data_ack(&mut self, buf: &[u8], handler: &mut dyn TakionHandler) {
        if buf.len() != 0x0c {
            return;
        }
        let cumulative_seq_num = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]);
        let gap_ack_blocks_count = usize::from(u16::from_be_bytes([buf[8], buf[9]]));
        if buf.len() != gap_ack_blocks_count * 4 + 0x0c {
            return;
        }
        let acked = self.send_buffer.ack(cumulative_seq_num);
        for seq_num in acked {
            handler.on_takion_event(self, TakionEvent::DataAck { seq_num });
        }
    }

    /// `takion_handle_packet_av`.
    fn handle_av_packet(&mut self, buf: &[u8], now_us: u64, handler: &mut dyn TakionHandler) {
        let is_video = (buf[0] & TAKION_PACKET_BASE_TYPE_MASK) == TakionPacketType::Video as u8;
        if is_video && self.disable_audio_video.video_disabled() {
            return;
        }
        let packet = match self.version {
            7 => TakionAvPacket::parse_v7(buf),
            9 => TakionAvPacket::parse_v9(buf, &mut self.key_state),
            _ => TakionAvPacket::parse_v12(buf, &mut self.key_state),
        };
        let Ok(packet) = packet else {
            return;
        };
        if !is_video && self.disable_audio_video.audio_disabled() && !packet.is_haptics {
            return;
        }
        if !is_video {
            handler.on_takion_event(self, TakionEvent::Av(packet));
            return;
        }

        if self.video_queue.is_none() {
            let mut queue_begin = packet.packet_index;
            if packet.unit_index > 0 {
                queue_begin = packet.packet_index.wrapping_sub(packet.unit_index);
            }
            let mut q = ReorderQueue::new(
                TAKION_AV_VIDEO_REORDER_QUEUE_SIZE_EXP,
                u64::from(queue_begin),
            );
            q.set_drop_strategy(DropStrategy::Begin);
            self.video_queue = Some(q);
            self.video_head_wait_start_us = 0;
            self.video_head_wait_seq_num = u64::from(queue_begin);
        }
        if let Some(q) = &mut self.video_queue {
            let idx = u64::from(packet.packet_index);
            q.push(idx, packet);
        }
        self.flush_video_queue_with_timeout(now_us, handler);
    }

    /// `takion_av_queue_flush_with_timeout`.
    fn flush_video_queue_with_timeout(&mut self, now_us: u64, handler: &mut dyn TakionHandler) {
        if self.video_queue.is_none() {
            return;
        }
        let now = now_us as i64;
        let mut made_progress = true;
        while made_progress {
            made_progress = false;
            loop {
                let pulled = self.video_queue.as_mut().and_then(|q| q.pull());
                let Some((_, pkt)) = pulled else {
                    break;
                };
                made_progress = true;
                handler.on_takion_event(self, TakionEvent::Av(pkt));
            }
            if made_progress {
                self.video_head_wait_start_us = 0;
            }
            let Some(queue) = self.video_queue.as_mut() else {
                return;
            };
            if queue.is_empty() {
                break;
            }

            let begin = queue.begin();
            if self.video_head_wait_start_us != 0 && begin != self.video_head_wait_seq_num {
                if Seq16::gt(begin, self.video_head_wait_seq_num) {
                    // The missing head moved on within the same loss burst: same budget.
                    self.video_head_wait_seq_num = begin;
                } else {
                    self.video_head_wait_start_us = now;
                    self.video_head_wait_seq_num = begin;
                    break;
                }
            }

            if self.video_head_wait_start_us == 0 {
                self.video_head_wait_start_us = now;
                self.video_head_wait_seq_num = begin;
                break;
            }

            if now.wrapping_sub(self.video_head_wait_start_us)
                <= i64::from(self.av_reorder_timeout_us)
            {
                break;
            }

            // Timeout: skip straight to the first buffered packet.
            if queue.skip_missing_head() == 0 {
                break;
            }
            self.video_head_wait_start_us = 0;
            made_progress = true;
        }
    }

    fn advance_local_key_pos(&mut self, data_size: usize) -> Result<u64, ProtoError> {
        if self.gkcrypt_local.is_some() {
            advance_key_pos(&mut self.key_pos_local, data_size)
        } else {
            Ok(0)
        }
    }

    /// `chiaki_takion_send`: MAC (zero without crypt) and queue for sending.
    fn sign_and_queue(&mut self, mut buf: Vec<u8>, key_pos: u64) -> Result<Vec<u8>, ProtoError> {
        compute_packet_mac(self.gkcrypt_local.as_mut(), &mut buf, key_pos)?;
        self.queue_tx(buf.clone())?;
        Ok(buf)
    }

    /// Queues a datagram unless the connection is closed (C closes the socket then).
    fn queue_tx(&mut self, buf: Vec<u8>) -> Result<(), ProtoError> {
        if self.phase == TakionPhase::Disconnected {
            return Err(ProtoError::Disconnected);
        }
        self.tx_queue.push_back(buf);
        Ok(())
    }

    fn send_data_chunk(
        &mut self,
        chunk_flags: u8,
        channel: u16,
        payload: &[u8],
        cont: bool,
        now_us: u64,
    ) -> Result<u32, ProtoError> {
        let header_add = if cont { 8 } else { 9 };
        let key_pos = self.advance_local_key_pos(payload.len())?;
        let mut pkt = vec![0u8; 1 + TAKION_MESSAGE_HEADER_SIZE + header_add + payload.len()];
        pkt[0] = TakionPacketType::Control as u8;
        write_message_header(
            &mut pkt[1..],
            self.tag_remote,
            key_pos,
            TakionChunkType::Data as u8,
            chunk_flags,
            header_add + payload.len(),
        )?;
        let seq_num = self.seq_num_local;
        self.seq_num_local = self.seq_num_local.wrapping_add(1);
        let pl = &mut pkt[1 + TAKION_MESSAGE_HEADER_SIZE..];
        pl[0..4].copy_from_slice(&seq_num.to_be_bytes());
        pl[4..6].copy_from_slice(&channel.to_be_bytes());
        pl[header_add..].copy_from_slice(payload);

        let signed = self.sign_and_queue(pkt, key_pos)?;
        // As in C the packet is sent first; it is only kept for resending while connected.
        if !self.send_buffer_active {
            return Err(ProtoError::Disconnected);
        }
        let was_empty = self.send_buffer.is_empty();
        self.send_buffer.push(seq_num, signed, now_us / 1000)?;
        if was_empty && self.resend_wake_us.is_none() {
            // The first packet wakes the sleeping send buffer thread: nothing is overdue yet, so it
            // only starts its 100 ms timer.
            self.resend_wake_us = Some(now_us + TAKION_DATA_RESEND_WAKEUP_TIMEOUT_MS * 1000);
        }
        Ok(seq_num)
    }

    /// Sends a reliable `DATA` chunk (`chiaki_takion_send_message_data`) and returns its sequence number.
    pub fn send_message_data(
        &mut self,
        chunk_flags: u8,
        channel: u16,
        payload: &[u8],
        now_ms: u64,
    ) -> Result<u32, ProtoError> {
        self.send_data_chunk(chunk_flags, channel, payload, false, now_ms * 1000)
    }

    /// [`Self::send_message_data`] with a microsecond clock (the resend timer starts from it).
    pub fn send_message_data_us(
        &mut self,
        chunk_flags: u8,
        channel: u16,
        payload: &[u8],
        now_us: u64,
    ) -> Result<u32, ProtoError> {
        self.send_data_chunk(chunk_flags, channel, payload, false, now_us)
    }

    /// Sends a continuation `DATA` fragment without the data type byte
    /// (`chiaki_takion_send_message_data_cont`).
    pub fn send_message_data_cont(
        &mut self,
        chunk_flags: u8,
        channel: u16,
        payload: &[u8],
        now_ms: u64,
    ) -> Result<u32, ProtoError> {
        self.send_data_chunk(chunk_flags, channel, payload, true, now_ms * 1000)
    }

    /// [`Self::send_message_data_cont`] with a microsecond clock.
    pub fn send_message_data_cont_us(
        &mut self,
        chunk_flags: u8,
        channel: u16,
        payload: &[u8],
        now_us: u64,
    ) -> Result<u32, ProtoError> {
        self.send_data_chunk(chunk_flags, channel, payload, true, now_us)
    }

    /// Acknowledges DATA up to `seq_num` (`chiaki_takion_send_message_data_ack`; sent automatically
    /// for received DATA).
    pub fn send_message_data_ack(&mut self, seq_num: u32) -> Result<(), ProtoError> {
        const BUF_SIZE: usize = 1 + TAKION_MESSAGE_HEADER_SIZE + 0x0c;
        let key_pos = self.advance_local_key_pos(BUF_SIZE)?;
        let mut pkt = vec![0u8; BUF_SIZE];
        pkt[0] = TakionPacketType::Control as u8;
        write_message_header(
            &mut pkt[1..],
            self.tag_remote,
            key_pos,
            TakionChunkType::DataAck as u8,
            0,
            0x0c,
        )?;
        let ack = &mut pkt[1 + TAKION_MESSAGE_HEADER_SIZE..];
        ack[0..4].copy_from_slice(&seq_num.to_be_bytes());
        ack[4..8].copy_from_slice(&self.a_rwnd.to_be_bytes());
        self.sign_and_queue(pkt, key_pos)?;
        Ok(())
    }

    /// Sends a congestion report (`chiaki_takion_send_congestion`).
    pub fn send_congestion(&mut self, packet: &TakionCongestionPacket) -> Result<(), ProtoError> {
        let key_pos = self.advance_local_key_pos(TAKION_CONGESTION_PACKET_SIZE)?;
        let pkt = format_congestion_packet(packet, key_pos).to_vec();
        self.sign_and_queue(pkt, key_pos)?;
        Ok(())
    }

    /// Sends a feedback state datagram (`chiaki_takion_send_feedback_state`).
    pub fn send_feedback_state(
        &mut self,
        seq_num: u16,
        state: &FeedbackState,
    ) -> Result<(), ProtoError> {
        let pkt = encode_feedback_state_packet(
            self.version,
            seq_num,
            state,
            self.gkcrypt_local.as_mut(),
            &mut self.key_pos_local,
        )?;
        self.queue_tx(pkt)
    }

    /// Sends a feedback history datagram (`chiaki_takion_send_feedback_history`).
    pub fn send_feedback_history(
        &mut self,
        seq_num: u16,
        event_count: u8,
        payload: &[u8],
    ) -> Result<(), ProtoError> {
        let pkt = encode_feedback_history_packet(
            seq_num,
            event_count,
            payload,
            self.gkcrypt_local.as_mut(),
            &mut self.key_pos_local,
        )?;
        self.queue_tx(pkt)
    }

    /// Seals and sends a microphone audio packet (`chiaki_takion_send_mic_packet`).
    pub fn send_mic_packet(&mut self, mut buf: Vec<u8>, ps5: bool) -> Result<(), ProtoError> {
        if let Some(gk) = self.gkcrypt_local.as_mut() {
            seal_mic_packet(&mut buf, ps5, gk, &mut self.key_pos_local)?;
        }
        self.queue_tx(buf)
    }

    /// Queues a raw datagram (`chiaki_takion_send_raw`).
    pub fn send_raw(&mut self, buf: Vec<u8>) -> Result<(), ProtoError> {
        self.queue_tx(buf)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_fake_init_ack(local_tag: u32, remote_tag: u32, cookie: [u8; 32]) -> Vec<u8> {
        let mut msg = vec![0u8; 1 + TAKION_MESSAGE_HEADER_SIZE + 0x10 + TAKION_COOKIE_SIZE];
        msg[0] = TakionPacketType::Control as u8;
        write_message_header(
            &mut msg[1..],
            local_tag,
            0,
            TakionChunkType::InitAck as u8,
            0,
            0x10 + TAKION_COOKIE_SIZE,
        )
        .unwrap();
        let pl = &mut msg[1 + TAKION_MESSAGE_HEADER_SIZE..];
        pl[0..4].copy_from_slice(&remote_tag.to_be_bytes());
        pl[4..8].copy_from_slice(&TAKION_A_RWND.to_be_bytes());
        pl[8..10].copy_from_slice(&TAKION_OUTBOUND_STREAMS.to_be_bytes());
        pl[10..12].copy_from_slice(&TAKION_INBOUND_STREAMS.to_be_bytes());
        pl[12..16].copy_from_slice(&remote_tag.to_be_bytes());
        pl[0x10..].copy_from_slice(&cookie);
        msg
    }

    fn build_fake_cookie_ack(local_tag: u32) -> Vec<u8> {
        let mut msg = vec![0u8; 1 + TAKION_MESSAGE_HEADER_SIZE];
        msg[0] = TakionPacketType::Control as u8;
        write_message_header(
            &mut msg[1..],
            local_tag,
            0,
            TakionChunkType::CookieAck as u8,
            0,
            0,
        )
        .unwrap();
        msg
    }

    #[test]
    fn takion_handshake_and_data_roundtrip() {
        let mut takion = TakionMachine::new(TakionConfig {
            protocol_version: 12,
            tag_local: 0x1122_3344,
            enable_crypt: true,
            ..Default::default()
        })
        .unwrap();
        let mut events = TakionEventQueue::default();

        takion.start(1_000_000);
        assert_eq!(takion.phase(), TakionPhase::WaitInitAck);
        assert_eq!(takion.poll_transmit().unwrap().len(), 33);

        // A wrong packet costs one try and sends INIT again, as in C.
        takion.on_datagram(&[0u8; 5], 1_010_000, &mut events);
        assert_eq!(takion.poll_transmit().unwrap().len(), 33);

        let cookie = [0x5a; 32];
        takion.on_datagram(
            &build_fake_init_ack(0x1122_3344, 0x5566_7788, cookie),
            1_050_000,
            &mut events,
        );
        assert_eq!(takion.phase(), TakionPhase::WaitCookieAck);
        let cookie_pkt = takion.poll_transmit().unwrap();
        assert_eq!(cookie_pkt.len(), 49);
        assert_eq!(&cookie_pkt[17..], &cookie);

        takion.on_datagram(&build_fake_cookie_ack(0x1122_3344), 1_100_000, &mut events);
        assert_eq!(takion.phase(), TakionPhase::Connected);
        assert_eq!(events.events.pop_front(), Some(TakionEvent::Connected));

        let seq = takion.send_message_data(1, 1, b"hello", 1100).unwrap();
        assert_eq!(seq, 0x1122_3344);
        assert!(takion.poll_transmit().is_some());

        let mut sack = vec![0u8; 1 + TAKION_MESSAGE_HEADER_SIZE + 0x0c];
        sack[0] = TakionPacketType::Control as u8;
        write_message_header(
            &mut sack[1..],
            0x1122_3344,
            0,
            TakionChunkType::DataAck as u8,
            0,
            0x0c,
        )
        .unwrap();
        sack[17..21].copy_from_slice(&seq.to_be_bytes());
        takion.on_datagram(&sack, 1_120_000, &mut events);
        assert_eq!(
            events.events.pop_front(),
            Some(TakionEvent::DataAck { seq_num: seq })
        );
    }

    #[test]
    fn handshake_gives_up_after_three_tries() {
        let mut takion = TakionMachine::new(TakionConfig::default()).unwrap();
        let mut events = TakionEventQueue::default();
        takion.start(0);
        for i in 1..=2u64 {
            takion.on_timeout(i * 2_000_000, &mut events);
            assert!(takion.poll_transmit().is_some());
        }
        takion.on_timeout(6_000_000, &mut events);
        assert_eq!(takion.phase(), TakionPhase::Disconnected);
        assert_eq!(events.events.pop_front(), Some(TakionEvent::Disconnect));
    }
}
