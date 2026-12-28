//! Holepunch message texts and packets: the flow's own types over `oviora_proto::holepunch`, whose
//! functions are bit-exact with holepunch.c (golden vectors from the real C code: session message
//! serialize/parse with json-c's lax parser, customData1, notification types, the 88-byte punch
//! packets, the PSN request bodies).

use oviora_proto::holepunch as hp;
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Unknown = 0,
    Offer = 1,
    Result = 1 << 2,
    Accept = 1 << 3,
    Terminate = 1 << 4,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CandidateType {
    Static = 0,
    Local = 1,
    Stun = 2,
    Derived = 3,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub kind: CandidateType,
    pub addr: String,
    pub addr_mapped: String,
    pub port: u16,
    pub port_mapped: u16,
}

impl Candidate {
    pub fn new(kind: CandidateType) -> Self {
        Self { kind, addr: String::new(), addr_mapped: String::new(), port: 0, port_mapped: 0 }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnRequest {
    pub sid: u32,
    pub peer_sid: u32,
    pub skey: [u8; 16],
    pub nat_type: u8,
    pub candidates: Vec<Candidate>,
    pub default_route_mac: [u8; 6],
    pub local_hashed_id: [u8; 20],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionMessage {
    pub action: Action,
    pub req_id: u16,
    pub error: u16,
    pub conn_request: Option<ConnRequest>,
}

// ---- conversions to / from the verified types

fn to_hp_type(k: CandidateType) -> hp::message::CandidateType {
    hp::message::CandidateType::from_i32(k as i32).unwrap_or(hp::message::CandidateType::Static)
}

fn from_hp_type(k: hp::message::CandidateType) -> CandidateType {
    match k as i32 {
        1 => CandidateType::Local,
        2 => CandidateType::Stun,
        3 => CandidateType::Derived,
        _ => CandidateType::Static,
    }
}

fn to_hp_candidate(c: &Candidate) -> hp::message::Candidate {
    hp::message::Candidate::new(to_hp_type(c.kind), &c.addr, &c.addr_mapped, c.port, c.port_mapped)
}

fn to_hp(m: &SessionMessage) -> hp::message::SessionMessage {
    hp::message::SessionMessage {
        action: hp::message::SessionMessageAction::from_u32(m.action as u32),
        req_id: m.req_id,
        error: m.error,
        conn_request: m.conn_request.as_ref().map(|c| hp::message::ConnectionRequest {
            sid: c.sid,
            peer_sid: c.peer_sid,
            skey: c.skey,
            nat_type: c.nat_type,
            candidates: c.candidates.iter().map(to_hp_candidate).collect(),
            default_route_mac_addr: c.default_route_mac,
            local_hashed_id: c.local_hashed_id,
        }),
    }
}

fn from_hp(m: hp::message::SessionMessage) -> SessionMessage {
    let action = match m.action as u32 {
        1 => Action::Offer,
        4 => Action::Result,
        8 => Action::Accept,
        16 => Action::Terminate,
        _ => Action::Unknown,
    };
    SessionMessage {
        action,
        req_id: m.req_id,
        error: m.error,
        conn_request: m.conn_request.map(|c| ConnRequest {
            sid: c.sid,
            peer_sid: c.peer_sid,
            skey: c.skey,
            nat_type: c.nat_type,
            candidates: c
                .candidates
                .into_iter()
                .map(|x| Candidate {
                    kind: from_hp_type(x.ctype),
                    addr: x.addr,
                    addr_mapped: x.addr_mapped,
                    port: x.port,
                    port_mapped: x.port_mapped,
                })
                .collect(),
            default_route_mac: c.default_route_mac_addr,
            local_hashed_id: c.local_hashed_id,
        }),
    }
}

/// A received notification as json-c parses it (the payloads are not always strict JSON).
fn jsonc_of(v: &Value) -> Option<hp::jsonc::Json> {
    let text = serde_json::to_string(v).ok()?;
    hp::jsonc::parse_cstr(text.as_bytes())
}

// ---- the flow's functions

/// `random_uuidv4` from 16 random bytes.
pub fn random_uuidv4(r: &[u8; 16]) -> String {
    let mut words = r.chunks_exact(4).map(|c| u32::from_ne_bytes([c[0], c[1], c[2], c[3]])).cycle();
    hp::random_uuidv4(move || words.next().unwrap_or(0))
}

pub fn bytes_to_hex(b: &[u8]) -> String {
    hp::bytes_to_hex(b)
}

pub fn hex_to_bytes(s: &str, out: &mut [u8]) -> bool {
    s.len() == out.len() * 2 && hp::hex_to_bytes(s.as_bytes(), out).is_ok()
}

/// `session_create_json_fmt`.
pub fn session_create_json(pushctx: &str) -> String {
    hp::psn::create_session_request("", pushctx).body.unwrap_or_default()
}

/// `http_start_session` body.
pub fn session_start_envelope(account_id: i64, session_id: &str, data1: &[u8; 16], data2: &[u8; 16], duid: &[u8; 32], ps5: bool) -> String {
    let ct = if ps5 { hp::psn::ConsoleType::Ps5 } else { hp::psn::ConsoleType::Ps4 };
    hp::psn::start_session_request("", account_id as u64, session_id, data1, data2, duid, ct).body.unwrap_or_default()
}

/// `session_message_envelope_fmt` around an already serialized payload.
pub fn session_message_envelope(payload: &str, account_id: i64, console_uid: &[u8; 32], ps5: bool) -> String {
    format!(
        "{{\"channel\":\"remote_play:1\",\"payload\":\"ver=1.0, type=text, body={payload}\",\"to\":[{{\"accountId\":\"{account_id}\",\"deviceUniqueId\":\"{}\",\"platform\":\"{}\"}}]}}",
        hp::bytes_to_hex(console_uid),
        if ps5 { "PS5" } else { "PS4" }
    )
}

/// `session_message_serialize`.
pub fn serialize(msg: &SessionMessage, account_id: i64) -> String {
    hp::message::session_message_serialize(&to_hp(msg), account_id as u64)
}

/// `short_message_serialize` (ACKs).
pub fn serialize_short(msg: &SessionMessage) -> String {
    hp::message::short_message_serialize(&to_hp(msg))
}

/// `parse_notification_type`: the notify.rs bit, 0 for unknown.
pub fn notification_type(json: &Value) -> u32 {
    jsonc_of(json).map(|j| hp::message::parse_notification_type(&j)).unwrap_or(0)
}

/// `session_message_get_payload` + `session_message_parse`.
pub fn parse_session_message(notification: &Value) -> Option<SessionMessage> {
    let j = jsonc_of(notification)?;
    let payload = hp::message::session_message_get_payload(&j)?;
    hp::message::session_message_parse(&payload).ok().map(from_hp)
}

/// `decode_customdata1`.
pub fn decode_customdata1(s: &str) -> Option<[u8; 16]> {
    hp::message::decode_customdata1(s.as_bytes()).ok()
}

fn ids(hashed_local: &[u8; 20], hashed_console: &[u8; 20], sid_local: u16, sid_console: u16) -> hp::punch::PunchIds {
    hp::punch::PunchIds { hashed_id_local: *hashed_local, hashed_id_console: *hashed_console, sid_local, sid_console }
}

/// The 88-byte punch request (`check_candidates`).
pub fn punch_request(hashed_local: &[u8; 20], hashed_console: &[u8; 20], sid_local: u16, sid_console: u16, request_id: &[u8; 5]) -> [u8; 88] {
    hp::punch::build_request(&ids(hashed_local, hashed_console, sid_local, sid_console), request_id)
}

/// The 88-byte response to a console request (`send_response_ps` / `send_responseto_ps`).
pub fn punch_response(req: &[u8; 88], hashed_local: &[u8; 20], hashed_console: &[u8; 20], sid_local: u16, sid_console: u16, console: &std::net::SocketAddr) -> [u8; 88] {
    let c = hp::message::Candidate::new(hp::message::CandidateType::Static, &console.ip().to_string(), "", console.port(), 0);
    hp::punch::build_response(&ids(hashed_local, hashed_console, sid_local, sid_console), req, &c).unwrap_or([0; 88])
}
