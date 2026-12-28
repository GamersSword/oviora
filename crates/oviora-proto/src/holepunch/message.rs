//! Session messages exchanged with the console through PSN (`session_message_serialize`,
//! `short_message_serialize`, `session_message_get_payload`, `session_message_parse`), `customData1` and
//! push notification classification.

use super::jsonc::{self, Json};
use super::{HpError, chiaki_base64_decode};

/// `CandidateType` (C values).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i32)]
pub enum CandidateType {
    /// "STATIC" (C: also any unknown type string when parsing)
    Static = 0,
    /// "LOCAL"
    Local = 1,
    /// "STUN"
    Stun = 2,
    /// "DERIVED"
    Derived = 3,
}

impl CandidateType {
    /// JSON name.
    pub fn name(self) -> &'static str {
        match self {
            CandidateType::Static => "STATIC",
            CandidateType::Local => "LOCAL",
            CandidateType::Stun => "STUN",
            CandidateType::Derived => "DERIVED",
        }
    }
    /// From the C value.
    pub fn from_i32(v: i32) -> Option<Self> {
        Some(match v {
            0 => CandidateType::Static,
            1 => CandidateType::Local,
            2 => CandidateType::Stun,
            3 => CandidateType::Derived,
            _ => return None,
        })
    }
}

/// `Candidate`. `addr` / `addr_mapped` are C strings of at most 45 bytes (`INET6_ADDRSTRLEN - 1`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Candidate {
    /// Type.
    pub ctype: CandidateType,
    /// Address string.
    pub addr: String,
    /// Mapped address string.
    pub addr_mapped: String,
    /// Port.
    pub port: u16,
    /// Mapped port.
    pub port_mapped: u16,
}

impl Candidate {
    /// Convenience constructor.
    pub fn new(ctype: CandidateType, addr: &str, addr_mapped: &str, port: u16, port_mapped: u16) -> Self {
        Candidate { ctype, addr: addr.into(), addr_mapped: addr_mapped.into(), port, port_mapped }
    }
}

/// `ConnectionRequest`.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct ConnectionRequest {
    /// sid
    pub sid: u32,
    /// peerSid
    pub peer_sid: u32,
    /// skey (16 bytes)
    pub skey: [u8; 16],
    /// natType
    pub nat_type: u8,
    /// candidate list
    pub candidates: Vec<Candidate>,
    /// defaultRouteMacAddr (only parsed; serialized always as "")
    pub default_route_mac_addr: [u8; 6],
    /// localHashedId (20 bytes; serialized as "" when all zero)
    pub local_hashed_id: [u8; 20],
}

/// `SessionMessageAction` (C bit values).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum SessionMessageAction {
    /// unknown action string
    Unknown = 0,
    /// OFFER
    Offer = 1,
    /// RESULT (ACK)
    Result = 4,
    /// ACCEPT
    Accept = 8,
    /// TERMINATE
    Terminate = 16,
}

impl SessionMessageAction {
    /// Name used when serializing.
    pub fn name(self) -> &'static str {
        match self {
            SessionMessageAction::Offer => "OFFER",
            SessionMessageAction::Accept => "ACCEPT",
            SessionMessageAction::Terminate => "TERMINATE",
            SessionMessageAction::Result => "RESULT",
            SessionMessageAction::Unknown => "UNKNOWN",
        }
    }
    /// From the C value.
    pub fn from_u32(v: u32) -> Self {
        match v {
            1 => SessionMessageAction::Offer,
            4 => SessionMessageAction::Result,
            8 => SessionMessageAction::Accept,
            16 => SessionMessageAction::Terminate,
            _ => SessionMessageAction::Unknown,
        }
    }
}

/// `SessionMessage`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionMessage {
    /// action
    pub action: SessionMessageAction,
    /// reqId
    pub req_id: u16,
    /// error
    pub error: u16,
    /// connRequest (`None` for `{}`)
    pub conn_request: Option<ConnectionRequest>,
}

/// `session_message_serialize`: the message body (still JSON-escaped, it is embedded in the
/// `payload` string of the envelope). `account_id` is the session's PSN account id (localPeerAddr).
/// A message without `conn_request` serializes with an empty request (C would dereference NULL).
pub fn session_message_serialize(msg: &SessionMessage, account_id: u64) -> String {
    let empty = ConnectionRequest::default();
    let req = msg.conn_request.as_ref().unwrap_or(&empty);
    let localpeeraddr =
        format!("{{\\\"accountId\\\":\\\"{}\\\",\\\"platform\\\":\\\"REMOTE_PLAY\\\"}}", account_id as i64);
    let mut cands = String::from("[");
    for (i, c) in req.candidates.iter().enumerate() {
        if i > 0 {
            cands.push(',');
        }
        cands.push_str(&format!(
            "{{\\\"type\\\":\\\"{}\\\",\\\"addr\\\":\\\"{}\\\",\\\"mappedAddr\\\":\\\"{}\\\",\\\"port\\\":{},\\\"mappedPort\\\":{}}}",
            c.ctype.name(),
            c.addr,
            c.addr_mapped,
            c.port,
            c.port_mapped
        ));
    }
    cands.push(']');
    let hashed = if req.local_hashed_id.iter().all(|&b| b == 0) {
        String::new()
    } else {
        super::base64(&req.local_hashed_id)
    };
    let connreq = format!(
        "{{\\\"sid\\\":{},\\\"peerSid\\\":{},\\\"skey\\\":\\\"{}\\\",\\\"natType\\\":{},\\\"candidate\\\":{},\\\"defaultRouteMacAddr\\\":\\\"\\\",\\\"localPeerAddr\\\":{},\\\"localHashedId\\\":\\\"{}\\\"}}",
        req.sid as i32,
        req.peer_sid as i32,
        super::base64(&req.skey),
        req.nat_type,
        cands,
        localpeeraddr,
        hashed
    );
    message_envelope(msg, &connreq)
}

fn message_envelope(msg: &SessionMessage, connreq: &str) -> String {
    format!(
        "{{\\\"action\\\":\\\"{}\\\",\\\"reqId\\\":{},\\\"error\\\":{},\\\"connRequest\\\":{}}}",
        msg.action.name(),
        msg.req_id,
        msg.error,
        connreq
    )
}

/// `short_message_serialize` (ACKs): `connRequest` is `{}`.
pub fn short_message_serialize(msg: &SessionMessage) -> String {
    message_envelope(msg, "{}")
}

/// An ACK (RESULT) for `req_id`, as the C code sends it with `short_message_serialize`.
pub fn ack_message(req_id: u16) -> SessionMessage {
    SessionMessage { action: SessionMessageAction::Result, req_id, error: 0, conn_request: None }
}

/// `session_message_get_payload`: from a parsed push notification, the session message JSON
/// (`/body/data/sessionMessage/payload` string after `body=`, with the missing `localPeerAddr` value
/// replaced by `{}`). `None` when C returns NULL (also for a top-level `null` body).
pub fn session_message_get_payload(notification: &Json) -> Option<Json> {
    let payload = notification.pointer("/body/data/sessionMessage/payload")?;
    let s = payload.as_cstr()?;
    let body = find(s, b"body=")?;
    let json = &s[body + 5..];
    const KEY: &[u8] = b"\"localPeerAddr\":";
    let r = match find(json, KEY) {
        None => jsonc::parse_cstr(json),
        Some(p) => {
            let end = p + KEY.len();
            if json.get(end) == Some(&b'{') {
                jsonc::parse_cstr(json)
            } else {
                let mut fixed = json[..end].to_vec();
                fixed.extend_from_slice(b"{}");
                fixed.extend_from_slice(&json[end..]);
                jsonc::parse_cstr(&fixed)
            }
        }
    };
    match r {
        Some(Json::Null) | None => None,
        v => v,
    }
}

fn find(h: &[u8], n: &[u8]) -> Option<usize> {
    h.windows(n.len()).position(|w| w == n)
}

fn str_field(j: &Json, key: &str) -> Result<Vec<u8>, HpError> {
    j.get(key).and_then(|v| v.as_cstr()).map(|s| s.to_vec()).ok_or(HpError::Unknown)
}

fn int_field(j: &Json, key: &str) -> Result<i32, HpError> {
    match j.get(key) {
        Some(v) if v.is_int() => Ok(v.get_int()),
        _ => Err(HpError::Unknown),
    }
}

/// MSVC `strtoul(s, &end, 16)` (32-bit `unsigned long`): value and end offset (0 when nothing parsed).
fn strtoul16(s: &[u8]) -> (u32, usize) {
    let mut i = 0;
    while i < s.len() && matches!(s[i], b' ' | b'\t' | b'\n' | b'\x0b' | b'\x0c' | b'\r') {
        i += 1;
    }
    let mut neg = false;
    if i < s.len() && (s[i] == b'+' || s[i] == b'-') {
        neg = s[i] == b'-';
        i += 1;
    }
    if i + 2 < s.len() + 1
        && i + 1 < s.len()
        && s[i] == b'0'
        && (s[i + 1] == b'x' || s[i + 1] == b'X')
        && s.get(i + 2).is_some_and(|c| c.is_ascii_hexdigit())
    {
        i += 2;
    }
    let start = i;
    let mut v: u64 = 0;
    let mut overflow = false;
    while i < s.len() && s[i].is_ascii_hexdigit() {
        let h = (s[i] as char).to_digit(16).unwrap_or(0) as u64;
        v = v * 16 + h;
        if v > u32::MAX as u64 {
            overflow = true;
            v = u32::MAX as u64 + 1;
        }
        i += 1;
    }
    if i == start {
        return (0, 0);
    }
    if overflow {
        return (u32::MAX, i);
    }
    let v = v as u32;
    (if neg { v.wrapping_neg() } else { v }, i)
}

fn copy_addr(s: &[u8]) -> String {
    // strncpy into char[46]: longer strings lose their terminator in C (undefined); here cut to 46 bytes
    let s = &s[..s.len().min(46)];
    String::from_utf8_lossy(s).into_owned()
}

/// `session_message_parse` on the JSON from [`session_message_get_payload`]. Errors as in C:
/// `Unknown` for an unexpected schema, `InvalidData` / `BufTooSmall` from Base64 decoding.
/// Differences to C (undefined behaviour there): an `skey` decoding to more than 16 bytes keeps the
/// first 16 (C overflows into the next fields), addresses longer than 45 bytes are cut to 46 bytes.
pub fn session_message_parse(json: &Json) -> Result<SessionMessage, HpError> {
    let action = match json.get("action").and_then(|v| v.as_cstr()) {
        Some(b"OFFER") => SessionMessageAction::Offer,
        Some(b"ACCEPT") => SessionMessageAction::Accept,
        Some(b"TERMINATE") => SessionMessageAction::Terminate,
        Some(b"RESULT") => SessionMessageAction::Result,
        Some(_) => SessionMessageAction::Unknown,
        None => return Err(HpError::Unknown),
    };
    let req_id = int_field(json, "reqId")? as u16;
    let error = int_field(json, "error")? as u16;
    let cr = match json.get("connRequest") {
        Some(Json::Object(o)) => (o.len(), json.get("connRequest").unwrap_or(&Json::Null)),
        _ => return Err(HpError::Unknown),
    };
    let mut msg = SessionMessage { action, req_id, error, conn_request: None };
    if cr.0 == 0 {
        return Ok(msg);
    }
    let crj = cr.1;
    let mut req = ConnectionRequest {
        sid: int_field(crj, "sid")? as u32,
        peer_sid: int_field(crj, "peerSid")? as u32,
        ..Default::default()
    };
    let skey = str_field(crj, "skey")?;
    let dec = chiaki_base64_decode(&skey, skey.len())?;
    let n = dec.len().min(16);
    req.skey[..n].copy_from_slice(&dec[..n]);
    req.nat_type = int_field(crj, "natType")? as u8;
    let mac = str_field(crj, "defaultRouteMacAddr")?;
    if mac.len() == 17 {
        let mut p = 0;
        for (i, slot) in req.default_route_mac_addr.iter_mut().enumerate() {
            let (v, end) = strtoul16(&mac[p..]);
            *slot = v as u8;
            if i < 5 {
                if mac.get(p + end) != Some(&b':') {
                    return Err(HpError::Unknown);
                }
                p = p + end + 1;
            }
        }
    }
    let lh = str_field(crj, "localHashedId")?;
    let dec = chiaki_base64_decode(&lh, 20)?;
    req.local_hashed_id[..dec.len()].copy_from_slice(&dec);
    let cands = match crj.get("candidate") {
        Some(Json::Array(a)) => a,
        _ => return Err(HpError::Unknown),
    };
    for cj in cands {
        let ctype = match cj.get("type").and_then(|v| v.as_cstr()) {
            Some(b"LOCAL") => CandidateType::Local,
            Some(b"STUN") => CandidateType::Stun,
            Some(b"DERIVED") => CandidateType::Derived,
            Some(_) => CandidateType::Static,
            None => return Err(HpError::Unknown),
        };
        let addr = copy_addr(&str_field(cj, "addr")?);
        let addr_mapped = copy_addr(&str_field(cj, "mappedAddr")?);
        let port = int_field(cj, "port")? as u16;
        let port_mapped = int_field(cj, "mappedPort")? as u16;
        req.candidates.push(Candidate { ctype, addr, addr_mapped, port, port_mapped });
    }
    msg.conn_request = Some(req);
    Ok(msg)
}

/// `CUSTOMDATA1_EXTRA_BYTES_MAX`.
pub const CUSTOMDATA1_EXTRA_BYTES_MAX: usize = 4;

/// `decode_customdata1` (double Base64, 16 bytes kept, up to 4 extra bytes tolerated).
pub fn decode_customdata1(customdata1: &[u8]) -> Result<[u8; 16], HpError> {
    let r1 = chiaki_base64_decode(jsonc::cstr(customdata1), 24)?;
    let r2 = chiaki_base64_decode(&r1, 24)?;
    if r2.len() < 16 || r2.len() > 16 + CUSTOMDATA1_EXTRA_BYTES_MAX {
        return Err(HpError::Unknown);
    }
    let mut out = [0u8; 16];
    out.copy_from_slice(&r2[..16]);
    Ok(out)
}

/// `NotificationType` bit values.
pub mod notification_type {
    /// unknown / unparsable
    pub const UNKNOWN: u32 = 0;
    /// psn:sessionManager:sys:remotePlaySession:created
    pub const SESSION_CREATED: u32 = 1 << 0;
    /// psn:sessionManager:sys:rps:members:created
    pub const MEMBER_CREATED: u32 = 1 << 1;
    /// psn:sessionManager:sys:rps:members:deleted
    pub const MEMBER_DELETED: u32 = 1 << 2;
    /// psn:sessionManager:sys:rps:customData1:updated
    pub const CUSTOM_DATA1_UPDATED: u32 = 1 << 3;
    /// psn:sessionManager:sys:rps:sessionMessage:created
    pub const SESSION_MESSAGE_CREATED: u32 = 1 << 4;
    /// psn:sessionManager:sys:remotePlaySession:deleted
    pub const SESSION_DELETED: u32 = 1 << 5;
}

/// `parse_notification_type`.
pub fn parse_notification_type(json: &Json) -> u32 {
    use notification_type::*;
    match json.get("dataType").and_then(|v| v.as_cstr()) {
        Some(b"psn:sessionManager:sys:remotePlaySession:created") => SESSION_CREATED,
        Some(b"psn:sessionManager:sys:rps:members:created") => MEMBER_CREATED,
        Some(b"psn:sessionManager:sys:rps:customData1:updated") => CUSTOM_DATA1_UPDATED,
        Some(b"psn:sessionManager:sys:rps:sessionMessage:created") => SESSION_MESSAGE_CREATED,
        Some(b"psn:sessionManager:sys:rps:members:deleted") => MEMBER_DELETED,
        Some(b"psn:sessionManager:sys:remotePlaySession:deleted") => SESSION_DELETED,
        _ => UNKNOWN,
    }
}

/// `SessionState` bits the push handling looks at.
pub mod session_state {
    /// SESSION_STATE_CTRL_OFFER_RECEIVED
    pub const CTRL_OFFER_RECEIVED: u32 = 1 << 8;
    /// SESSION_STATE_CTRL_ESTABLISHED
    pub const CTRL_ESTABLISHED: u32 = 1 << 12;
    /// SESSION_STATE_DATA_OFFER_RECEIVED
    pub const DATA_OFFER_RECEIVED: u32 = 1 << 13;
}

/// A push notification (`Notification` in C).
#[derive(Clone, Debug, PartialEq)]
pub struct Notification {
    /// `NotificationType` bits.
    pub ntype: u32,
    /// Parsed JSON.
    pub json: Json,
    /// Raw payload.
    pub raw: Vec<u8>,
}

/// What `handle_push_payload` does with one push payload.
#[derive(Clone, Debug, PartialEq)]
pub struct PushOutcome {
    /// Notification to queue (`None` when the payload is not JSON).
    pub notification: Option<Notification>,
    /// ACK to send right away (an OFFER nobody waits for): the request id.
    pub auto_ack: Option<u16>,
    /// `false` when reading must stop (our session was deleted).
    pub keep_reading: bool,
}

/// The pure part of `handle_push_payload` (websocket frame or Oviora relay event). `state` are the
/// `SessionState` bits, `our_session_id` the PSN session id ("" while unknown).
pub fn handle_push_payload(payload: &[u8], state: u32, our_session_id: &str) -> PushOutcome {
    use notification_type::*;
    let json = match jsonc::parse_ex(payload) {
        None | Some(Json::Null) => return PushOutcome { notification: None, auto_ack: None, keep_reading: true },
        Some(j) => j,
    };
    let ntype = parse_notification_type(&json);
    let should_ack = (state & session_state::CTRL_OFFER_RECEIVED != 0 && state & session_state::CTRL_ESTABLISHED == 0)
        || state & session_state::DATA_OFFER_RECEIVED != 0;
    let mut auto_ack = None;
    if should_ack
        && ntype == SESSION_MESSAGE_CREATED
        && let Some(p) = session_message_get_payload(&json)
        && let Ok(m) = session_message_parse(&p)
        && m.action == SessionMessageAction::Offer
    {
        auto_ack = Some(m.req_id);
    }
    let mut keep_reading = true;
    if ntype == SESSION_DELETED {
        let deleted = json.pointer("/body/data/sessionId").and_then(|v| v.as_cstr());
        let unrelated = matches!(deleted, Some(d) if !our_session_id.is_empty() && d != our_session_id.as_bytes());
        keep_reading = unrelated;
    }
    PushOutcome { notification: Some(Notification { ntype, json, raw: payload.to_vec() }), auto_ack, keep_reading }
}

/// What `wait_for_session_message` does with a parsed message while waiting for `wanted`
/// (`SessionMessageAction` bits).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitDecision {
    /// TERMINATE: the wait ends with `Canceled`.
    Terminate,
    /// Not wanted: drop the notification, keep waiting.
    Ignore,
    /// Wanted: return it.
    Take,
}

/// The decision part of `wait_for_session_message`.
pub fn wait_decision(action: SessionMessageAction, wanted: u32) -> WaitDecision {
    let a = action as u32;
    if a & SessionMessageAction::Terminate as u32 != 0 {
        WaitDecision::Terminate
    } else if a & wanted == 0 {
        WaitDecision::Ignore
    } else {
        WaitDecision::Take
    }
}
