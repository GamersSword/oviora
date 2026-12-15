//! Pure Rust PS4/PS5 Remote Play protocol:
//! - [`discovery`]: PS4/PS5 discovery (`SRCH`) & wakeup (`WAKEUP`) packet codecs, sans-IO host tracker,
//!   and an optional thin `tokio` UDP client (`tokio-udp` feature).
//! - [`regist`]: PS4/PS5 local & PSN registration request formatting, key derivation, and response parsing.
//! - [`rpcrypt`]: PS4 (<10.0), PS4 (>=10.0), and PS5 session/registration cryptography (`rpcrypt`) plus
//!   stream CTR cipher and 16-byte-IV GMAC helpers (`rpcrypt::gkcrypt`).
//! - [`http`]: Minimal HTTP/1.1 header framing and parser matching the console wire format.
//! - [`ecdh`]: secp256k1 ECDH key agreement and HMAC-SHA256 public-key authentication.
//! - [`launchspec`]: LaunchSpec JSON formatting and encrypted Base64 encoding for `BigPayload`.
//! - [`session`]: Sans-IO session HTTP initialization handshake (`/sie/ps4|ps5/rp/sess/init`),
//!   version negotiation, DID generation, nonce extraction, and `RpCrypt::init_auth` setup.
//! - [`ctrl`]: Sans-IO control channel HTTP upgrade, counter-based `RpCrypt` binary framing, all
//!   control message codecs, and full control state machine.
//! - [`tkproto`]: `prost`-generated Protocol Buffers types from `takion.proto`.
//! - [`senkusha`]: Sans-IO Senkusha network probe (Takion v7 AV header codec, protobuf messages,
//!   and RTT + inbound/outbound MTU discovery state machine).
//! - [`fec`]: Bit-exact Jerasure Cauchy (GF(2^8)) erasure coding used for video FEC.
//! - [`reorder`]: RFC 1982 serial-number reorder queue.
//! - [`takion`]: Sans-IO Takion transport (handshake, MAC, reliable DATA, AV reordering, send buffer).
//! - [`congestion`], [`feedback`]: congestion reports, controller state / history packets.
//! - [`bitstream`], [`frame_processor`], [`video_receiver`], [`audio_receiver`]: frame assembly
//!   with FEC recovery, reference frame repair, IDR requests, Opus jitter buffer.
//! - [`stream_connection`]: Sans-IO stream connection (BIG/BANG, StreamInfo, heartbeats, AV).
//! - [`session_machine`]: Sans-IO LAN session (`session_thread_func`): session request, ctrl,
//!   Senkusha and the stream connection in one machine, timed like the C threads.
//!
//! All modules forbid `unsafe` code and run identically on Windows and `aarch64-linux-android`.
#![forbid(unsafe_code)]

pub mod audio_receiver;
pub mod audio_sender;
pub mod bitstream;
pub mod congestion;
pub mod ctrl;
pub mod discovery;
pub mod ecdh;
pub mod fec;
pub mod feedback;
pub mod frame_processor;
pub mod holepunch;
pub mod http;
pub mod launchspec;
pub mod regist;
pub mod reorder;
pub mod rpcrypt;
pub mod rudp;
pub mod senkusha;
pub mod session;
pub mod session_machine;
pub mod stream_connection;
pub mod takion;
pub mod tkproto;
pub mod types;
pub mod video_receiver;

pub use audio_receiver::{AudioHeader, AudioOutput, AudioReceiver};
pub use bitstream::{Bitstream, BitstreamSlice, SliceType};
pub use congestion::{CongestionControl, PacketStats, TakionCongestionPacket};
pub use fec::{cauchy_original_coding_matrix, fec_decode, fec_encode};
pub use feedback::{
    FeedbackAction, FeedbackHistoryBuffer, FeedbackHistoryEvent, FeedbackSender, FeedbackState,
    ProtocolControllerState,
};
pub use frame_processor::{FlushResult, FrameProcessor, StreamStats};
pub use reorder::{DropStrategy, ReorderQueue, Seq16, Seq32, SeqWidth};
pub use session_machine::{
    OsRandom, RpChannel, SessionConfig, SessionEvent, SessionIo, SessionMachine, SessionRandom,
    SessionStage, SharedRandom,
};
pub use stream_connection::{
    ConnectionQuality, StreamConnection, StreamConnectionConfig, StreamConnectionState,
    StreamEndReason, StreamEvent,
};
pub use takion::{
    DisableAudioVideo, TakionAvPacket, TakionConfig, TakionEvent, TakionEventQueue, TakionHandler,
    TakionMachine, TakionMessageDataType, TakionPacketType, TakionPhase,
};
pub use video_receiver::{StreamVideoProfile, VideoFrameInfo, VideoReceiver, VideoReceiverHost};
pub use ctrl::{
    CTRL_FRAME_HEADER_SIZE, CTRL_OS_TYPE, CTRL_PORT, CTRL_RECV_BUF_MAX,
    CTRL_RUDP_ERROR_LIMIT_MS, CTRL_RUDP_ERROR_RETRY_MS, CTRL_RUDP_HEARTBEAT_REP_INTERVAL_MS,
    CTRL_RUDP_MAX_PAYLOAD_SIZE, CtrlConfig, CtrlEvent, CtrlHttpResponse, CtrlLoginState,
    CtrlMachine, CtrlMessageType, CtrlPhase, DecodedCtrlFrame, KEYBOARD_OPEN_HEADER_SIZE,
    KEYBOARD_TEXT_MAX_BYTES, KEYBOARD_TEXT_REQ_HEADER_SIZE, KEYBOARD_TEXT_RES_HEADER_SIZE,
    KeyboardOpenPayload, KeyboardTextChangePayload, ServerType, apply_server_type_downgrade,
    build_fallback_session_id, ctrl_request_path, decode_ctrl_frame, decode_keyboard_open,
    decode_keyboard_text_change, encode_ctrl_frame, format_ctrl_http_request,
    generate_fallback_session_id, parse_ctrl_http_response, parse_session_id_payload,
    rudp_packet_type_data_offset,
};
pub use discovery::{
    DISCOVERY_PORT_LOCAL_MAX, DISCOVERY_PORT_LOCAL_MIN, DISCOVERY_PORT_PS4, DISCOVERY_PORT_PS5,
    DISCOVERY_PROTOCOL_VERSION_PS4, DISCOVERY_PROTOCOL_VERSION_PS5, DiscoveryCmd, DiscoveryHost,
    DiscoveryPacket, DiscoveryTracker, HostState, encode_packet_wire, format_packet,
    parse_search_response, wakeup_credential_from_regist_key,
};
pub use ecdh::{ECDH_PUBLIC_KEY_SIZE, ECDH_SIGNATURE_SIZE, Ecdh};
pub use http::{
    HttpHeader, HttpResponse, find_http_header_end, parse_http_headers, parse_http_response,
};
pub use launchspec::LaunchSpec;
pub use regist::{
    CLIENT_TYPE, CLIENT_TYPE_PS4_PRE10, DEFAULT_LOCAL_ADDR, INNER_HEADER_OFFSET,
    PSN_ACCOUNT_ID_SIZE, PsnRegistCrypto, REGIST_PORT, RegistRequest, RegisteredHost,
    SESSION_AUTH_SIZE, build_regist_request, format_request_header, format_request_payload,
    format_request_payload_with_prefix, is_search_response, parse_response, parse_response_header,
    parse_response_payload, request_path, search_request_bytes,
};
pub use rpcrypt::gkcrypt::{
    ECDH_SECRET_SIZE, GKCRYPT_BLOCK_SIZE, GKCRYPT_GMAC_SIZE, GMAC_KEY_REFRESH_IV_OFFSET,
    GMAC_KEY_REFRESH_KEY_POS, GkCrypt, HANDSHAKE_KEY_SIZE, KeyState, counter_add, gen_gmac_key,
};
pub use rpcrypt::{
    RPCRYPT_KEY_OFFSET_COUNT, RPCRYPT_KEY_SIZE, RpCrypt, aeropause, aeropause_ps4_pre10,
    aeropause_psn, ambassador_from_aeropause, bright_ambassador, bright_ambassador_ps4,
    bright_ambassador_ps4_pre10, bright_ambassador_ps5,
};
pub use senkusha::{
    MTU_PING_DATA_ADD, MTU_UDP_PACKET_ADD, SENKUSHA_CONNECT_TIMEOUT_MS,
    SENKUSHA_EXPECT_PONG_TIMEOUT_MS, SENKUSHA_EXPECT_TIMEOUT_MS, SENKUSHA_FALLBACK_MTU,
    SENKUSHA_FALLBACK_RTT_US, SENKUSHA_MTU_MAX_DEFAULT, SENKUSHA_MTU_MIN_DEFAULT,
    SENKUSHA_MTU_RETRIES_DEFAULT, SENKUSHA_PING_COUNT_DEFAULT, SENKUSHA_PORT,
    SENKUSHA_RTT_PING_SIZE, SenkushaAction, SenkushaConfig, SenkushaMachine, SenkushaPhase,
    SenkushaResult, TAKION_PACKET_TYPE_AUDIO, TAKION_PACKET_TYPE_VIDEO,
    TAKION_V7_AV_HEADER_SIZE_BASE, TAKION_V7_AV_HEADER_SIZE_NALU_INFO_STRUCTS_ADD,
    TAKION_V7_AV_HEADER_SIZE_VIDEO_ADD, TakionV7AvHeader, compute_mtu_timeout_ms,
    decode_takion_message, encode_client_mtu_command, encode_echo_command, encode_mtu_command,
    encode_protocol_version_request, encode_senkusha_big, encode_senkusha_disconnect,
    format_mtu_out_ping_packet, format_rtt_ping_packet,
};
pub use session::{
    CONSOLE_END_NOTICE_RECONNECT, DID_PREFIX, DID_SUFFIX, RP_DID_SIZE, SESSION_ID_SIZE_MAX,
    SESSION_MAX_VERSION_RETRIES, SESSION_PORT, SessionEstablished, SessionHandshake,
    SessionHandshakeError, SessionHandshakeStep, SessionInitResponse, build_did,
    decode_session_nonce, format_session_request, generate_did,
    map_application_reason_to_quit_reason, parse_session_response, session_request_path,
};
pub use types::{
    Codec, ProtoError, QuitReason, RpApplicationReason, Target, VideoFpsPreset, VideoProfile,
    VideoResolutionPreset, base64_decode, base64_encode, format_hex, parse_hex, parse_hex_into,
    random_bytes, seq_num_16_gt, seq_num_16_lt, seq_num_32_gt, seq_num_32_lt,
};
