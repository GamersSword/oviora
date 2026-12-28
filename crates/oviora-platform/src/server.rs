//! Network-free logic of `OvioraServer` (`src/platform/OvioraServer.cpp`) and `SecretStore`
//! (`src/platform/SecretStore.cpp`):
//! - Connection code (`YAKAMOZ-SUNUCU-...`) parsing
//! - TLS certificate SHA-256 pinning comparison
//! - Token / session storage format (`dpapi1:` prefix + Base64, without DPAPI syscalls)
//! - Request envelope (`requestBody`), secret splicing (`postSecret`), NPSSO validation
//! - Server API request & response serde models with Qt-compatible defaults
//! - Error code / HTTP status / action → Turkish message mappings
//! - Invite code extraction & invite result messages
//! - Presence text formatting, event formatting, session time warnings
//! - Network test statistics & Turkish advice, problem report redaction (`RedactForReport`)

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use url::Url;
use zeroize::Zeroizing;

use crate::discord::turkish_genitive;
use crate::update::GithubZipAsset;
use crate::util::{
    from_base64, from_base64_url, qround, sha256_hex, simplified, to_base64,
    truncate_utf16_no_split, val_bool, val_i32, val_i64, val_str, val_variant_string,
};

pub const SETTINGS_GROUP: &str = "yakamoz_server";
pub const CONNECTION_CODE_PREFIX: &str = "YAKAMOZ-SUNUCU-";
pub const SECRET_STORE_PREFIX: &str = "dpapi1:";
pub const SECRET_STORE_ENTROPY: &[u8] = b"Oviora/settings/v1";
pub const PS5_TARGET: i32 = 1_000_100;
pub const POLL_MS: i64 = 3_000;
pub const ACCOUNT_MS: i64 = 10_000;
pub const UPDATE_CHECK_MS: i64 = 10 * 60 * 1000;

// ---------------------------------------------------------------- connection code & cert pinning

/// Decoded contents of `sunucu.txt` (`YAKAMOZ-SUNUCU-<base64url json>`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionCode {
    pub server_url: String,
    pub cert_fp: String,
    pub publisher_pub: String,
}

/// Parses a `"YAKAMOZ-SUNUCU-..."` connection code (`OvioraServer::readConnectionCode`, lines 289-310).
/// Requires `v == 3` and `srv` starting with `"https://"`.
pub fn parse_connection_code(code: &str) -> Option<ConnectionCode> {
    let rest = code.strip_prefix(CONNECTION_CODE_PREFIX)?;
    let decoded = from_base64_url(rest);
    let Value::Object(obj) = serde_json::from_slice::<Value>(&decoded).ok()? else {
        return None;
    };
    if val_i32(obj.get("v"), 0) != 3 {
        return None;
    }
    let srv = val_str(obj.get("srv"));
    if !srv.starts_with("https://") {
        return None;
    }
    Some(ConnectionCode {
        server_url: srv,
        cert_fp: val_str(obj.get("fp")).to_lowercase(),
        publisher_pub: val_str(obj.get("pub")),
    })
}

/// Returns `true` if switching to `new_server_url` invalidates an existing session login.
pub fn connection_code_invalidates_session(old_server_url: &str, new_server_url: &str) -> bool {
    old_server_url != new_server_url
}

/// Computes the lowercase hex SHA-256 fingerprint of a DER-encoded X.509 certificate, matching
/// `QSslCertificate::digest(QCryptographicHash::Sha256).toHex()`.
pub fn cert_sha256_hex(cert_der: &[u8]) -> String {
    sha256_hex(cert_der)
}

/// Exact certificate pinning comparison from `OvioraServer::pin` (`OvioraServer.cpp:314-329`).
/// Returns `true` iff `pinned_fp` is non-empty and equals the certificate's SHA-256 hex digest.
pub fn matches_pinned_cert(pinned_fp: &str, peer_cert_der: &[u8]) -> bool {
    !pinned_fp.is_empty() && constant_time_eq_ascii(cert_sha256_hex(peer_cert_der).as_bytes(), pinned_fp.as_bytes())
}

/// Same comparison when the caller already holds the peer certificate's lowercase hex SHA-256.
pub fn matches_pinned_hex(pinned_fp: &str, peer_fp_hex: &str) -> bool {
    !pinned_fp.is_empty() && constant_time_eq_ascii(peer_fp_hex.as_bytes(), pinned_fp.as_bytes())
}

fn constant_time_eq_ascii(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Decision for the two Qt TLS hooks in `OvioraServer::pin` (`sslErrors` and `encrypted`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinEvaluation {
    /// Whether self-signed / TLS errors should be ignored (`if (pinned()) ignoreSslErrors`).
    pub ignore_ssl_errors: bool,
    /// Whether the encrypted connection must be aborted (`if (!fp.isEmpty() && !pinned()) abort`).
    pub abort_on_encrypted: bool,
}

/// Evaluates `OvioraServer::pin` rules against a peer certificate's DER bytes.
pub fn evaluate_cert_pin(pinned_fp: &str, peer_cert_der: &[u8]) -> PinEvaluation {
    let pinned = matches_pinned_cert(pinned_fp, peer_cert_der);
    PinEvaluation {
        ignore_ssl_errors: pinned,
        abort_on_encrypted: !pinned_fp.is_empty() && !pinned,
    }
}

// ---------------------------------------------------------------- token & session storage format

/// Parsed representation of a stored secret string in `platform.ini` (`SecretStore.cpp`, no DPAPI).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoredSecret {
    Empty,
    Plain(String),
    DpapiV1(Vec<u8>),
}

/// Parses a `SecretStore` string (`""`, plain text, or `"dpapi1:<base64>"`).
pub fn parse_stored_secret(stored: &str) -> StoredSecret {
    if stored.is_empty() {
        return StoredSecret::Empty;
    }
    if let Some(rest) = stored.strip_prefix(SECRET_STORE_PREFIX) {
        StoredSecret::DpapiV1(from_base64(rest))
    } else {
        StoredSecret::Plain(stored.to_string())
    }
}

/// Formats DPAPI ciphertext bytes into the `"dpapi1:<base64>"` settings string.
pub fn format_dpapi_secret(ciphertext: &[u8]) -> String {
    format!("{SECRET_STORE_PREFIX}{}", to_base64(ciphertext))
}

/// Matches `SecretStore::needsUpgrade`: on Windows, any non-empty value without `"dpapi1:"`.
pub fn secret_needs_upgrade(stored: &str, is_windows: bool) -> bool {
    is_windows && !stored.is_empty() && !stored.starts_with(SECRET_STORE_PREFIX)
}

/// Account session fields persisted under `[yakamoz_server]` in `platform.ini`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRecord {
    pub server_url: String,
    pub token: String,
    pub user_name: String,
}

impl SessionRecord {
    pub fn account_status(&self) -> &'static str {
        if self.token.is_empty() {
            "none"
        } else {
            "active"
        }
    }

    pub fn signed_in(&self) -> bool {
        !self.server_url.is_empty() && !self.token.is_empty()
    }
}

/// Keys migrated from the old Oviora's settings (`takeOverOldSettings`, `OvioraServer.cpp:226`).
pub fn is_migrated_setting_key(key: &str) -> bool {
    matches!(
        key,
        "srv" | "token" | "user" | "installed_version" | "events_last"
    ) || key.starts_with("notify_")
}

// ---------------------------------------------------------------- request envelope & secret splice

/// Builds the compact JSON body sent by `OvioraServer::requestBody` (`OvioraServer.cpp:339-347`):
/// adds `"a"`, `"client": "win:<installed>"`, and `"token"` (unless empty or already present in `body`).
pub fn build_request_body(
    action: &str,
    mut body: Map<String, Value>,
    installed_version: &str,
    token: Option<&str>,
) -> Vec<u8> {
    body.insert("a".to_string(), json!(action));
    body.insert("client".to_string(), json!(format!("win:{installed_version}")));
    if let Some(tok) = token
        && !tok.is_empty()
        && !body.contains_key("token")
    {
        body.insert("token".to_string(), json!(tok));
    }
    serde_json::to_vec(&Value::Object(body)).unwrap_or_default()
}

/// Validates an NPSSO cookie before `psn_wide_link` (`OvioraServer::wideLinkPsn`, lines 1248-1253).
pub fn validate_npsso(link: i32, signed_in: bool, npsso: &[u8]) -> bool {
    link > 0
        && signed_in
        && (16..=512).contains(&npsso.len())
        && npsso
            .iter()
            .all(|&c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.'))
}

/// Splices a validated ASCII secret field directly into a compact JSON object buffer without going
/// through `serde_json::Value` (`OvioraServer::postSecret`, lines 361-370).
/// The returned `Zeroizing<Vec<u8>>` wipes itself on drop.
pub fn splice_secret_into_request(
    base_json: &[u8],
    key: &str,
    secret: &[u8],
) -> Option<Zeroizing<Vec<u8>>> {
    if !base_json.ends_with(b"}") {
        return None;
    }
    let mut out = Zeroizing::new(Vec::with_capacity(base_json.len() + key.len() + secret.len() + 8));
    out.extend_from_slice(&base_json[..base_json.len() - 1]);
    out.extend_from_slice(b",\"");
    out.extend_from_slice(key.as_bytes());
    out.extend_from_slice(b"\":\"");
    out.extend_from_slice(secret);
    out.extend_from_slice(b"\"}");
    Some(out)
}

/// Resolves a legal page path against `server_url` (or `https://oviora.tr/` when unconfigured).
/// Matches `OvioraServer::legalUrl` (`OvioraServer.cpp:800-804`).
pub fn legal_url(server_url: &str, page: &str) -> String {
    let base_str = if server_url.starts_with("https://") {
        server_url
    } else {
        "https://oviora.tr/"
    };
    Url::parse(base_str)
        .and_then(|base| base.join(page))
        .map(|u| u.to_string())
        .unwrap_or_default()
}

// ---------------------------------------------------------------- answer & Turkish error mapping

/// Parsed server response envelope from `OvioraServer::answer` (`OvioraServer.cpp:389-402`).
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedAnswer {
    pub json: Map<String, Value>,
    pub relogin: bool,
    pub update_required: bool,
    pub error: Option<String>,
}

/// Processes a raw HTTP response body, status code, and optional transport error string, matching
/// `OvioraServer::answer` (`OvioraServer.cpp:389-402`).
pub fn parse_server_answer(
    body: &[u8],
    http_status: i32,
    transport_error: Option<&str>,
    has_token: bool,
) -> ParsedAnswer {
    let mut json = serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    let relogin = val_bool(json.get("relogin"), false) && has_token;
    let update_required = val_bool(json.get("update_required"), false);
    let error = if json.contains_key("error") {
        let msg = val_str(json.get("error"));
        json.insert("http_status".to_string(), json!(http_status));
        Some(msg)
    } else {
        transport_error
            .filter(|s| !s.is_empty())
            .map(|err| format!("Sunucuya ulaşılamadı ({err})"))
    };
    ParsedAnswer {
        json,
        relogin,
        update_required,
        error,
    }
}

/// Client-side error / status conditions mapped to Oviora's exact Turkish UI messages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlatformErrorCode {
    ServerUnreachable(String),
    UnexpectedServerReply,
    AccountDeleteFailed,
    InvalidInviteFormat,
    UpdateSignatureRejected,
    ComponentSignatureRejected,
    ComponentUnavailable,
    WideLinkInvalidNpsso,
    WideLinkSoftFailed,
    LeaseWaitTimeout { host: String },
    SessionEndedByAdmin,
    SessionEndedByHost { host: String },
    HttpStatus(u16),
}

/// Maps a client error code to its Turkish message.
pub fn turkish_error_message(code: &PlatformErrorCode) -> String {
    match code {
        PlatformErrorCode::ServerUnreachable(err) => format!("Sunucuya ulaşılamadı ({err})"),
        PlatformErrorCode::UnexpectedServerReply => {
            "Sunucu beklenmedik bir cevap verdi.".to_string()
        }
        PlatformErrorCode::AccountDeleteFailed => "Hesap silinemedi.".to_string(),
        PlatformErrorCode::InvalidInviteFormat => {
            "Bu bir davet kodu ya da bağlantısı değil.".to_string()
        }
        PlatformErrorCode::UpdateSignatureRejected => {
            "Güncellemenin imzası doğrulanamadı, kurulmadı.".to_string()
        }
        PlatformErrorCode::ComponentSignatureRejected => {
            "İmza doğrulanamadı, indirilmedi.".to_string()
        }
        PlatformErrorCode::ComponentUnavailable => {
            "Bu bileşen sunucudaki sürümde yok; bir sonraki güncellemeyle gelecek.".to_string()
        }
        PlatformErrorCode::WideLinkInvalidNpsso => {
            "Sony girişi okunamadı. Yeniden dene.".to_string()
        }
        PlatformErrorCode::WideLinkSoftFailed => {
            "PSN bağlandı; oyun bilgisi açılamadı, Ayarlar > Hesap'tan tekrar deneyebilirsin."
                .to_string()
        }
        PlatformErrorCode::LeaseWaitTimeout { host } => {
            format!("{host} isteğine cevap vermedi.")
        }
        PlatformErrorCode::SessionEndedByAdmin => {
            "Oturum yönetim sitesinden kapatıldı.".to_string()
        }
        PlatformErrorCode::SessionEndedByHost { host } => {
            format!("{host} oturumu sonlandırdı.")
        }
        PlatformErrorCode::HttpStatus(status) => http_status_turkish(*status).to_string(),
    }
}

/// Fallback Turkish description for HTTP status codes when the server does not supply an `"error"` text.
pub fn http_status_turkish(status: u16) -> &'static str {
    match status {
        400 => "Geçersiz istek.",
        401 => "Oturum süresi doldu, tekrar giriş yap.",
        403 => "Bu işlem için yetkin yok.",
        404 => "İstenen kaynak sunucuda bulunamadı.",
        409 => "Durum değişti, işlem yeniden denenmeli.",
        426 => "Devam etmek için Oviora'yı güncellemelisin.",
        429 => "Çok fazla istek gönderildi, biraz sonra tekrar dene.",
        500 => "Sunucuda beklenmeyen bir hata oluştu.",
        502..=504 => "Sunucuya şu an ulaşılamıyor, biraz sonra tekrar dene.",
        _ => "Sunucu beklenmedik bir cevap verdi.",
    }
}

/// Returns the Turkish failure dialog title for each `OvioraServer` API action.
pub fn action_failure_title(action: &str, self_target: bool) -> &'static str {
    match action {
        "register" => "Kayıt olunamadı",
        "login" => "Giriş yapılamadı",
        "invite" => "Davet bağlantısı alınamadı",
        "invite_approve" => "Davet ayarı değiştirilemedi",
        "invite_accept" => "Davet kullanılamadı",
        "history" => "Oturum geçmişi alınamadı",
        "psn_url" | "psn_link" => "PSN hesabı bağlanamadı",
        "psn_unlink" => "PSN hesabı kaldırılamadı",
        "psn_wide_link" => "Oyun bilgisi açılamadı",
        "psn_wide_unlink" => "Oyun bilgisi kapatılamadı",
        "psn_account_remove" => "PSN hesabı silinemedi",
        "consoles_refresh" => "Konsollar yenilenemedi",
        "console_rename" => "Konsolun adı değiştirilemedi",
        "friend_add" => "Arkadaş eklenemedi",
        "friend_accept" => "İstek kabul edilemedi",
        "friend_remove" => "Arkadaşlık kaldırılamadı",
        "group_create" => "Grup kurulamadı",
        "group_rename" => "Grubun adı değiştirilemedi",
        "group_add" => "Gruba eklenemedi",
        "group_remove" => {
            if self_target {
                "Gruptan ayrılınamadı"
            } else {
                "Gruptan çıkarılamadı"
            }
        }
        "group_delete" => "Grup silinemedi",
        "share" => "Paylaşım değiştirilemedi",
        "kick" => "Çıkarılamadı",
        "share_rules" => "Kurallar kaydedilemedi",
        "play_invite" => "Çağrılamadı",
        "lease_answer" | "extend_answer" => "Cevap gönderilemedi",
        "extend_ask" => "Ek süre istenemedi",
        "lease" => "Bağlanılamadı",
        "queue" => {
            if self_target {
                "Sıraya girilemedi"
            } else {
                "Sıradan çıkılamadı"
            }
        }
        _ => "İşlem başarısız",
    }
}

/// Checks if a `groups` failure indicates an older server without friend groups (`OvioraServer.cpp:1549`).
pub fn is_groups_unsupported(http_status: i32, relogin: bool) -> bool {
    (http_status == 400 || http_status == 404) && !relogin
}

/// Checks if an `events` failure indicates an older server without events (`OvioraServer.cpp:2814`).
pub fn is_events_unsupported(reply: &Map<String, Value>) -> bool {
    reply.contains_key("error")
        && !reply.contains_key("events")
        && !val_bool(reply.get("relogin"), false)
}

/// Checks if a failed `lease` should be retried once (`OvioraServer.cpp:1956`).
pub fn lease_should_retry_on_conflict(http_status: i32, already_retried: bool) -> bool {
    !already_retried && http_status == 409
}

/// Checks if a failed group `msg_send` should retry with refreshed members/keys (`MessageCenter.cpp:497`).
pub fn group_send_should_retry(reply: &Map<String, Value>, already_retried: bool) -> bool {
    !already_retried
        && (reply.contains_key("not_member") || val_i32(reply.get("http_status"), 0) == 409)
}

// ---------------------------------------------------------------- API request & response models

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthRequest {
    pub user: String,
    pub pass: String,
    pub token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invite: Option<String>,
}

impl AuthRequest {
    pub fn new(name: &str, password: &str, invite_raw: &str) -> Self {
        Self {
            user: name.trim().to_string(),
            pass: password.to_string(),
            token: String::new(),
            invite: invite_code(invite_raw),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InviteResult {
    #[serde(default)]
    pub from: String,
    #[serde(default)]
    pub status: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoginReply {
    #[serde(default)]
    pub token: String,
    #[serde(default)]
    pub user: String,
    #[serde(default)]
    pub invite: Option<InviteResult>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InviteReply {
    #[serde(default)]
    pub code: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub url_ip: String,
    #[serde(default)]
    pub approve: bool,
    #[serde(default)]
    pub uses: i64,
}

impl InviteReply {
    /// Shareable URL used for the QR code (`url` preferred, fallback to `url_ip`, `OvioraServer.cpp:643`).
    pub fn share_url(&self) -> &str {
        if self.url.is_empty() {
            &self.url_ip
        } else {
            &self.url
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryRequest {
    pub limit: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<i64>,
}

impl HistoryRequest {
    pub fn page(more: bool, next_before: i64) -> Self {
        Self {
            limit: 30,
            before: if more && next_before > 0 {
                Some(next_before)
            } else {
                None
            },
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct HistoryReply {
    #[serde(default)]
    pub sessions: Vec<Value>,
    #[serde(default)]
    pub more: bool,
    #[serde(default)]
    pub next_before: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShareTitle {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShareRulesRequest {
    pub duid: String,
    pub friend: String,
    pub limit_min: i32,
    pub ask_first: bool,
    pub titles: Vec<ShareTitle>,
    pub hours: String,
    pub days: i32,
    pub rest_on_end: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseRequest {
    pub host: String,
    pub duid: String,
    pub sid: String,
    pub relay: i32,
}

impl LeaseRequest {
    pub fn new(host: &str, duid: &str, sid: &str) -> Self {
        Self {
            host: host.to_string(),
            duid: duid.to_string(),
            sid: sid.to_string(),
            relay: 1,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseReply {
    #[serde(default)]
    pub mode: String,
    #[serde(default)]
    pub token: String,
    #[serde(default)]
    pub account_id: String,
    #[serde(default)]
    pub duid: String,
    #[serde(default)]
    pub nickname: String,
    #[serde(default)]
    pub relay: bool,
    #[serde(default)]
    pub ask_wait: bool,
    #[serde(default)]
    pub error: String,
    #[serde(default)]
    pub http_status: i32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConsoleAppRequest {
    pub duid: String,
    pub app_name: String,
    pub title_id: String,
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

impl ConsoleAppRequest {
    pub fn new(
        duid: &str,
        app_name: &str,
        title_id: &str,
        state: &str,
        console_name: &str,
    ) -> Self {
        Self {
            duid: duid.to_string(),
            app_name: truncate_utf16_no_split(app_name, 128).to_string(),
            title_id: title_id.to_string(),
            state: state.to_string(),
            name: if console_name.is_empty() {
                None
            } else {
                Some(truncate_utf16_no_split(console_name, 64).to_string())
            },
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Presence {
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub game: String,
    #[serde(default)]
    pub host: String,
    #[serde(default)]
    pub own: bool,
    #[serde(default)]
    pub since: i64,
}

impl Presence {
    /// Matches `presenceOf` (`OvioraServer.cpp:1367-1374`): falls back to `online` bool when
    /// `presence.state` is empty (older server).
    pub fn from_entry(entry: &Value) -> Self {
        let obj = entry.as_object();
        let p = obj
            .and_then(|o| o.get("presence"))
            .and_then(Value::as_object);
        let state = val_str(p.and_then(|o| o.get("state")));
        if state.is_empty() {
            let online = val_bool(obj.and_then(|o| o.get("online")), false);
            Self {
                state: if online { "online" } else { "offline" }.to_string(),
                game: String::new(),
                host: String::new(),
                own: false,
                since: 0,
            }
        } else {
            Self {
                state,
                game: val_str(p.and_then(|o| o.get("game"))),
                host: val_str(p.and_then(|o| o.get("host"))),
                own: val_bool(p.and_then(|o| o.get("own")), false),
                since: val_i64(p.and_then(|o| o.get("since"))),
            }
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PsnLinkEntry {
    #[serde(default)]
    pub id: i32,
    #[serde(default)]
    pub n: i32,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub online_id: String,
    #[serde(default)]
    pub account_id: String,
    #[serde(default)]
    pub primary: bool,
    #[serde(default)]
    pub linked: i64,
    #[serde(default)]
    pub consoles: i32,
    #[serde(default)]
    pub wide: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FriendEntry {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub online: bool,
    #[serde(default)]
    pub shares: Vec<String>,
    /// The profile picture's name on the server ("" none)
    #[serde(default)]
    pub avatar: String,
    #[serde(default)]
    pub presence: Presence,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupMember {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub added: i64,
    #[serde(default)]
    pub me: bool,
    #[serde(default)]
    pub friend: bool,
    #[serde(default)]
    pub avatar: String,
    #[serde(default)]
    pub presence: Presence,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupEntry {
    #[serde(default)]
    pub id: i32,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub owner: String,
    #[serde(default)]
    pub mine: bool,
    #[serde(default)]
    pub created: i64,
    #[serde(default)]
    pub members: Vec<GroupMember>,
    #[serde(default)]
    pub playing: i32,
}

/// Normalized account view matching `OvioraServer::takeAccount` + `psnLinks` + `friends`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AccountView {
    pub user: String,
    /// The own profile picture, and where it is from: "own", "psn", "none" (taken away), "" (never had one).
    /// None: the server does not know profile pictures yet
    pub avatar: String,
    pub avatar_source: Option<String>,
    pub psn_linked: bool,
    pub psn_account_id: String,
    pub psn_links: Vec<PsnLinkEntry>,
    pub psn_links_max: i32,
    pub consoles: Vec<Value>,
    pub available: Vec<Value>,
    pub friends: Vec<FriendEntry>,
    pub incoming: Vec<String>,
    pub outgoing: Vec<String>,
    pub update_required: bool,
    pub warning: Option<String>,
    pub psn_link_again: bool,
    pub psn_link_id: i32,
}

/// Parses an account JSON reply with exact fallback behavior for older servers
/// (`OvioraServer.cpp:1052-1070, 1400-1408`).
pub fn parse_account_view(reply: &Value) -> Option<AccountView> {
    let obj = reply.as_object()?;
    if !obj.contains_key("user") {
        return None;
    }
    let psn_linked = val_bool(obj.get("psn"), false);
    let psn_account_id = val_str(obj.get("psn_account"));
    let consoles = obj
        .get("consoles")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let available = obj
        .get("available")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let psn_links = if let Some(Value::Array(arr)) = obj.get("psn_links") {
        arr.iter()
            .map(|v| {
                let o = v.as_object();
                PsnLinkEntry {
                    id: val_i32(o.and_then(|m| m.get("id")), 0),
                    n: val_i32(o.and_then(|m| m.get("n")), 0),
                    name: val_str(o.and_then(|m| m.get("name"))),
                    online_id: val_str(o.and_then(|m| m.get("online_id"))),
                    account_id: val_str(o.and_then(|m| m.get("account_id"))),
                    primary: val_bool(o.and_then(|m| m.get("primary")), false),
                    linked: val_i64(o.and_then(|m| m.get("linked"))),
                    consoles: val_i32(o.and_then(|m| m.get("consoles")), 0),
                    wide: val_str(o.and_then(|m| m.get("wide"))),
                }
            })
            .collect()
    } else if psn_linked {
        vec![PsnLinkEntry {
            id: 0,
            n: 1,
            name: "PSN".to_string(),
            online_id: String::new(),
            account_id: psn_account_id.clone(),
            primary: true,
            linked: 0,
            consoles: consoles.len() as i32,
            wide: String::new(),
        }]
    } else {
        Vec::new()
    };
    let psn_links_max = if obj.contains_key("psn_links_max") {
        val_i32(obj.get("psn_links_max"), 1)
    } else {
        1
    };
    let friends = obj
        .get("friends")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|v| {
                    let o = v.as_object();
                    let shares = o
                        .and_then(|m| m.get("shares"))
                        .and_then(Value::as_array)
                        .map(|s| s.iter().map(|x| val_str(Some(x))).collect())
                        .unwrap_or_default();
                    FriendEntry {
                        name: val_str(o.and_then(|m| m.get("name"))),
                        online: val_bool(o.and_then(|m| m.get("online")), false),
                        shares,
                        avatar: val_str(o.and_then(|m| m.get("avatar"))),
                        presence: Presence::from_entry(v),
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    let str_list = |key: &str| -> Vec<String> {
        obj.get(key)
            .and_then(Value::as_array)
            .map(|a| a.iter().map(|x| val_str(Some(x))).collect())
            .unwrap_or_default()
    };
    Some(AccountView {
        user: val_str(obj.get("user")),
        avatar: val_str(obj.get("avatar")),
        avatar_source: obj.get("avatar_source").map(|v| val_str(Some(v))),
        psn_linked,
        psn_account_id,
        psn_links,
        psn_links_max,
        consoles,
        available,
        friends,
        incoming: str_list("incoming"),
        outgoing: str_list("outgoing"),
        update_required: val_bool(obj.get("update_required"), false),
        warning: obj.get("warning").map(|v| val_str(Some(v))),
        psn_link_again: val_bool(obj.get("psn_link_again"), false),
        psn_link_id: val_i32(obj.get("psn_link_id"), 0),
    })
}

/// Normalized `groups` reply (`OvioraServer::takeGroups` + `groups()`, lines 1444-1460, 1574-1590).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GroupsView {
    pub groups: Vec<GroupEntry>,
    pub groups_max: i32,
    pub group_members_max: i32,
    pub created_group_id: i32,
}

pub fn parse_groups_view(reply: &Value) -> Option<GroupsView> {
    let obj = reply.as_object()?;
    if !obj.contains_key("groups") {
        return None;
    }
    let groups = obj
        .get("groups")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|v| {
                    let o = v.as_object();
                    let mut playing = 0i32;
                    let members = o
                        .and_then(|m| m.get("members"))
                        .and_then(Value::as_array)
                        .map(|ms| {
                            ms.iter()
                                .map(|mv| {
                                    let mo = mv.as_object();
                                    let me = val_bool(mo.and_then(|x| x.get("me")), false);
                                    let presence = Presence::from_entry(mv);
                                    if !me && presence.state == "playing" {
                                        playing += 1;
                                    }
                                    GroupMember {
                                        name: val_str(mo.and_then(|x| x.get("name"))),
                                        role: val_str(mo.and_then(|x| x.get("role"))),
                                        added: val_i64(mo.and_then(|x| x.get("added"))),
                                        me,
                                        friend: val_bool(mo.and_then(|x| x.get("friend")), false),
                                        avatar: val_str(mo.and_then(|x| x.get("avatar"))),
                                        presence,
                                    }
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    GroupEntry {
                        id: val_i32(o.and_then(|m| m.get("id")), 0),
                        name: val_str(o.and_then(|m| m.get("name"))),
                        owner: val_str(o.and_then(|m| m.get("owner"))),
                        mine: val_bool(o.and_then(|m| m.get("mine")), false),
                        created: val_i64(o.and_then(|m| m.get("created"))),
                        members,
                        playing,
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    Some(GroupsView {
        groups,
        groups_max: val_i32(obj.get("groups_max"), 20),
        group_members_max: val_i32(obj.get("group_members_max"), 20),
        created_group_id: val_i32(obj.get("group"), 0),
    })
}

/// Resolves the running game title id for `duid` (`OvioraServer::runningTitleId`, lines 477-496).
pub fn running_title_id(
    duid: &str,
    lan_title_ids: &HashMap<String, String>,
    account: &AccountView,
) -> Option<String> {
    if duid.is_empty() {
        return None;
    }
    if let Some(lan) = lan_title_ids.get(&duid.to_lowercase())
        && !lan.is_empty()
    {
        return Some(lan.clone());
    }
    for list in [&account.available, &account.consoles] {
        for v in list {
            let Some(o) = v.as_object() else { continue };
            if val_str(o.get("duid")).eq_ignore_ascii_case(duid) {
                let t = val_str(
                    o.get("app")
                        .and_then(Value::as_object)
                        .and_then(|a| a.get("title_id")),
                );
                if !t.is_empty() {
                    return Some(t);
                }
            }
        }
    }
    None
}

/// Parsed server `update` action reply (`OvioraServer::serverCheckUpdate`, lines 2278-2310).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServerUpdateReply {
    pub none: bool,
    pub version: String,
    pub notes: String,
    pub manifest: String,
    pub sig: String,
    pub github: Option<GithubZipAsset>,
}

pub fn parse_server_update_reply(reply: &Value) -> ServerUpdateReply {
    let obj = reply.as_object();
    let none = val_bool(obj.and_then(|o| o.get("none")), false);
    let version = val_str(obj.and_then(|o| o.get("version")));
    let notes = val_str(obj.and_then(|o| o.get("notes")));
    let manifest = val_str(obj.and_then(|o| o.get("manifest")));
    let sig = val_str(obj.and_then(|o| o.get("sig")));
    let github = obj
        .and_then(|o| o.get("github"))
        .and_then(Value::as_object)
        .filter(|gh| !gh.is_empty())
        .and_then(|gh| {
            let zip = val_str(gh.get("zip"));
            let size = val_i64(gh.get("size"));
            let gh_ver = val_str(gh.get("version"));
            if zip.starts_with("https://github.com/")
                && size >= 22
                && (none || gh_ver > version)
            {
                Some(GithubZipAsset {
                    url: zip,
                    size,
                    version: Some(gh_ver),
                })
            } else {
                None
            }
        });
    ServerUpdateReply {
        none,
        version,
        notes,
        manifest,
        sig,
        github,
    }
}

/// Parsed `poll` session info and time-remaining warnings (`OvioraServer::takeSessionInfo`, lines 1867-1890).
#[derive(Debug, Clone, PartialEq)]
pub struct SessionPollInfo {
    pub kick: bool,
    pub kick_reason: String,
    pub kick_text: String,
    pub remaining_s: i32,
    pub allowed_games: Vec<String>,
    pub game_warning: Option<Map<String, Value>>,
    pub rest_on_end: bool,
    pub warning_minute_mark: Option<i32>,
    pub warning_message: Option<String>,
}

pub fn parse_session_poll(
    reply: &Value,
    session_host: &str,
    session_warned: &mut i32,
) -> SessionPollInfo {
    let obj = reply.as_object();
    let kick = val_bool(obj.and_then(|o| o.get("kick")), false);
    let kick_reason = val_str(obj.and_then(|o| o.get("reason")));
    let kick_text = val_str(obj.and_then(|o| o.get("text"))).trim().to_string();
    let remaining_s = match obj.and_then(|o| o.get("remaining_s")) {
        Some(v) => val_i32(Some(v), 0),
        None => -1,
    };
    let allowed_games = obj
        .and_then(|o| o.get("allowed_games"))
        .and_then(Value::as_array)
        .map(|a| a.iter().map(|v| val_str(Some(v))).collect())
        .unwrap_or_default();
    let game_warning = obj
        .and_then(|o| o.get("game_warning"))
        .and_then(Value::as_object)
        .filter(|m| !m.is_empty())
        .cloned();
    let rest_on_end = val_bool(obj.and_then(|o| o.get("rest_on_end")), false);

    let mut warning_minute_mark = None;
    let mut warning_message = None;
    if !kick {
        for mark in [600, 300, 60] {
            if remaining_s > 0
                && remaining_s <= mark
                && (*session_warned == 0 || *session_warned > mark)
            {
                *session_warned = mark;
                warning_minute_mark = Some(mark / 60);
                warning_message = Some(format!(
                    "{} dakikan kaldı. Ctrl+O > Ek süre iste ile {}'den süre isteyebilirsin.",
                    mark / 60,
                    session_host
                ));
                break;
            }
        }
    }

    SessionPollInfo {
        kick,
        kick_reason,
        kick_text,
        remaining_s,
        allowed_games,
        game_warning,
        rest_on_end,
        warning_minute_mark,
        warning_message,
    }
}

// ---------------------------------------------------------------- invite code & messages

/// Extracts and normalizes an invite code from a typed code or full invite URL
/// (`OvioraServer::inviteCode`, lines 598-610).
pub fn invite_code(code_or_link: &str) -> Option<String> {
    let text = code_or_link.trim();
    if text.is_empty() {
        return None;
    }
    let extracted = extract_invite_from_link(text).unwrap_or(text);
    let cleaned: String = extracted
        .to_uppercase()
        .chars()
        .filter(|&c| c != '-' && c != ' ')
        .collect();
    if (4..=16).contains(&cleaned.len())
        && cleaned
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
    {
        Some(cleaned)
    } else {
        None
    }
}

fn extract_invite_from_link(text: &str) -> Option<&str> {
    let bytes = text.as_bytes();
    let mut pos = 0usize;
    while let Some(rel) = text[pos..].find("davet") {
        let idx = pos + rel;
        let after_davet = idx + 5;
        let cap_start = if bytes.get(after_davet).is_some_and(|&b| b == b'/' || b == b'=') {
            Some(after_davet + 1)
        } else if text[after_davet..].starts_with(".php?k=") {
            Some(after_davet + 7)
        } else {
            None
        };
        if let Some(start) = cap_start {
            let mut end = start;
            while end < bytes.len()
                && end - start < 16
                && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'-')
            {
                end += 1;
            }
            if end - start >= 4 {
                return Some(&text[start..end]);
            }
        }
        pos = idx + 1;
    }
    None
}

/// UI notification emitted by `OvioraServer::tellInviteResult` (lines 721-737).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InviteFeedback {
    Toast { title: String, text: String },
    Dialog { title: String, text: String },
}

pub fn format_invite_result(invite: &InviteResult) -> Option<InviteFeedback> {
    match invite.status.as_str() {
        "friends" => Some(InviteFeedback::Toast {
            title: "Artık arkadaşsınız".to_string(),
            text: format!("{} ile arkadaş oldunuz.", invite.from),
        }),
        "requested" => Some(InviteFeedback::Toast {
            title: "Arkadaşlık isteği gönderildi".to_string(),
            text: format!("{} onaylayınca arkadaş olacaksınız.", invite.from),
        }),
        "already" => Some(InviteFeedback::Toast {
            title: "Zaten arkadaşsınız".to_string(),
            text: format!("{} ile zaten arkadaştınız.", invite.from),
        }),
        "self" => Some(InviteFeedback::Dialog {
            title: "Davet kodu".to_string(),
            text: "Bu senin kendi davet kodun.".to_string(),
        }),
        "invalid" => Some(InviteFeedback::Dialog {
            title: "Davet kodu".to_string(),
            text: "Davet kodu geçersiz ya da eskimiş; hesabın yine de hazır.".to_string(),
        }),
        _ => None,
    }
}

// ---------------------------------------------------------------- presence & event formatting

/// Formats a friend's presence into one Turkish line (`OvioraServer::presenceText`, lines 1478-1533).
pub fn presence_text(presence: &Presence, hide_names: bool, now_secs: i64) -> String {
    if presence.state == "playing" {
        let game = simplified(&presence.game);
        let host = simplified(&presence.host);
        let mut line = if presence.own {
            if game.is_empty() {
                "Kendi PS5'inde oynuyor".to_string()
            } else {
                format!("Kendi PS5'inde oynuyor: {game}")
            }
        } else {
            let mut l = if game.is_empty() {
                "Oynuyor".to_string()
            } else {
                format!("Oynuyor: {game}")
            };
            if !host.is_empty() {
                let where_text = if hide_names {
                    "Bir arkadaşının PS5'inde".to_string()
                } else {
                    format!("{} PS5'inde", turkish_genitive(&host))
                };
                l.push_str(" · ");
                l.push_str(&where_text);
            }
            l
        };
        if presence.since > 0 && now_secs > presence.since {
            let m = ((now_secs - presence.since) / 60).max(1);
            let h = m / 60;
            line.push_str(" · ");
            if h > 0 {
                if m % 60 != 0 {
                    line.push_str(&format!("{h} sa {} dk", m % 60));
                } else {
                    line.push_str(&format!("{h} sa"));
                }
            } else {
                line.push_str(&format!("{m} dk"));
            }
        }
        return line;
    }
    if presence.state == "online" {
        return "Çevrimiçi".to_string();
    }
    if presence.since <= 0 || now_secs < presence.since {
        return "Çevrimdışı".to_string();
    }
    let ago = now_secs - presence.since;
    let when = if ago < 60 {
        "az önce".to_string()
    } else if ago < 3600 {
        format!("{} dk önce", ago / 60)
    } else if ago < 86_400 {
        format!("{} sa önce", ago / 3600)
    } else {
        format!("{} gün önce", ago / 86_400)
    };
    format!("Çevrimdışı · {when}")
}

/// A pending owner approval ask extracted from `lease_ask` / `extend_ask` events.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingAsk {
    pub key: String,
    pub kind: String,
    pub guest: String,
    pub console: String,
    pub duid: String,
    pub sid: String,
}

/// Parsed server notification event (`OvioraServer::takeEvent`, lines 2835-2949).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedEvent {
    pub event_type: String,
    pub title: String,
    pub text: String,
    pub at_ms: i64,
    pub pending_ask: Option<PendingAsk>,
    pub should_refresh_groups: bool,
    pub should_retry_waiting_lease: bool,
    pub reset_session_warned: bool,
}

fn event_field(e: &Map<String, Value>, key: &str) -> String {
    if e.contains_key(key) {
        val_variant_string(e.get(key))
    } else {
        val_variant_string(
            e.get("data")
                .and_then(Value::as_object)
                .and_then(|d| d.get(key)),
        )
    }
}

pub fn parse_event(event: &Value, now_ms: i64) -> Option<ParsedEvent> {
    let e = event.as_object()?;
    let event_type = val_str(e.get("type"));
    let mut pending_ask = None;
    let mut should_refresh_groups = false;
    let mut should_retry_waiting_lease = false;
    let mut reset_session_warned = false;

    let (title, mut text) = match event_type.as_str() {
        "friend_request" => (
            "Arkadaşlık isteği".to_string(),
            format!("{} seni arkadaş olarak eklemek istiyor.", event_field(e, "from")),
        ),
        "friend_accepted" => (
            "Arkadaşlık kabul edildi".to_string(),
            format!("{} isteğini kabul etti.", event_field(e, "by")),
        ),
        "share_granted" => (
            "Yeni PS5 paylaşımı".to_string(),
            format!(
                "{}, {} adlı PS5'ini seninle paylaştı.",
                event_field(e, "owner"),
                event_field(e, "console")
            ),
        ),
        "session_started" => (
            "PS5'inde oturum başladı".to_string(),
            format!(
                "{}, {} adlı PS5'inde oynamaya başladı.",
                event_field(e, "guest"),
                event_field(e, "console")
            ),
        ),
        "play_invite" => (
            "PS5 boş, gel oyna".to_string(),
            format!(
                "{}, {} adlı PS5'ine seni çağırıyor.",
                event_field(e, "owner"),
                event_field(e, "console")
            ),
        ),
        "console_free" => (
            "PS5 boşaldı".to_string(),
            format!(
                "{} ({}) artık boşta, bağlanabilirsin.",
                event_field(e, "console"),
                event_field(e, "owner")
            ),
        ),
        "group_added" => {
            should_refresh_groups = true;
            (
                "Yeni grup".to_string(),
                format!(
                    "{} seni {} grubuna ekledi.",
                    event_field(e, "by"),
                    event_field(e, "group_name")
                ),
            )
        }
        "lease_ask" | "extend_ask" => {
            let lease = event_type == "lease_ask";
            let title = if lease {
                "Bağlanma isteği"
            } else {
                "Ek süre isteği"
            };
            let guest = event_field(e, "guest");
            let console = event_field(e, "console");
            let text = if lease {
                format!("{guest}, {console} adlı PS5'ine bağlanmak istiyor.")
            } else {
                format!("{guest}, {console} adlı PS5'inde ek süre istiyor.")
            };
            let mut t = val_i64(e.get("t"));
            if t > 0 && t < 100_000_000_000 {
                t *= 1000;
            }
            if t <= 0 || now_ms - t < 10 * 60 * 1000 {
                let duid = event_field(e, "duid");
                let sid = event_field(e, "sid");
                let id_part = if lease { &duid } else { &sid };
                pending_ask = Some(PendingAsk {
                    key: format!("{event_type}/{guest}/{id_part}"),
                    kind: if lease { "lease" } else { "extend" }.to_string(),
                    guest,
                    console,
                    duid,
                    sid,
                });
            }
            (title.to_string(), text)
        }
        "lease_answer" => {
            let ok_str = event_field(e, "ok");
            let ok = ok_str == "true" || ok_str == "1";
            should_retry_waiting_lease = true;
            let owner = event_field(e, "owner");
            if ok {
                (
                    "İzin verildi".to_string(),
                    format!("{owner} bağlanmana izin verdi."),
                )
            } else {
                (
                    "İzin verilmedi".to_string(),
                    format!("{owner} bu sefer izin vermedi."),
                )
            }
        }
        "extend_answer" => {
            let ok_str = event_field(e, "ok");
            let ok = ok_str == "true" || ok_str == "1";
            reset_session_warned = true;
            let owner = event_field(e, "owner");
            if ok {
                (
                    "Ek süre verildi".to_string(),
                    format!("{owner} sana {} dakika daha verdi.", event_field(e, "minutes")),
                )
            } else {
                (
                    "Ek süre verilmedi".to_string(),
                    format!("{owner} ek süre vermedi."),
                )
            }
        }
        "session_rule" => {
            let guest = event_field(e, "guest");
            let console = event_field(e, "console");
            let text = if event_field(e, "reason") == "game" {
                format!("{guest}, izin vermediğin bir oyunu açtığı için {console} oturumu kapandı.")
            } else {
                format!("{guest} için verdiğin süre doldu; {console} oturumu kapandı.")
            };
            ("Oturum kapandı".to_string(), text)
        }
        "kicked" => (
            "Oturumdan çıkarıldın".to_string(),
            format!(
                "{} seni {} adlı PS5'ten çıkardı.",
                event_field(e, "by"),
                event_field(e, "console")
            ),
        ),
        _ => return None,
    };

    let override_text = val_str(e.get("text"));
    if !override_text.is_empty() {
        text = override_text;
    }

    let mut at_ms = val_i64(e.get("t"));
    if at_ms == 0 {
        at_ms = val_i64(e.get("time"));
    }
    if at_ms == 0 {
        at_ms = val_i64(e.get("at"));
    }
    if at_ms > 0 && at_ms < 100_000_000_000 {
        at_ms *= 1000;
    }
    if at_ms <= 0 {
        at_ms = now_ms;
    }

    Some(ParsedEvent {
        event_type,
        title,
        text,
        at_ms,
        pending_ask,
        should_refresh_groups,
        should_retry_waiting_lease,
        reset_session_warned,
    })
}

// ---------------------------------------------------------------- network test & report redaction

/// Computed network test summary (`OvioraServer::finishNetworkTest`, lines 1752-1789).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkTestResult {
    pub rtt_ms: i32,
    pub jitter_ms: i32,
    pub lost: i32,
    pub verdict: String,
    pub advice: Vec<String>,
}

pub fn evaluate_network_test(
    connection: &str,
    band: Option<&str>,
    signal: Option<i32>,
    rtts_ms: &[f64],
    lost: i32,
) -> NetworkTestResult {
    let mut rtt = 0.0f64;
    let mut jitter = 0.0f64;
    if !rtts_ms.is_empty() {
        let mut sorted = rtts_ms.to_vec();
        sorted.sort_by(|a, b| a.total_cmp(b));
        rtt = sorted[sorted.len() / 2];
        for i in 1..rtts_ms.len() {
            jitter += (rtts_ms[i] - rtts_ms[i - 1]).abs();
        }
        if rtts_ms.len() > 1 {
            jitter /= (rtts_ms.len() - 1) as f64;
        }
    }
    let rtt_rounded = qround(rtt);
    let jitter_rounded = qround(jitter);
    let wifi = connection == "wifi";
    let mut advice = Vec::new();
    if wifi && band.is_some_and(|b| b.starts_with("2,4")) {
        advice.push(
            "2,4 GHz Wi-Fi'ye bağlısın; varsa modemin 5 GHz ağına geç, akış belirgin şekilde düzelir."
                .to_string(),
        );
    }
    if wifi && let Some(sig) = signal && sig < 55 {
        advice.push(format!(
            "Wi-Fi sinyali zayıf (%{sig}): modeme yaklaş ya da kablo kullan."
        ));
    }
    if rtts_ms.is_empty() {
        advice.push(
            "Oviora sunucusuna ulaşılamadı: internet bağlantın kopmuş ya da sunucu bir süreliğine kapalı olabilir."
                .to_string(),
        );
    } else {
        if jitter > 15.0 {
            advice.push(format!(
                "Bağlantı dalgalı (ortalama ±{jitter_rounded} ms): arka planda indirme, güncelleme ya da yayın varsa durdur."
            ));
        }
        if rtt > 120.0 {
            advice.push(format!(
                "İnternet gecikmesi yüksek ({rtt_rounded} ms); internet üzerinden oynarken 720p ve daha düşük bit hızı daha akıcı olur."
            ));
        }
        if lost > 0 {
            advice.push(format!(
                "{lost} istek cevapsız kaldı; bağlantıda kopmalar olabilir."
            ));
        }
    }
    let verdict = if advice.is_empty() {
        "Bağlantın oyun için uygun görünüyor."
    } else {
        "Akışı etkileyebilecek şeyler var:"
    }
    .to_string();
    NetworkTestResult {
        rtt_ms: rtt_rounded,
        jitter_ms: jitter_rounded,
        lost,
        verdict,
        advice,
    }
}

/// Normalizes a problem-report kind (`OvioraServer::sendReport`, lines 3100-3101).
pub fn normalize_report_kind(kind: &str) -> &'static str {
    match kind {
        "baglanti" => "baglanti",
        "goruntu" => "goruntu",
        "ses" => "ses",
        "altyazi" => "altyazi",
        _ => "diger",
    }
}

/// Redacts tokens, secrets, JWTs, Windows user paths, and long numeric IDs from logs before sending
/// a problem report (`RedactForReport` in `OvioraServer.cpp:3073-3094`).
pub fn redact_for_report(text: &str, oviora_token: &str) -> String {
    let mut s = if !oviora_token.is_empty() {
        text.replace(oviora_token, "<redacted-token>")
    } else {
        text.to_string()
    };
    s = redact_labelled(&s);
    s = redact_bearer(&s);
    s = redact_jwt(&s);
    s = redact_b64(&s);
    s = redact_user_dir(&s);
    s = redact_long_digits(&s);
    s
}

fn is_ascii_ws(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)
}

fn redact_labelled(input: &str) -> String {
    // Alternation order from OvioraServer.cpp:3078 (longest conflicting keys checked first).
    const KEYS: &[&str] = &[
        "access_token",
        "refresh_token",
        "authorization",
        "account_id",
        "accountid",
        "password",
        "token",
        "npsso",
        "sifre",
        "code",
        "pass",
    ];
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < bytes.len() {
        let mut matched = None;
        for &key in KEYS {
            if i + key.len() <= bytes.len()
                && bytes[i..i + key.len()].eq_ignore_ascii_case(key.as_bytes())
            {
                let mut j = i + key.len();
                if j < bytes.len() && (bytes[j] == b'"' || bytes[j] == b'\'') {
                    j += 1;
                }
                while j < bytes.len() && is_ascii_ws(bytes[j]) {
                    j += 1;
                }
                if j < bytes.len() && (bytes[j] == b':' || bytes[j] == b'=') {
                    j += 1;
                    while j < bytes.len() && is_ascii_ws(bytes[j]) {
                        j += 1;
                    }
                    if j < bytes.len() && (bytes[j] == b'"' || bytes[j] == b'\'') {
                        j += 1;
                    }
                    let val_start = j;
                    while j < bytes.len()
                        && !is_ascii_ws(bytes[j])
                        && !matches!(bytes[j], b'"' | b'\'' | b',' | b';' | b'&')
                    {
                        j += 1;
                    }
                    if j > val_start {
                        matched = Some((val_start, j));
                        break;
                    }
                }
            }
        }
        if let Some((prefix_end, match_end)) = matched {
            out.push_str(&input[i..prefix_end]);
            out.push_str("<redacted>");
            i = match_end;
        } else {
            let ch = input[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn redact_bearer(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if i + 6 <= bytes.len() && bytes[i..i + 6].eq_ignore_ascii_case(b"bearer") {
            let mut j = i + 6;
            while j < bytes.len() && is_ascii_ws(bytes[j]) {
                j += 1;
            }
            if j > i + 6 {
                let val_start = j;
                while j < bytes.len() && !is_ascii_ws(bytes[j]) {
                    j += 1;
                }
                if j > val_start {
                    out.push_str(&input[i..val_start]);
                    out.push_str("<redacted>");
                    i = j;
                    continue;
                }
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn is_jwt_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

fn redact_jwt(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if is_jwt_char(bytes[i]) {
            let mut p1 = i;
            while p1 < bytes.len() && is_jwt_char(bytes[p1]) {
                p1 += 1;
            }
            if p1 - i >= 10 && bytes.get(p1) == Some(&b'.') {
                let s2 = p1 + 1;
                let mut p2 = s2;
                while p2 < bytes.len() && is_jwt_char(bytes[p2]) {
                    p2 += 1;
                }
                if p2 - s2 >= 10 && bytes.get(p2) == Some(&b'.') {
                    let s3 = p2 + 1;
                    let mut p3 = s3;
                    while p3 < bytes.len() && is_jwt_char(bytes[p3]) {
                        p3 += 1;
                    }
                    if p3 - s3 >= 10 {
                        out.push_str("<redacted-token>");
                        i = p3;
                        continue;
                    }
                }
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn is_b64_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'+' | b'_' | b'-')
}

fn redact_b64(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if is_b64_char(bytes[i]) && (i == 0 || !is_b64_char(bytes[i - 1])) {
            let mut j = i;
            let mut has_digit = false;
            let mut has_alpha = false;
            while j < bytes.len() && is_b64_char(bytes[j]) {
                has_digit |= bytes[j].is_ascii_digit();
                has_alpha |= bytes[j].is_ascii_alphabetic();
                j += 1;
            }
            if j - i >= 32 && has_digit && has_alpha {
                let mut end = j;
                for _ in 0..2 {
                    if bytes.get(end) == Some(&b'=') {
                        end += 1;
                    }
                }
                out.push_str("<redacted-token>");
                i = end;
                continue;
            }
            out.push_str(&input[i..j]);
            i = j;
            continue;
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn redact_user_dir(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if i + 7 <= bytes.len()
            && matches!(bytes[i], b'\\' | b'/')
            && matches!(bytes[i + 1], b'U' | b'u')
            && &bytes[i + 2..i + 6] == b"sers"
            && matches!(bytes[i + 6], b'\\' | b'/')
        {
            let name_start = i + 7;
            let mut j = name_start;
            while j < bytes.len() && !matches!(bytes[j], b'\\' | b'/') && !is_ascii_ws(bytes[j]) {
                j += 1;
            }
            if j > name_start {
                out.push_str(&input[i..name_start]);
                out.push_str("<user>");
                i = j;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn redact_long_digits(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() && (i == 0 || !is_word_byte(bytes[i - 1])) {
            let mut j = i;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if j - i >= 12 && (j == bytes.len() || !is_word_byte(bytes[j])) {
                out.push_str("<redacted-id>");
                i = j;
                continue;
            }
            out.push_str(&input[i..j]);
            i = j;
            continue;
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}
