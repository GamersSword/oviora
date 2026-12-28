//! PSN HTTP requests of holepunch.c (URLs, headers, bodies, response parsing) and the Oviora relay
//! operation names. The transport (curl or the Oviora relay callback) stays with the caller.

use super::jsonc::{self, Json};
use super::message::{SessionMessage, session_message_serialize, short_message_serialize};
use super::{HpError, bytes_to_hex, hex_to_bytes};

/// device list URL (`%s` = platform)
pub const DEVICE_LIST_URL_FMT: &str =
    "https://web.np.playstation.com/api/cloudAssistedNavigation/v2/users/me/clients?platform=%s&includeFields=device&limit=10&offset=0";
/// push server address lookup
pub const WS_FQDN_API_URL: &str =
    "https://mobile-pushcl.np.communication.playstation.net/np/serveraddr?version=2.1&fields=keepAliveStatus&keepAliveStatusType=3";
/// session create / check
pub const SESSION_CREATE_URL: &str = "https://web.np.playstation.com/api/sessionManager/v1/remotePlaySessions";
/// session check with view
pub const SESSION_VIEW_URL: &str = "https://web.np.playstation.com/api/sessionManager/v1/remotePlaySessions?view=v1.0";
/// PS4 user profile base url lookup
pub const USER_PROFILE_URL: &str = "https://asm.np.community.playstation.net/asm/v1/apps/me/baseUrls/userProfile";
/// PS5 start command
pub const SESSION_COMMAND_URL: &str = "https://web.np.playstation.com/api/cloudAssistedNavigation/v2/users/me/commands";
/// STUN host list (optional extra servers)
pub const STUN_HOSTS_URL: &str = "https://raw.githubusercontent.com/pradt2/always-online-stun/master/valid_hosts.txt";
/// IPv6 STUN host list
pub const STUN_HOSTS_URL_IPV6: &str = "https://raw.githubusercontent.com/pradt2/always-online-stun/master/valid_ipv6s.txt";
/// `Content-Type` header of the JSON requests
pub const CONTENT_TYPE_JSON: &str = "Content-Type: application/json; charset=utf-8";
/// `User-Agent` of the start / wakeup requests
pub const USER_AGENT_RP: &str = "User-Agent: RpNetHttpUtilImpl";
/// Headers of the push websocket (after the OAuth header); URL `wss://<fqdn>/np/pushNotification`.
pub const WEBSOCKET_HEADERS: [&str; 8] = [
    "Sec-WebSocket-Protocol: np-pushpacket",
    "User-Agent: WebSocket++/0.8.2",
    "X-PSN-APP-TYPE: REMOTE_PLAY",
    "X-PSN-APP-VER: RemotePlay/1.0",
    "X-PSN-KEEP-ALIVE-STATUS-TYPE: 3",
    "X-PSN-OS-VER: Windows/10.0",
    "X-PSN-PROTOCOL-VERSION: 2.1",
    "X-PSN-RECONNECTION: false",
];

/// HTTP method.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    /// GET
    Get,
    /// POST (body present)
    Post,
    /// DELETE
    Delete,
}

/// One PSN request as holepunch.c makes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PsnRequest {
    /// Oviora relay operation (`ChiakiHolepunchRelay::http` op): create, check, view, command, message,
    /// leave; `None` for requests that never go through the relay.
    pub relay_op: Option<&'static str>,
    /// Method.
    pub method: Method,
    /// URL.
    pub url: String,
    /// Headers in order (the first is the OAuth header).
    pub headers: Vec<String>,
    /// Body.
    pub body: Option<String>,
    /// curl timeout in seconds.
    pub timeout_secs: u32,
}

/// `ChiakiHolepunchConsoleType`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConsoleType {
    /// PS4
    Ps4 = 0,
    /// PS5
    Ps5 = 1,
}

impl ConsoleType {
    fn platform(self) -> &'static str {
        match self {
            ConsoleType::Ps4 => "PS4",
            ConsoleType::Ps5 => "PS5",
        }
    }
}

/// Result of a relay request (`psn_perform` in relay mode): `status` is what the relay callback
/// returned. `<= 0` → `Network`, `>= 400` → `HttpNonOk`, else ok.
pub fn relay_status_result(status: i32) -> Result<(), HpError> {
    if status <= 0 {
        Err(HpError::Network)
    } else if status >= 400 {
        Err(HpError::HttpNonOk)
    } else {
        Ok(())
    }
}

/// Session id the relay callback gets: `None` while the session id is still empty.
pub fn relay_session_id(session_id: &str) -> Option<&str> {
    if session_id.is_empty() { None } else { Some(session_id) }
}

/// `http_create_session` request.
pub fn create_session_request(oauth_header: &str, pushctx_id: &str) -> PsnRequest {
    let body = format!(
        "{{\"remotePlaySessions\":[{{\"members\":[{{\"accountId\":\"me\",\"deviceUniqueId\":\"me\",\"platform\":\"me\",\"pushContexts\":[{{\"pushContextId\":\"{pushctx_id}\"}}]}}]}}]}}"
    );
    PsnRequest {
        relay_op: Some("create"),
        method: Method::Post,
        url: SESSION_CREATE_URL.into(),
        headers: vec![oauth_header.into(), CONTENT_TYPE_JSON.into()],
        body: Some(body),
        timeout_secs: 10,
    }
}

/// What a create response gives.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreatedSession {
    /// The 36 characters of `sessionId`.
    pub session_id: String,
    /// `X-PSN-SESSION-MANAGER-SESSION-IDS` header.
    pub session_id_header: String,
    /// `accountId` (`json_object_get_int64` of a string or int).
    pub account_id: u64,
}

/// `http_create_session` response parsing (body as received). A missing path is a schema error here
/// (C reads an uninitialized pointer).
pub fn parse_create_session_response(body: &[u8]) -> Result<CreatedSession, HpError> {
    let json = match jsonc::parse_ex(body) {
        None | Some(Json::Null) => return Err(HpError::Unknown),
        Some(j) => j,
    };
    let sid = json.pointer("/remotePlaySessions/0/sessionId").ok_or(HpError::Unknown)?;
    let acc = json.pointer("/remotePlaySessions/0/members/0/accountId").ok_or(HpError::Unknown)?;
    let sid = sid.as_cstr().ok_or(HpError::Unknown)?;
    if !(matches!(acc, Json::Str(_)) || acc.is_int()) {
        return Err(HpError::Unknown);
    }
    if sid.len() != 36 {
        return Err(HpError::Unknown);
    }
    let session_id = String::from_utf8_lossy(sid).into_owned();
    Ok(CreatedSession {
        session_id_header: super::make_session_id_header(&session_id),
        session_id,
        account_id: acc.get_int64() as u64,
    })
}

/// `http_check_session` request (`view` = the `?view=v1.0` URL / relay op "view").
pub fn check_session_request(oauth_header: &str, session_id_header: &str, view: bool) -> PsnRequest {
    PsnRequest {
        relay_op: Some(if view { "view" } else { "check" }),
        method: Method::Get,
        url: if view { SESSION_VIEW_URL } else { SESSION_CREATE_URL }.into(),
        headers: vec![oauth_header.into(), session_id_header.into()],
        body: None,
        timeout_secs: 10,
    }
}

/// `http_check_session` result: only whether the body is JSON (`Unknown` otherwise).
pub fn parse_check_session_response(body: &[u8]) -> Result<(), HpError> {
    match jsonc::parse_ex(body) {
        None | Some(Json::Null) => Err(HpError::Unknown),
        Some(_) => Ok(()),
    }
}

/// `http_start_session` (PS5 start command) request.
pub fn start_session_request(
    oauth_header: &str,
    account_id: u64,
    session_id: &str,
    data1: &[u8; 16],
    data2: &[u8; 16],
    console_uid: &[u8; 32],
    console_type: ConsoleType,
) -> PsnRequest {
    let payload = format!(
        "{{\\\"accountId\\\":{},\\\"roomId\\\":0,\\\"sessionId\\\":\\\"{}\\\",\\\"clientType\\\":\\\"Windows\\\",\\\"data1\\\":\\\"{}\\\",\\\"data2\\\":\\\"{}\\\"}}",
        account_id as i64,
        session_id,
        super::base64(data1),
        super::base64(data2)
    );
    let body = format!(
        "{{\"commandDetail\":{{\"commandType\":\"remotePlay\",\"duid\":\"{}\",\"messageDestination\":\"SQS\",\"parameters\":{{\"initialParams\":\"{}\"}},\"platform\":\"{}\"}}}}",
        bytes_to_hex(console_uid),
        payload,
        console_type.platform()
    );
    PsnRequest {
        relay_op: Some("command"),
        method: Method::Post,
        url: SESSION_COMMAND_URL.into(),
        headers: vec![oauth_header.into(), CONTENT_TYPE_JSON.into(), USER_AGENT_RP.into()],
        body: Some(body),
        timeout_secs: 10,
    }
}

/// `http_send_session_message` request (`short` = ACK serialization).
pub fn session_message_request(
    oauth_header: &str,
    session_id: &str,
    account_id: u64,
    console_uid: &[u8; 32],
    console_type: ConsoleType,
    msg: &SessionMessage,
    short: bool,
) -> PsnRequest {
    let payload = if short { short_message_serialize(msg) } else { session_message_serialize(msg, account_id) };
    let body = format!(
        "{{\"channel\":\"remote_play:1\",\"payload\":\"ver=1.0, type=text, body={}\",\"to\":[{{\"accountId\":\"{}\",\"deviceUniqueId\":\"{}\",\"platform\":\"{}\"}}]}}",
        payload,
        account_id as i64,
        bytes_to_hex(console_uid),
        console_type.platform()
    );
    let mut url = format!("https://web.np.playstation.com/api/sessionManager/v1/remotePlaySessions/{session_id}/sessionMessage");
    url.truncate(127);
    PsnRequest {
        relay_op: Some("message"),
        method: Method::Post,
        url,
        headers: vec![oauth_header.into(), CONTENT_TYPE_JSON.into()],
        body: Some(body),
        timeout_secs: 10,
    }
}

/// `deleteSession` request (leave the session).
pub fn delete_session_request(oauth_header: &str, session_id: &str) -> PsnRequest {
    let mut url = format!("https://web.np.playstation.com/api/sessionManager/v1/remotePlaySessions/{session_id}/members/me");
    url.truncate(127);
    PsnRequest {
        relay_op: Some("leave"),
        method: Method::Delete,
        url,
        headers: vec![oauth_header.into(), CONTENT_TYPE_JSON.into()],
        body: None,
        timeout_secs: 10,
    }
}

/// First request of `http_ps4_session_wakeup` (user profile base URL).
pub fn ps4_profile_request(oauth_header: &str) -> PsnRequest {
    PsnRequest {
        relay_op: None,
        method: Method::Get,
        url: USER_PROFILE_URL.into(),
        headers: vec![
            oauth_header.into(),
            "Host: asm.np.community.playstation.net".into(),
            "Connection: Keep-Alive".into(),
            CONTENT_TYPE_JSON.into(),
            USER_AGENT_RP.into(),
        ],
        body: None,
        timeout_secs: 10,
    }
}

fn strtok_first(s: &[u8], delim: u8) -> Option<&[u8]> {
    let start = s.iter().position(|&b| b != delim)?;
    let rest = &s[start..];
    let end = rest.iter().position(|&b| b == delim).unwrap_or(rest.len());
    Some(&rest[..end])
}

/// Second request of `http_ps4_session_wakeup`, built from the profile response: URL
/// `<url>/v1/users/<online_id>/remoteConsole/wakeUp?platform=PS4` (cut to 127 bytes like C), `Host` from
/// the URL. `Unknown` for a bad response / URL of 128+ bytes; `InvalidData` where C would crash
/// (a URL that is only delimiters).
pub fn ps4_wakeup_request(
    oauth_header: &str,
    profile_response: &[u8],
    online_id: &str,
    session_id: &str,
    data1: &[u8; 16],
    data2: &[u8; 16],
) -> Result<PsnRequest, HpError> {
    let json = match jsonc::parse_ex(profile_response) {
        None | Some(Json::Null) => return Err(HpError::Unknown),
        Some(j) => j,
    };
    let url = json.pointer("/url").and_then(|v| v.as_cstr()).ok_or(HpError::Unknown)?;
    if url.len() >= 128 {
        return Err(HpError::Unknown);
    }
    let mut host = super::remove_substring(url, b"https://");
    host = super::remove_substring(&host, b"http://");
    for d in *b"/?#" {
        host = strtok_first(&host, d).ok_or(HpError::InvalidData)?.to_vec();
    }
    let mut wake = format!("{}/v1/users/{}/remoteConsole/wakeUp?platform=PS4", String::from_utf8_lossy(url), online_id);
    while wake.len() > 127 {
        wake.pop();
    }
    let body = format!(
        "{{\"data\":{{\"clientType\":\"Windows\",\"data1\":\"{}\",\"data2\":\"{}\",\"roomId\": 0,\"protocolVer\":\"10.0\",\"sessionId\":\"{}\"}},\"dataTypeSuffix\":\"remotePlay\"}}",
        super::base64(data1),
        super::base64(data2),
        session_id
    );
    Ok(PsnRequest {
        relay_op: None,
        method: Method::Post,
        url: wake,
        headers: vec![
            oauth_header.into(),
            format!("Host: {}", String::from_utf8_lossy(&host)),
            "Connection: Keep-Alive".into(),
            CONTENT_TYPE_JSON.into(),
            USER_AGENT_RP.into(),
        ],
        body: Some(body),
        timeout_secs: 10,
    })
}

/// `chiaki_holepunch_list_devices` request (only PS5 is supported by the C code: `InvalidData` for PS4).
pub fn list_devices_request(oauth_token: &str, console_type: ConsoleType) -> Result<PsnRequest, HpError> {
    if console_type != ConsoleType::Ps5 {
        return Err(HpError::InvalidData);
    }
    Ok(PsnRequest {
        relay_op: None,
        method: Method::Get,
        url: DEVICE_LIST_URL_FMT.replace("%s", "PS5"),
        headers: vec!["Accept-Language: jp".into(), super::make_oauth2_header(oauth_token)],
        body: None,
        timeout_secs: 5,
    })
}

/// `ChiakiHolepunchDeviceInfo`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceInfo {
    /// Console type (as requested).
    pub console_type: ConsoleType,
    /// `device_name[32]` exactly as C fills it (`strncpy`: zero padded, not terminated at 32 chars).
    pub name: [u8; 32],
    /// `device_uid` (bytes past a short duid stay zero here; uninitialized in C).
    pub uid: [u8; 32],
    /// "remotePlay" in enabledFeatures.
    pub remoteplay_enabled: bool,
}

/// Device list response parsing.
pub fn parse_device_list(body: &[u8], console_type: ConsoleType) -> Result<Vec<DeviceInfo>, HpError> {
    let json = match jsonc::parse_ex(body) {
        None | Some(Json::Null) => return Err(HpError::Unknown),
        Some(j) => j,
    };
    let clients = match json.get("clients") {
        Some(Json::Array(a)) => a,
        _ => return Err(HpError::Unknown),
    };
    let mut out = Vec::new();
    for c in clients {
        let duid = c.get("duid").and_then(|v| v.as_cstr()).ok_or(HpError::Unknown)?;
        let mut uid = [0u8; 32];
        hex_to_bytes(duid, &mut uid).map_err(|_| HpError::Unknown)?;
        let dev = match c.get("device") {
            Some(d @ Json::Object(_)) => d,
            _ => return Err(HpError::Unknown),
        };
        let feats = match dev.get("enabledFeatures") {
            Some(Json::Array(a)) => a,
            _ => return Err(HpError::Unknown),
        };
        let remoteplay_enabled = feats.iter().any(|f| f.as_cstr() == Some(b"remotePlay"));
        let name_s = dev.get("name").and_then(|v| v.as_cstr()).ok_or(HpError::Unknown)?;
        let mut name = [0u8; 32];
        let n = name_s.len().min(32);
        name[..n].copy_from_slice(&name_s[..n]);
        out.push(DeviceInfo { console_type, name, uid, remoteplay_enabled });
    }
    Ok(out)
}

/// `get_websocket_fqdn` request.
pub fn ws_fqdn_request(oauth_header: &str) -> PsnRequest {
    PsnRequest {
        relay_op: None,
        method: Method::Get,
        url: WS_FQDN_API_URL.into(),
        headers: vec![oauth_header.into()],
        body: None,
        timeout_secs: 10,
    }
}

/// `get_websocket_fqdn` response: the `fqdn` string (cut at NUL).
pub fn parse_ws_fqdn(body: &[u8]) -> Result<String, HpError> {
    let json = match jsonc::parse_ex(body) {
        None | Some(Json::Null) => return Err(HpError::Unknown),
        Some(j) => j,
    };
    let f = json.get("fqdn").and_then(|v| v.as_cstr()).ok_or(HpError::Unknown)?;
    Ok(String::from_utf8_lossy(f).into_owned())
}

/// Push websocket URL.
pub fn websocket_url(fqdn: &str) -> String {
    let mut u = format!("wss://{fqdn}/np/pushNotification");
    u.truncate(127);
    u
}

/// Online id of the user from the SESSION_CREATED notification (`/to/onlineId`).
pub fn notification_online_id(n: &Json) -> Option<String> {
    n.pointer("/to/onlineId").and_then(|v| v.as_cstr()).map(|s| String::from_utf8_lossy(s).into_owned())
}

/// MEMBER_CREATED during start: `/body/data/members/0/deviceUniqueId` as 32 bytes (must be 64 chars).
pub fn notification_member_duid(n: &Json) -> Result<[u8; 32], HpError> {
    let s = n.pointer("/body/data/members/0/deviceUniqueId").and_then(|v| v.as_cstr()).ok_or(HpError::Unknown)?;
    if s.len() != 64 {
        return Err(HpError::Unknown);
    }
    let mut out = [0u8; 32];
    hex_to_bytes(s, &mut out).map_err(|_| HpError::Unknown)?;
    Ok(out)
}

/// CUSTOM_DATA1_UPDATED during start: `/body/data/customData1` (32 chars) decoded.
pub fn notification_customdata1(n: &Json) -> Result<[u8; 16], HpError> {
    let s = n.pointer("/body/data/customData1").and_then(|v| v.as_cstr()).ok_or(HpError::Unknown)?;
    if s.len() != 32 {
        return Err(HpError::Unknown);
    }
    super::message::decode_customdata1(s)
}
