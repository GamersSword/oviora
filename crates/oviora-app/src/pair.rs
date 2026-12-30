// diyalog: PS5 pairing on this network (OvioraPairDialog.qml + ChiakiRegistration.cpp + ProfileStore.cpp's save).
// The registration itself is oviora-proto's sans-IO codec (regist.rs); this module drives it with tokio (UDP search
// "SRC3" -> "RES3", then the TCP POST on 9295, as regist.c does) and keeps the result in the Rust app's OWN folder
// (<data dir>\remoteplay\<32 hex>.dat, VRP v2 + DPAPI with the C++ description and no entropy). The installed
// app's folder (%LOCALAPPDATA%\Oviora\remoteplay) is only ever read here.
use std::cell::RefCell;
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use oviora_platform::service::PlatformService;
use oviora_proto::http::find_http_header_end;
use oviora_proto::regist::{self, REGIST_PORT, RegisteredHost};
use oviora_proto::types::{ProtoError, RpApplicationReason, Target};
use oviora_remoteplay::types::{AccountId, PairingCredentials, VideoProfile};
use oviora_remoteplay::validation::{account_id_from_base64, account_id_from_decimal, account_id_to_base64, parse_pairing_pin, valid_host};
use oviora_rp::profile::SavedConsole;
use oviora_remoteplay::{MAX_PROFILE_FILE_BYTES, ProfileRecord, decode_profile, encode_profile};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};
use zeroize::{Zeroize, Zeroizing};

use crate::i18n::{tr, tr_args};
use crate::live::PlayTarget;
use crate::{ActionData, AppWindow, Diyalog, PairAccountChip, Tema};

/// The registration response is a few hundred bytes; anything past this is not a PS5
const MAX_RESPONSE: usize = 64 * 1024;
/// ChiakiRegistration.cpp's default wait for the whole exchange
const WHOLE_TIMEOUT: Duration = Duration::from_secs(20);

/// Why a registration failed, worded for the dialog
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PairError {
    /// The address is not an IP / host name that resolves
    Address,
    /// No "RES3" to the search: the PS5 is off, asleep or elsewhere
    NoAnswer,
    /// TCP connect / send / receive failed
    Network(String),
    /// The PS5 refused (wrong or expired code, another account)
    Refused(Option<RpApplicationReason>),
    /// The reply did not parse
    Protocol(String),
    Timeout,
}

impl PairError {
    pub fn text(&self) -> String {
        match self {
            Self::Address => tr("Adres geçersiz. Konsolun IP adresini yaz (örneğin 192.168.1.20)."),
            Self::NoAnswer => tr("Konsol yanıt vermedi. Açık ve bu bilgisayarla aynı ağda olduğundan emin ol."),
            Self::Network(e) => tr_args("Konsola bağlanılamadı (%1). Adresi ve ağı kontrol edip yeniden dene.", &[e]),
            Self::Refused(_) => tr("Kaydedilemedi: kod ya da adres yanlış olabilir. Konsoldaki kodu ve adresi kontrol edip yeniden dene."),
            Self::Protocol(_) => tr("Konsolun yanıtı anlaşılamadı. Kodu yenileyip yeniden dene."),
            Self::Timeout => tr("Konsol zamanında yanıt vermedi. Kodu yenileyip yeniden dene."),
        }
    }
}

/// The steps of pairing a console (Diyalog.pair-step)
pub const STEP_CONSOLE: i32 = 0;
pub const STEP_ACCOUNT: i32 = 1;
pub const STEP_CODE: i32 = 2;
/// The PS5's automatic login: without it a PS5 switched on with its pad waits on its user selection and takes no connection
pub const STEP_LOGIN: i32 = 3;
pub const STEP_DONE: i32 = 4;

/// Where a failure sends the user back to and what to do there. `seen`: the console is on this network now
fn failure_step(e: &PairError, seen: bool) -> (i32, &'static str) {
    match e {
        PairError::Address => (STEP_CONSOLE, "Konsolun adresi bulunamadı. Konsolunu listeden yeniden seç."),
        // A PS5 answers only while its "Cihazı Eşleştir" screen is open
        PairError::NoAnswer | PairError::Network(_) if seen => {
            (STEP_CODE, "Konsol yanıt vermedi. Konsolda \"Cihazı Eşleştir\" ekranı açık kalsın ve orada yazan kodu gir.")
        }
        PairError::NoAnswer | PairError::Network(_) => {
            (STEP_CONSOLE, "Konsola ulaşılamadı. Konsolun açık ve bu bilgisayarla aynı ağda olduğundan emin ol, sonra yeniden seç.")
        }
        PairError::Refused(Some(RpApplicationReason::InvalidPsnId)) => {
            (STEP_ACCOUNT, "Konsol bu PSN hesabını kabul etmedi. Konsolda açık olan hesabı seç.")
        }
        PairError::Refused(Some(RpApplicationReason::InUse)) => {
            (STEP_CODE, "Konsolda Uzaktan Oynama şu an başka bir cihazda açık. Orada kapat, sonra yeni kodu gir.")
        }
        PairError::Refused(_) => (
            STEP_CODE,
            "Kod kabul edilmedi. Kodun süresi dolmuş olabilir: konsolda \"Cihazı Eşleştir\"i yeniden aç ve çıkan yeni kodu gir. Konsolda açık olan hesap da seçtiğin hesap olmalı.",
        ),
        PairError::Protocol(_) | PairError::Timeout => {
            (STEP_CODE, "Konsol kaydı tamamlayamadı. Konsolda \"Cihazı Eşleştir\"i yeniden aç ve çıkan yeni kodu gir.")
        }
    }
}

/// The first step to show: what is already known is not asked again
fn first_step(has_console: bool, has_account: bool) -> i32 {
    match (has_console, has_account) {
        (false, _) => STEP_CONSOLE,
        (true, false) => STEP_ACCOUNT,
        (true, true) => STEP_CODE,
    }
}

/// What was typed or pasted as the console's code: its digits, at most eight ("1234 5678" too)
fn code_digits(text: &str) -> String {
    text.chars().filter(char::is_ascii_digit).take(8).collect()
}

/// The PSN accounts to choose from, each once: the linked ones first, then those used for pairing before.
/// (id, name) in, (base64 id, label) out; `hide`: streamer mode, no names
fn merge_accounts(linked: &[(String, String)], saved: &[(String, String)], hide: bool) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for (id, name) in linked.iter().chain(saved) {
        let id = id.trim();
        let Some(key) = account_id_from_base64(id).or_else(|| account_id_from_decimal(id)).map(|a| account_id_to_base64(&a)) else {
            continue;
        };
        let name = name.trim();
        match out.iter_mut().find(|(i, _)| *i == key) {
            Some((_, n)) if n.is_empty() => *n = name.to_string(),
            Some(_) => {}
            None => out.push((key, name.to_string())),
        }
    }
    for (i, (_, name)) in out.iter_mut().enumerate() {
        if hide || name.is_empty() {
            *name = tr_args("PSN hesabı %1", &[&(i + 1).to_string()]);
        }
    }
    out
}

fn proto(e: ProtoError) -> PairError {
    match e {
        ProtoError::HttpError { application_reason, .. } => PairError::Refused(application_reason),
        other => PairError::Protocol(format!("{other:?}")),
    }
}

fn net(e: std::io::Error) -> PairError {
    PairError::Network(e.kind().to_string())
}

/// Registers this PC with the PS5 at `host` (port 9295) for the PSN account `account`, `pin` the 8-digit code
pub async fn register(host: &str, account: &AccountId, pin: u32) -> Result<RegisteredHost, PairError> {
    let ip = resolve(host)?;
    let to = SocketAddr::new(ip, REGIST_PORT);
    tokio::time::timeout(WHOLE_TIMEOUT, register_at(to, to, account, pin))
        .await
        .map_err(|_| PairError::Timeout)?
}

fn resolve(host: &str) -> Result<IpAddr, PairError> {
    let host = host.trim();
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(ip);
    }
    if !valid_host(host) {
        return Err(PairError::Address);
    }
    (host, REGIST_PORT)
        .to_socket_addrs()
        .map_err(|_| PairError::Address)?
        .find(|a| a.is_ipv4())
        .map(|a| a.ip())
        .ok_or(PairError::Address)
}

/// The exchange against explicit addresses (the tests run a fake console on loopback)
pub async fn register_at(udp_to: SocketAddr, tcp_to: SocketAddr, account: &AccountId, pin: u32) -> Result<RegisteredHost, PairError> {
    let mut ambassador = [0u8; 16];
    random(&mut ambassador).map_err(|_| PairError::Protocol("random".into()))?;
    exchange(udp_to, tcp_to, account, pin, ambassador).await
}

async fn exchange(
    udp_to: SocketAddr,
    tcp_to: SocketAddr,
    account: &AccountId,
    pin: u32,
    mut ambassador: [u8; 16],
) -> Result<RegisteredHost, PairError> {
    let target = Target::Ps5_1;
    let req = regist::build_regist_request(target, &ambassador, None, Some(account), pin, None).map_err(proto);
    ambassador.zeroize();
    let req = req?;

    // The search: "SRC3" until "RES3" from that address (regist.c sends it to the host, broadcast off)
    let bind: SocketAddr = if udp_to.is_ipv4() { "0.0.0.0:0".parse().unwrap() } else { "[::]:0".parse().unwrap() };
    let sock = UdpSocket::bind(bind).await.map_err(net)?;
    let search = async {
        let mut buf = [0u8; 256];
        loop {
            sock.send_to(regist::search_request_bytes(target), udp_to).await.map_err(net)?;
            let answer = tokio::time::timeout(Duration::from_millis(1000), async {
                loop {
                    let (n, from) = sock.recv_from(&mut buf).await?;
                    if from.ip() == udp_to.ip() && regist::is_search_response(target, &buf[..n]) {
                        return Ok::<(), std::io::Error>(());
                    }
                }
            })
            .await;
            match answer {
                Ok(Ok(())) => return Ok::<(), PairError>(()),
                Ok(Err(e)) if e.kind() != std::io::ErrorKind::ConnectionReset => return Err(net(e)),
                _ => {}
            }
        }
    };
    tokio::time::timeout(Duration::from_millis(regist::REGIST_SEARCH_TIMEOUT_MS), search)
        .await
        .map_err(|_| PairError::NoAnswer)??;
    drop(sock);
    tokio::time::sleep(Duration::from_millis(regist::SEARCH_REQUEST_SLEEP_MS)).await;

    // The POST and its reply (headers, then Content-Length bytes of encrypted body)
    let mut tcp = tokio::time::timeout(Duration::from_secs(5), TcpStream::connect(tcp_to))
        .await
        .map_err(|_| PairError::NoAnswer)?
        .map_err(net)?;
    let mut wire = req.to_wire_bytes();
    let sent = tcp.write_all(&wire).await;
    wire.zeroize();
    sent.map_err(net)?;
    let response = tokio::time::timeout(Duration::from_millis(regist::REGIST_RESPONSE_TIMEOUT_MS), read_response(&mut tcp))
        .await
        .map_err(|_| PairError::Timeout)??;
    regist::parse_response(target, &req.rpcrypt, &response).map_err(proto)
}

async fn read_response(tcp: &mut TcpStream) -> Result<Vec<u8>, PairError> {
    let mut out = Vec::with_capacity(1024);
    let mut chunk = [0u8; 2048];
    loop {
        if let Some(end) = find_http_header_end(&out) {
            match regist::parse_response_header(&out[..end]) {
                Ok(len) if out.len() >= end + len => return Ok(out),
                Ok(_) => {}
                Err(e) => return Err(proto(e)),
            }
        }
        let n = tcp.read(&mut chunk).await.map_err(net)?;
        if n == 0 {
            // Closed early: let the parser say what is missing
            return Ok(out);
        }
        out.extend_from_slice(&chunk[..n]);
        if out.len() > MAX_RESPONSE {
            return Err(PairError::Protocol("too long".into()));
        }
    }
}

// ------------------------------------------------------------ the store

/// The Rust app's own pairings: `<data dir>\remoteplay` (data dir as main.rs: --data-dir, else
/// `<exe>\runtime_local_rs`)
pub fn own_dir() -> Option<PathBuf> {
    let mut args = std::env::args();
    let data = loop {
        match args.next() {
            Some(a) if a == "--data-dir" => break args.next().map(PathBuf::from),
            Some(_) => {}
            None => break None,
        }
    };
    let data = data.unwrap_or_else(crate::default_data_dir);
    Some(data.join("remoteplay"))
}

/// --read-only (a copied session for testing): nothing is written
fn read_only() -> bool {
    std::env::args().any(|a| a == "--read-only")
}

/// A registered PS5 for the home page's "Bu ağda" list
#[derive(Debug, Clone)]
pub struct SavedLan {
    pub id: String,
    pub name: String,
    pub host: String,
    pub console_id: String,
    /// The PSN account it was registered with (base64, as the site keeps it)
    pub account: String,
    pub wake: Option<u64>,
    pub file: PathBuf,
}

impl SavedLan {
    /// What the per-console stream settings know it by: the console's id, else its address
    pub fn key(&self) -> &str {
        if self.console_id.is_empty() { &self.host } else { &self.console_id }
    }

    /// The same console as a discovered one: its address, or its id
    pub fn matches(&self, h: &oviora_proto::discovery::DiscoveryHost) -> bool {
        h.host_addr.as_deref().is_some_and(|a| a.eq_ignore_ascii_case(&self.host))
            || h.host_id.as_deref().is_some_and(|i| !i.is_empty() && i.eq_ignore_ascii_case(&self.console_id))
    }
}

thread_local! {
    static SAVED_CACHE: std::cell::RefCell<Option<(std::time::Instant, std::rc::Rc<Vec<SavedLan>>)>> = const { std::cell::RefCell::new(None) };
}

/// Drops the 3-second cache of saved pairings (after save, edit or delete).
pub fn invalidate_cache() {
    SAVED_CACHE.with(|cache| *cache.borrow_mut() = None);
}

/// A saved pairing and where it is
pub struct Pairing {
    pub console: SavedConsole,
    pub file: PathBuf,
}

/// The same registration: a copy (the same file name), or the same PS5 with the same PSN account. One PS5 registered
/// with two accounts is two registrations, each with its own row (as in the Qt app).
fn same_pairing(a: &SavedConsole, b: &SavedConsole) -> bool {
    a.id == b.id
        || (a.account == b.account
            && (a.host.eq_ignore_ascii_case(&b.host)
                || (!a.console_id.is_empty() && a.console_id.eq_ignore_ascii_case(&b.console_id))))
}

/// "Konsolu sil" on a pairing in the installed app's folder: `<id>.sil` here, the file itself stays
fn removed_mark(own: &Path, id: &str) -> PathBuf {
    own.join(format!("{id}.sil"))
}

/// Every pairing: this app's folder, then the installed app's, without the ones that have a newer copy here or were
/// removed here
pub fn pairings() -> Vec<Pairing> {
    pairings_in(own_dir().as_deref(), oviora_rp::profile::default_dir().as_deref())
}

fn pairings_in(own: Option<&Path>, installed: Option<&Path>) -> Vec<Pairing> {
    let mut out: Vec<Pairing> = Vec::new();
    let mut add = |dir: &Path, installed: bool| {
        for console in oviora_rp::profile::load_all(dir) {
            if out.iter().any(|p| same_pairing(&p.console, &console)) {
                continue;
            }
            if installed && own.is_some_and(|o| removed_mark(o, &console.id).exists()) {
                continue;
            }
            let file = dir.join(format!("{}.dat", console.id));
            out.push(Pairing { console, file });
        }
    };
    if let Some(dir) = own {
        add(dir, false);
    }
    if let Some(dir) = installed.filter(|d| Some(*d) != own) {
        add(dir, true);
    }
    out
}

/// Takes a pairing off the lists: this app's file is deleted, the installed app's record of it is marked as removed
pub fn forget(file: &Path) {
    if read_only() {
        return;
    }
    if let Some(own) = own_dir() {
        forget_in(file, &own, oviora_rp::profile::default_dir().as_deref());
    }
    invalidate_cache();
}

fn forget_in(file: &Path, own: &Path, installed: Option<&Path>) {
    mark_removed(file, own, installed);
    if file.parent() == Some(own) {
        let _ = std::fs::remove_file(file);
        let _ = std::fs::remove_file(file.with_extension("name"));
    }
}

/// The installed app's records of the same registration are not listed any more
fn mark_removed(file: &Path, own: &Path, installed: Option<&Path>) {
    let Ok(console) = oviora_rp::profile::load(file) else { return };
    if let Some(dir) = installed.filter(|d| *d != own) {
        for c in oviora_rp::profile::load_all(dir).iter().filter(|c| same_pairing(c, &console)) {
            let _ = std::fs::create_dir_all(own);
            let _ = std::fs::write(removed_mark(own, &c.id), b"");
        }
    }
}

/// The pairings for the home page. Read again at most every 3 s: the page refreshes often and every file is a DPAPI
/// decrypt.
pub fn saved_consoles() -> std::rc::Rc<Vec<SavedLan>> {
    SAVED_CACHE.with(|cache| {
        if let Some((at, list)) = cache.borrow().as_ref() {
            if at.elapsed() < std::time::Duration::from_secs(3) {
                return list.clone();
            }
        }
        let out: Vec<SavedLan> = pairings()
            .into_iter()
            .map(|Pairing { console: c, file }| SavedLan {
                name: saved_name(&file).unwrap_or_else(|| "PS5".to_string()),
                id: c.id.clone(),
                host: c.host.clone(),
                console_id: c.console_id.clone(),
                account: if c.account == [0; 8] { String::new() } else { account_id_to_base64(&c.account) },
                wake: oviora_proto::discovery::wakeup_credential_from_regist_key(&c.lan_target().regist_key).ok(),
                file,
            })
            .collect();
        let list = std::rc::Rc::new(out);
        *cache.borrow_mut() = Some((std::time::Instant::now(), list.clone()));
        list
    })
}

/// The PS5 WAKEUP packet (discovery port 9302) with a pairing's credential
pub fn wake(host: &str, credential: u64) -> bool {
    let Ok(bytes) = oviora_proto::discovery::DiscoveryPacket::wakeup_ps5(credential).encode_wire() else { return false };
    std::net::UdpSocket::bind("0.0.0.0:0")
        .and_then(|sock| sock.send_to(&bytes, (host, oviora_proto::discovery::DISCOVERY_PORT_PS5)))
        .is_ok()
}

/// A pairing for `host` exists, in the Rust app's folder or (read only) the installed app's
pub fn is_registered(host: &str) -> bool {
    let host = host.trim();
    pairings().iter().any(|p| p.console.host.eq_ignore_ascii_case(host))
}

/// Loads and decrypts a full `ProfileRecord` (for editing without re-pairing).
pub fn load_record(path: &Path) -> Option<ProfileRecord> {
    let bytes = std::fs::read(path).ok()?;
    if bytes.is_empty() || bytes.len() > MAX_PROFILE_FILE_BYTES {
        return None;
    }
    let plain = unprotect(&bytes)?;
    decode_profile(&plain).ok()
}

/// Updates only the host address and display name of a saved pairing without requiring a new PIN
/// (`RemotePlay.cpp::ps5SaveEdit`). Never modifies the installed app's folder: if `source` is not
/// inside `target_dir`, writes a copy into `target_dir`.
pub fn save_edit(source: &Path, target_dir: &Path, host: &str, name: &str) -> Result<PathBuf, String> {
    let mut record = load_record(source).ok_or_else(|| tr("Kayıt okunamadı."))?;
    record.host = host.trim().to_string();
    let plain = encode_profile(&record).map_err(|e| e.to_string())?;
    let sealed = protect(&plain).ok_or_else(|| tr("şifrelenemedi"))?;
    std::fs::create_dir_all(target_dir).map_err(|e| e.to_string())?;
    let dest = if source.parent() == Some(target_dir) {
        source.to_path_buf()
    } else {
        let stem = source
            .file_stem()
            .and_then(|s| s.to_str())
            .filter(|s| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit()))
            .map(String::from);
        let id = match stem {
            Some(id) => id,
            None => {
                let mut raw = [0u8; 16];
                random(&mut raw).map_err(|_| tr("rastgele ad alınamadı"))?;
                raw.iter().map(|b| format!("{b:02x}")).collect()
            }
        };
        target_dir.join(format!("{id}.dat"))
    };
    let temp = dest.with_extension(format!("dat.{}.tmp", std::process::id()));
    std::fs::write(&temp, &sealed).map_err(|e| e.to_string())?;
    if let Err(e) = std::fs::rename(&temp, &dest) {
        let _ = std::fs::remove_file(&temp);
        return Err(e.to_string());
    }
    save_name(&dest, name);
    invalidate_cache();
    Ok(dest)
}

/// Saves a registration as `<dir>\<id>.dat` (ProfileStore.cpp saveProfile, RemotePlay.cpp ps5Pair): it takes the
/// place of `replace`; the same address with the same account reuses its file; else (also: another account on the
/// same PS5) a fresh random id. Returns the file.
pub fn save_replacing(dir: &Path, replace: Option<&Path>, host: &str, account: &AccountId, h: &RegisteredHost) -> Result<PathBuf, String> {
    let mut console_id: String = h.server_mac.iter().map(|b| format!("{b:02x}")).collect();
    if console_id == "000000000000" {
        console_id.clear();
    }
    let record = ProfileRecord {
        host: host.trim().to_string(),
        console_id,
        video: VideoProfile::default(),
        view_only: false,
        credentials: PairingCredentials { account_id: *account, registration_key: h.rp_regist_key, session_key: h.rp_key },
    };
    let plain = encode_profile(&record).map_err(|e| e.to_string())?;
    let sealed = protect(&plain).ok_or_else(|| tr("şifrelenemedi"))?;
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    // The old one goes only now that the new one can be written
    if let Some(old) = replace {
        mark_removed(old, dir, oviora_rp::profile::default_dir().as_deref());
    }
    let path = if let Some(p) = replace.filter(|p| p.parent() == Some(dir)) {
        p.to_path_buf()
    } else {
        let existing = oviora_rp::profile::load_all(dir)
            .into_iter()
            .find(|c| c.account == *account && c.host.eq_ignore_ascii_case(&record.host))
            .map(|c| c.id.clone());
        let id = match existing {
            Some(id) => id,
            None => {
                let mut raw = [0u8; 16];
                random(&mut raw).map_err(|_| tr("rastgele ad alınamadı"))?;
                raw.iter().map(|b| format!("{b:02x}")).collect()
            }
        };
        dir.join(format!("{id}.dat"))
    };
    let temp = path.with_extension(format!("dat.{}.tmp", std::process::id()));
    std::fs::write(&temp, &sealed).map_err(|e| e.to_string())?;
    if let Err(e) = std::fs::rename(&temp, &path) {
        let _ = std::fs::remove_file(&temp);
        return Err(e.to_string());
    }
    invalidate_cache();
    Ok(path)
}

/// Saves a registration as `<dir>\<id>.dat` (ProfileStore.cpp saveProfile): the same host reuses its file, else
/// a fresh random id. Returns the file.
#[cfg(test)]
pub fn save(dir: &Path, host: &str, account: &AccountId, h: &RegisteredHost) -> Result<PathBuf, String> {
    save_replacing(dir, None, host, account, h)
}

/// "Konsolu düzenle › Ad" in the Qt app: `consoleNames` in its preferences, by the pairing's id
fn qt_name(prefs: &serde_json::Value, id: &str) -> Option<String> {
    let name = prefs.get("consoleNames")?.get(id)?.as_str()?.trim();
    (!name.is_empty()).then(|| name.to_string())
}

/// The name the user gave a pairing ("Ad"), beside its file as `<id>.name` (the VRP record has no name field);
/// an empty name removes it
pub fn save_name(profile: &Path, name: &str) {
    let file = profile.with_extension("name");
    let name = name.trim();
    if name.is_empty() {
        let _ = std::fs::remove_file(file);
    } else {
        let _ = std::fs::write(file, name);
    }
}

/// The name saved by `save_name`, if any; for a pairing of the installed app the one given there (`consoleNames`)
pub fn saved_name(profile: &Path) -> Option<String> {
    if profile.parent().is_some() && profile.parent() == oviora_rp::profile::default_dir().as_deref() {
        let prefs = std::fs::read(own_dir()?.parent()?.join("qml-preferences.v1.json")).ok()?;
        return qt_name(&serde_json::from_slice(&prefs).ok()?, profile.file_stem()?.to_str()?);
    }
    let name = std::fs::read_to_string(profile.with_extension("name")).ok()?;
    let name = name.trim();
    (!name.is_empty()).then(|| name.chars().take(64).collect())
}

/// The home menu's "Adını değiştir": empty takes the console's own name again. The installed app's pairing stays
/// as it is; the name then goes with a copy in this app's folder.
pub fn rename_saved(c: &SavedLan, name: &str) -> Result<(), String> {
    if read_only() {
        return Err(tr("Bu oturum salt okunur açıldı (--read-only); kayıt yazılamaz."));
    }
    let dir = own_dir().ok_or_else(|| tr("Kayıt klasörü bulunamadı."))?;
    if c.file.parent() == Some(dir.as_path()) {
        save_name(&c.file, name);
    } else {
        save_edit(&c.file, &dir, &c.host, name)?;
    }
    changed();
    Ok(())
}

/// The home menu's "IP adresini değiştir"
pub fn move_saved(c: &SavedLan, host: &str) -> Result<(), String> {
    let host = host.trim();
    if host.parse::<IpAddr>().is_err() && !valid_host(host) {
        return Err(tr("Adres geçersiz. Konsolun IP adresini yaz (örneğin 192.168.1.20)."));
    }
    if read_only() {
        return Err(tr("Bu oturum salt okunur açıldı (--read-only); kayıt yazılamaz."));
    }
    let dir = own_dir().ok_or_else(|| tr("Kayıt klasörü bulunamadı."))?;
    save_edit(&c.file, &dir, host, &saved_name(&c.file).unwrap_or_default())?;
    changed();
    Ok(())
}

/// The home menu's "Konsolu sil"
pub fn delete_saved(c: &SavedLan) {
    forget(&c.file);
    crate::settings::on_console_deleted(&c.id, c.key());
}

fn changed() {
    invalidate_cache();
    crate::settings::refresh_consoles();
    crate::live::refresh_view();
}

/// `CryptProtectData` for the current user with ProfileStore.cpp's description, no entropy, no UI
#[cfg(windows)]
fn protect(data: &[u8]) -> Option<Vec<u8>> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData};
    let desc: Vec<u16> = "Oviora PS5 pairing".encode_utf16().chain(Some(0)).collect();
    let input = CRYPT_INTEGER_BLOB { cbData: u32::try_from(data.len()).ok()?, pbData: data.as_ptr().cast_mut() };
    let mut output = CRYPT_INTEGER_BLOB { cbData: 0, pbData: std::ptr::null_mut() };
    // SAFETY: `input` points at `data` and `desc` is NUL-terminated for the call; on success `output` is a
    // LocalAlloc'd buffer of `cbData` bytes, copied and freed here.
    unsafe {
        if CryptProtectData(
            &input,
            desc.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        ) == 0
            || output.pbData.is_null()
        {
            return None;
        }
        let copy = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
        LocalFree(output.pbData.cast());
        Some(copy)
    }
}

#[cfg(not(windows))]
fn protect(_data: &[u8]) -> Option<Vec<u8>> {
    None
}

#[cfg(windows)]
fn unprotect(data: &[u8]) -> Option<Zeroizing<Vec<u8>>> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptUnprotectData};
    let input = CRYPT_INTEGER_BLOB { cbData: u32::try_from(data.len()).ok()?, pbData: data.as_ptr().cast_mut() };
    let mut output = CRYPT_INTEGER_BLOB { cbData: 0, pbData: std::ptr::null_mut() };
    unsafe {
        if CryptUnprotectData(
            &input,
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        ) == 0
            || output.pbData.is_null()
        {
            return None;
        }
        let plain = std::slice::from_raw_parts_mut(output.pbData, output.cbData as usize);
        let copy = Zeroizing::new(plain.to_vec());
        plain.fill(0);
        LocalFree(output.pbData.cast());
        Some(copy)
    }
}

#[cfg(not(windows))]
fn unprotect(_data: &[u8]) -> Option<Zeroizing<Vec<u8>>> {
    None
}

#[cfg(windows)]
fn random(out: &mut [u8]) -> Result<(), ()> {
    use windows_sys::Win32::Security::Cryptography::{BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom};
    // SAFETY: writes exactly `out.len()` bytes into `out`
    let status = unsafe { BCryptGenRandom(std::ptr::null_mut(), out.as_mut_ptr(), out.len() as u32, BCRYPT_USE_SYSTEM_PREFERRED_RNG) };
    if status == 0 { Ok(()) } else { Err(()) }
}

#[cfg(not(windows))]
fn random(_out: &mut [u8]) -> Result<(), ()> {
    Err(())
}

// ------------------------------------------------------------ the dialog

struct EditTarget {
    source: PathBuf,
    console_id: String,
}

struct Ctx {
    app: slint::Weak<AppWindow>,
    handle: tokio::runtime::Handle,
    service: Option<PlatformService>,
    play: Rc<dyn Fn(PlayTarget)>,
    /// "Kaydet ve oyna": the console to play once paired
    then: RefCell<Option<PlayTarget>>,
    /// "Düzenle" on a registered console: editing an existing profile (no PIN needed for address/name)
    edit: RefCell<Option<EditTarget>>,
    /// The id of the pairing just made: "Şimdi bağlan" uses it, not another account's on the same PS5
    paired: RefCell<String>,
    delete_disarm: slint::Timer,
    /// The search shows its help when it runs out without a console
    search_timer: slint::Timer,
    /// "Ağda ara" was off when the steps opened: off again after
    search_was_off: std::cell::Cell<bool>,
    /// The name of the account a sign-in inside the steps brought (id, name)
    signed_in: RefCell<Option<(String, String)>>,
    /// Bumped by every open/close so a late result of a closed dialog is dropped
    generation: std::cell::Cell<u64>,
}

thread_local! {
    static CTX: RefCell<Option<Rc<Ctx>>> = const { RefCell::new(None) };
}

fn ctx() -> Option<Rc<Ctx>> {
    CTX.with(|c| c.borrow().clone())
}

/// Binds the dialog (main.rs, once): `play` is the same handler as "Oyna"
pub fn init(app: &AppWindow, handle: tokio::runtime::Handle, service: Option<PlatformService>, play: Rc<dyn Fn(PlayTarget)>) {
    let state = Rc::new(Ctx {
        app: app.as_weak(),
        handle,
        service,
        play,
        then: RefCell::new(None),
        edit: RefCell::new(None),
        paired: RefCell::new(String::new()),
        delete_disarm: slint::Timer::default(),
        search_timer: slint::Timer::default(),
        search_was_off: std::cell::Cell::new(false),
        signed_in: RefCell::new(None),
        generation: std::cell::Cell::new(0),
    });
    CTX.with(|c| *c.borrow_mut() = Some(state));
    let d = app.global::<Diyalog>();
    d.on_pair_submit(submit);
    d.on_pair_use_linked(|| {
        if let Some(id) = linked_account() {
            if let Some(app) = ctx().and_then(|c| c.app.upgrade()) {
                app.global::<Diyalog>().set_pair_account(id.into());
            }
        }
    });
    d.on_pair_pick_account(|id| {
        if let Some(app) = ctx().and_then(|c| c.app.upgrade()) {
            app.global::<Diyalog>().set_pair_account(id);
        }
    });
    d.on_pair_psn_login(|| {
        crate::home_dialogs::open_psn_lookup(|id, online_id| {
            if let Some(c) = ctx() {
                if let Some(app) = c.app.upgrade() {
                    let d = app.global::<Diyalog>();
                    d.set_pair_account(id.clone().into());
                    *c.signed_in.borrow_mut() = Some((id, online_id));
                    refresh_account_chips(&c, &app);
                    if !d.get_pair_manual() && d.get_pair_step() == STEP_ACCOUNT {
                        go(&d, STEP_CODE);
                    }
                }
            }
        });
    });
    d.on_pair_pick_host(|i| {
        let Some(app) = ctx().and_then(|c| c.app.upgrade()) else { return };
        let d = app.global::<Diyalog>();
        use slint::Model;
        let Some(row) = d.get_pair_hosts().row_data(i as usize) else { return };
        d.set_pair_host(row.id.clone());
        d.set_pair_console(row.text.clone());
        let known = !d.get_pair_account().is_empty();
        go(&d, first_step(true, known));
    });
    d.on_pair_search_again(|| {
        if let Some(c) = ctx() {
            start_search(&c);
        }
    });
    d.on_pair_choose_account(|id| {
        let Some(c) = ctx() else { return };
        let Some(app) = c.app.upgrade() else { return };
        let d = app.global::<Diyalog>();
        d.set_pair_account(id);
        refresh_account_chips(&c, &app);
        go(&d, STEP_CODE);
    });
    d.on_pair_go(|step| {
        if let Some(app) = ctx().and_then(|c| c.app.upgrade()) {
            let d = app.global::<Diyalog>();
            if !d.get_pair_busy() {
                go(&d, step);
            }
        }
    });
    d.on_pair_code_edited(|text| {
        let Some(app) = ctx().and_then(|c| c.app.upgrade()) else { return };
        let d = app.global::<Diyalog>();
        let digits = code_digits(&text);
        if digits.as_str() != text.as_str() {
            d.set_pair_pin(digits.as_str().into());
        }
        push_digits(&d, &digits);
        // The last digit saves
        if digits.len() == 8 && !d.get_pair_busy() {
            submit();
        }
    });
    d.on_pair_connect(connect_now);
    d.on_pair_open_checker(|| {
        open_checker_url();
    });
    d.on_pair_remove_saved(|id| {
        let Some(c) = ctx() else { return };
        if let Some(svc) = c.service.clone() {
            let id = id.to_string();
            c.handle.spawn(async move {
                let _ = svc.remove_psn_account(&id).await;
                let _ = slint::invoke_from_event_loop(|| {
                    if let Some(c) = ctx()
                        && let Some(app) = c.app.upgrade()
                    {
                        refresh_account_chips(&c, &app);
                    }
                });
            });
        }
    });
    d.on_pair_delete(|| {
        let Some(c) = ctx() else { return };
        let Some(app) = c.app.upgrade() else { return };
        let d = app.global::<Diyalog>();
        if d.get_pair_busy() {
            return;
        }
        if !d.get_pair_delete_armed() {
            d.set_pair_delete_armed(true);
            let weak = c.app.clone();
            c.delete_disarm.start(slint::TimerMode::SingleShot, Duration::from_secs(3), move || {
                if let Some(app) = weak.upgrade() {
                    app.global::<Diyalog>().set_pair_delete_armed(false);
                }
            });
            return;
        }
        c.delete_disarm.stop();
        d.set_pair_delete_armed(false);
        let target = c.edit.borrow_mut().take();
        if let Some(EditTarget { source, console_id }) = target {
            forget(&source);
            let id = source.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
            crate::settings::on_console_deleted(&id, &console_id);
            crate::live::refresh_view();
        }
        d.set_pair_open(false);
    });
    d.on_pair_close(|| {
        let Some(c) = ctx() else { return };
        c.generation.set(c.generation.get() + 1);
        c.delete_disarm.stop();
        c.search_timer.stop();
        if c.search_was_off.replace(false) {
            crate::live::set_lan_search(false);
        }
        *c.edit.borrow_mut() = None;
        *c.then.borrow_mut() = None;
        *c.signed_in.borrow_mut() = None;
        if let Some(app) = c.app.upgrade() {
            app.global::<Diyalog>().set_pair_open(false);
        }
        // What it shows stays until it has faded
        let weak = c.app.clone();
        slint::Timer::single_shot(Duration::from_millis(260), move || {
            let Some(app) = weak.upgrade() else { return };
            let d = app.global::<Diyalog>();
            if !d.get_pair_open() {
                d.set_pair_editing(false);
                d.set_pair_can_delete(false);
                d.set_pair_delete_armed(false);
                d.set_pair_busy(false);
                d.set_pair_pin(SharedString::new());
                push_digits(&d, "");
            }
        });
    });
}

/// "Şimdi bağlan" after a successful pairing
fn connect_now() {
    let Some(c) = ctx() else { return };
    let Some(app) = c.app.upgrade() else { return };
    let d = app.global::<Diyalog>();
    if !d.get_pair_done() {
        return;
    }
    let address = d.get_pair_host().trim().to_string();
    let typed = d.get_pair_name().trim().to_string();
    let console = d.get_pair_console().to_string();
    let paired = c.paired.take();
    let target = match c.then.borrow_mut().take() {
        // The address may have been changed by hand since
        Some(PlayTarget::Lan { name, address: a, host_id, running_app, .. }) if a == address => {
            PlayTarget::Lan { name, address, host_id, ready: true, running_app, registered: true, pairing: paired }
        }
        _ => PlayTarget::Lan {
            name: [typed, console].into_iter().find(|n| !n.is_empty()).unwrap_or_else(|| "PS5".into()),
            host_id: seen_host(&address).and_then(|h| h.host_id).unwrap_or_default(),
            address,
            ready: true,
            running_app: String::new(),
            registered: true,
            pairing: paired,
        },
    };
    d.invoke_pair_close();
    (c.play)(target);
}

fn seen_host(address: &str) -> Option<oviora_proto::discovery::DiscoveryHost> {
    crate::live::lan_hosts().into_iter().find(|h| h.host_addr.as_deref().is_some_and(|a| a.eq_ignore_ascii_case(address)))
}

/// Shows a step; what an earlier try said goes away
fn go(d: &Diyalog, step: i32) {
    if step == STEP_CODE {
        crate::guide::prepare();
    }
    d.set_pair_step(step);
    d.set_pair_status(SharedString::new());
    d.set_pair_error(false);
    d.set_pair_pin(SharedString::new());
    push_digits(d, "");
}

/// A code that was not taken: its digits shake and go, the boxes are ready for the next one
fn refuse(d: &Diyalog) {
    d.set_pair_pin(SharedString::new());
    d.set_pair_digit_count(0);
    d.set_pair_shake(d.get_pair_shake() + 1);
    slint::Timer::single_shot(Duration::from_millis(450), || {
        if let Some(app) = ctx().and_then(|c| c.app.upgrade()) {
            let d = app.global::<Diyalog>();
            if d.get_pair_digit_count() == 0 {
                push_digits(&d, "");
            }
        }
    });
}

fn push_digits(d: &Diyalog, digits: &str) {
    let rows: Vec<SharedString> = (0..8).map(|i| digits.get(i..i + 1).unwrap_or_default().into()).collect();
    d.set_pair_digits(ModelRc::new(VecModel::from(rows)));
    d.set_pair_digit_count(digits.len() as i32);
}

/// Looks for consoles on this network; the help comes when none answered in a while
fn start_search(c: &Rc<Ctx>) {
    let Some(app) = c.app.upgrade() else { return };
    app.global::<Diyalog>().set_pair_search_over(false);
    if !crate::live::lan_search() {
        c.search_was_off.set(true);
    }
    crate::live::set_lan_search(true);
    let weak = c.app.clone();
    c.search_timer.start(slint::TimerMode::SingleShot, Duration::from_secs(6), move || {
        if let Some(app) = weak.upgrade() {
            app.global::<Diyalog>().set_pair_search_over(true);
        }
    });
    refresh_live();
}

/// The open steps follow the network, the account and streamer mode (live.rs, with every rebuild of the home)
pub fn refresh_live() {
    let Some(c) = ctx() else { return };
    let Some(app) = c.app.upgrade() else { return };
    let d = app.global::<Diyalog>();
    d.set_streamer(crate::live::streamer_mode(&app));
    if !d.get_pair_open() {
        return;
    }
    refresh_account_chips(&c, &app);
    let tema = app.global::<Tema>();
    let saved = saved_consoles();
    use oviora_proto::discovery::HostState;
    use slint::Model;
    let rows: Vec<ActionData> = crate::live::lan_hosts()
        .iter()
        .filter_map(|h| {
            let address = h.host_addr.clone().filter(|a| !a.is_empty())?;
            let known = saved.iter().find(|s| s.matches(h));
            let name = known
                .map(|s| s.name.clone())
                .filter(|n| n != "PS5")
                .or_else(|| h.host_name.clone().filter(|n| !n.is_empty()))
                .unwrap_or_else(|| "PS5".into());
            let (state, tone) = match h.state {
                HostState::Ready => ("Açık", tema.get_ok()),
                HostState::Standby => ("Dinlenme modunda; kod almak için konsolu aç", tema.get_warm()),
                _ => ("Durumu bilinmiyor", tema.get_faint()),
            };
            let mut note = tr(state);
            if known.is_some() {
                note = format!("{note}, {}", tr("zaten kayıtlı"));
            }
            // text: the name, kind: the line under it, id: its address
            Some(ActionData { text: name.into(), kind: note.into(), tone, id: address.into(), disabled: false })
        })
        .collect();
    // Unchanged rows stay: a press on one is not lost to a rebuild
    let old = d.get_pair_hosts();
    if old.row_count() != rows.len() || old.iter().zip(&rows).any(|(a, b)| a != *b) {
        d.set_pair_hosts(ModelRc::new(VecModel::from(rows)));
    }
}

fn open_checker_url() {
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::Shell::ShellExecuteW;
        use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
        let wide = |s: &str| s.encode_utf16().chain(std::iter::once(0)).collect::<Vec<u16>>();
        let (verb, file) = (wide("open"), wide("https://www.psntools.com/psn/checker"));
        unsafe {
            ShellExecuteW(std::ptr::null_mut(), verb.as_ptr(), file.as_ptr(), std::ptr::null(), std::ptr::null(), SW_SHOWNORMAL);
        }
    }
}

/// The PSN account linked to the Oviora account (base64), if any
fn linked_account() -> Option<String> {
    let c = ctx()?;
    let acc = c.service.as_ref()?.snapshot().account?;
    let id = acc.psn_account_id.trim().to_string();
    let parsed = account_id_from_base64(&id).or_else(|| account_id_from_decimal(&id))?;
    Some(account_id_to_base64(&parsed))
}

fn refresh_account_chips(c: &Ctx, app: &AppWindow) {
    let streamer = crate::live::streamer_mode(app);
    let snap = c.service.as_ref().map(PlatformService::snapshot).unwrap_or_default();
    let mut linked_chips = Vec::new();
    let mut linked_ids = Vec::new();
    if let Some(acc) = &snap.account {
        if !acc.psn_account_id.trim().is_empty() {
            linked_ids.push(acc.psn_account_id.trim().to_string());
        }
        for l in &acc.psn_links {
            let aid = l.account_id.trim();
            if aid.is_empty() {
                continue;
            }
            linked_ids.push(aid.to_string());
            let label = if streamer || l.name.is_empty() {
                format!("PSN {}", if l.n > 0 { l.n } else { 1 })
            } else {
                l.name.clone()
            };
            linked_chips.push(PairAccountChip { id: aid.into(), label: label.into(), removable: false });
        }
    }
    let mut saved_chips = Vec::new();
    if let Some(arr) = snap
        .account_raw
        .as_ref()
        .and_then(|v| v.get("psn_accounts"))
        .and_then(|v| v.as_array())
    {
        for (idx, item) in arr.iter().enumerate() {
            let id = item.get("id").and_then(|v| v.as_str()).unwrap_or_default().trim();
            if id.is_empty() {
                continue;
            }
            let name = item.get("name").and_then(|v| v.as_str()).unwrap_or_default().trim();
            let is_linked = linked_ids.iter().any(|x| x == id);
            let n_str = (idx + 1).to_string();
            let base = if streamer {
                tr_args("PSN hesabı %1", &[&n_str])
            } else if !name.is_empty() {
                name.to_string()
            } else if is_linked {
                tr("Bağlı hesap")
            } else {
                tr_args("PSN hesabı %1", &[&n_str])
            };
            let linked_label = tr("Bağlı hesap");
            let label = if is_linked && base != linked_label {
                format!("{base} ({})", tr("bağlı"))
            } else {
                base
            };
            saved_chips.push(PairAccountChip {
                id: id.into(),
                label: label.into(),
                removable: !is_linked,
            });
        }
    }
    let d = app.global::<Diyalog>();
    // The steps show one list
    let mut linked: Vec<(String, String)> = Vec::new();
    if let Some(acc) = &snap.account {
        linked.extend(acc.psn_links.iter().map(|l| (l.account_id.clone(), if l.name.is_empty() { l.online_id.clone() } else { l.name.clone() })));
        linked.push((acc.psn_account_id.clone(), String::new()));
    }
    let mut used: Vec<(String, String)> = c.signed_in.borrow().iter().cloned().collect();
    if let Some(arr) = snap.account_raw.as_ref().and_then(|v| v.get("psn_accounts")).and_then(|v| v.as_array()) {
        let text = |item: &serde_json::Value, key: &str| item.get(key).and_then(|v| v.as_str()).unwrap_or_default().to_string();
        used.extend(arr.iter().map(|item| (text(item, "id"), text(item, "name"))));
    }
    let all: Vec<PairAccountChip> = merge_accounts(&linked, &used, streamer)
        .into_iter()
        .map(|(id, label)| PairAccountChip { id: id.into(), label: label.into(), removable: false })
        .collect();
    let current = d.get_pair_account();
    d.set_pair_account_label(all.iter().find(|a| a.id == current).map(|a| a.label.clone()).unwrap_or_default());
    {
        use slint::Model;
        let old = d.get_pair_accounts();
        if old.row_count() != all.len() || old.iter().zip(&all).any(|(a, b)| a != *b) {
            d.set_pair_accounts(ModelRc::new(VecModel::from(all)));
        }
    }
    d.set_pair_linked_accounts(ModelRc::new(VecModel::from(linked_chips)));
    d.set_pair_saved_accounts(ModelRc::new(VecModel::from(saved_chips)));
}

/// Opens the steps for pairing a new console; `then`: the console to pair, already known (live.rs "Kaydet ve oyna").
pub fn open(then: Option<PlayTarget>) {
    let Some(c) = ctx() else { return };
    let Some(app) = c.app.upgrade() else { return };
    c.generation.set(c.generation.get() + 1);
    c.delete_disarm.stop();
    *c.edit.borrow_mut() = None;
    let (name, host) = match &then {
        Some(PlayTarget::Lan { name, address, .. }) => (name.clone(), address.clone()),
        _ => (String::new(), String::new()),
    };
    *c.then.borrow_mut() = then;
    let linked = linked_account();
    let d = app.global::<Diyalog>();
    d.set_pair_editing(false);
    d.set_pair_can_delete(false);
    d.set_pair_delete_armed(false);
    d.set_pair_name(SharedString::new());
    d.set_pair_host(host.into());
    d.set_pair_account(SharedString::new());
    d.set_pair_linked(linked.is_some());
    begin_steps(&c, &app, name);
    // One account only: nothing to choose
    use slint::Model;
    let accounts = d.get_pair_accounts();
    if accounts.row_count() == 1 {
        d.set_pair_account(accounts.row_data(0).map(|a| a.id).unwrap_or_default());
        refresh_account_chips(&c, &app);
    }
    let known = !d.get_pair_account().is_empty();
    go(&d, first_step(!d.get_pair_host().is_empty(), known));
}

/// Read-only preview of the code step for `--ana-ekran-shots`: `refused` as after a wrong code
pub fn open_code_preview(refused: bool) {
    let Some(app) = ctx().and_then(|c| c.app.upgrade()) else { return };
    let d = app.global::<Diyalog>();
    d.set_pair_manual(false);
    d.set_pair_editing(false);
    d.set_pair_console("PS5-123".into());
    d.set_pair_busy(false);
    go(&d, STEP_CODE);
    d.set_pair_open(true);
    if refused {
        push_digits(&d, "12345678");
        refuse(&d);
        d.set_pair_error(true);
        d.set_pair_status(tr("Kod kabul edilmedi. Kodun süresi dolmuş olabilir: konsolda \"Cihazı Eşleştir\"i yeniden aç ve çıkan yeni kodu gir. Konsolda açık olan hesap da seçtiğin hesap olmalı.").into());
    }
}

/// The home menu's "PSN hesabını değiştir": the steps from the account on; the new pairing takes the old one's place
pub fn open_change_account(console: &SavedLan, address: &str) {
    let Some(c) = ctx() else { return };
    let Some(app) = c.app.upgrade() else { return };
    c.generation.set(c.generation.get() + 1);
    c.delete_disarm.stop();
    *c.then.borrow_mut() = None;
    *c.edit.borrow_mut() =
        Some(EditTarget { source: console.file.clone(), console_id: console.console_id.clone() });
    let d = app.global::<Diyalog>();
    d.set_pair_editing(false);
    d.set_pair_can_delete(false);
    d.set_pair_delete_armed(false);
    d.set_pair_name(saved_name(&console.file).unwrap_or_default().into());
    d.set_pair_host(address.into());
    d.set_pair_account(SharedString::new());
    d.set_pair_linked(linked_account().is_some());
    begin_steps(&c, &app, console.name.clone());
    go(&d, STEP_ACCOUNT);
}

/// The parts every opening of the steps shares
fn begin_steps(c: &Rc<Ctx>, app: &AppWindow, console: String) {
    let d = app.global::<Diyalog>();
    d.set_pair_manual(false);
    d.set_pair_console(console.into());
    d.set_pair_busy(false);
    d.set_pair_done(false);
    d.set_pair_play(true);
    refresh_account_chips(c, app);
    d.set_pair_open(true);
    start_search(c);
}

/// Opens the dialog in edit mode (`ps5-edit`): leaving PIN empty updates address & name without re-pairing.
pub fn open_edit(source: PathBuf, console_id: String, name: String, host: String) {
    let Some(c) = ctx() else { return };
    let Some(app) = c.app.upgrade() else { return };
    c.generation.set(c.generation.get() + 1);
    c.delete_disarm.stop();
    *c.then.borrow_mut() = None;
    let existing_account = load_record(&source)
        .map(|r| account_id_to_base64(&r.credentials.account_id))
        .unwrap_or_default();
    *c.edit.borrow_mut() = Some(EditTarget { source, console_id });
    let linked = linked_account();
    let d = app.global::<Diyalog>();
    d.set_pair_editing(true);
    d.set_pair_manual(true);
    d.set_pair_can_delete(!read_only());
    d.set_pair_delete_armed(false);
    d.set_pair_name(name.into());
    d.set_pair_host(host.into());
    d.set_pair_account(existing_account.into());
    d.set_pair_linked(linked.is_some());
    d.set_pair_pin(SharedString::new());
    d.set_pair_busy(false);
    d.set_pair_done(false);
    d.set_pair_status(SharedString::new());
    d.set_pair_error(false);
    d.set_pair_play(false);
    refresh_account_chips(&c, &app);
    d.set_pair_open(true);
}

/// Read-only preview of edit mode for `--ana-ekran-shots`.
pub fn open_edit_preview(name: &str, host: &str, account: &str) {
    let Some(c) = ctx() else { return };
    let Some(app) = c.app.upgrade() else { return };
    *c.edit.borrow_mut() = None;
    let d = app.global::<Diyalog>();
    d.set_pair_editing(true);
    d.set_pair_manual(true);
    d.set_pair_can_delete(true);
    d.set_pair_delete_armed(false);
    d.set_pair_name(name.into());
    d.set_pair_host(host.into());
    d.set_pair_account(account.into());
    d.set_pair_linked(true);
    d.set_pair_pin(SharedString::new());
    d.set_pair_busy(false);
    d.set_pair_done(false);
    d.set_pair_status(SharedString::new());
    d.set_pair_error(false);
    d.set_pair_play(false);
    d.set_pair_linked_accounts(ModelRc::new(VecModel::from(Vec::<PairAccountChip>::new())));
    d.set_pair_saved_accounts(ModelRc::new(VecModel::from(Vec::<PairAccountChip>::new())));
    d.set_pair_open(true);
}

fn submit() {
    let Some(c) = ctx() else { return };
    let Some(app) = c.app.upgrade() else { return };
    let d = app.global::<Diyalog>();
    if d.get_pair_busy() {
        return;
    }
    let host = d.get_pair_host().trim().to_string();
    let account_text = d.get_pair_account().trim().to_string();
    let mut pin_text = d.get_pair_pin().trim().to_string();
    let name = d.get_pair_name().trim().to_string();
    // By hand ("Gelişmiş ekleme", "Düzenle") everything is on one page; in the steps a failure goes to its own step
    let manual = d.get_pair_manual();
    let fail = |text: String| {
        refuse(&d);
        d.set_pair_status(tr(&text).into());
        d.set_pair_error(true);
    };
    if resolve(&host).is_err() {
        return fail(tr("Adres geçersiz. Konsolun IP adresini yaz (örneğin 192.168.1.20)."));
    }
    if read_only() {
        return fail(tr("Bu oturum salt okunur açıldı (--read-only); kayıt yazılamaz."));
    }
    let Some(dir) = own_dir() else {
        return fail(tr("Kayıt klasörü bulunamadı."));
    };

    // Editing without a new PIN: update address and display name only (RemotePlay.cpp::ps5SaveEdit)
    if d.get_pair_editing() && pin_text.is_empty() {
        let source = c.edit.borrow().as_ref().map(|e| e.source.clone());
        let Some(source) = source else {
            return fail(tr("Kayıt bulunamadı."));
        };
        match save_edit(&source, &dir, &host, &name) {
            Ok(_) => {
                d.set_pair_done(true);
                d.set_pair_error(false);
                d.set_pair_status(tr("Değişiklik kaydedildi").into());
                crate::settings::refresh_consoles();
                crate::live::refresh_view();
            }
            Err(e) => fail(tr_args("Kaydedilemedi: %1", &[&e])),
        }
        return;
    }

    let Some(account) = account_id_from_base64(&account_text).or_else(|| account_id_from_decimal(&account_text)) else {
        return fail(tr("Hesap kimliği geçersiz: base64 biçiminde (12 karakter) ya da sayısal olmalı."));
    };
    let Some(pin) = parse_pairing_pin(&pin_text) else {
        return fail(tr("Kod 8 haneli olmalı; konsolun gösterdiği kodu yaz."));
    };
    pin_text.zeroize();
    if manual {
        d.set_pair_pin(SharedString::new());
    }
    d.set_pair_busy(true);
    d.set_pair_error(false);
    d.set_pair_status(tr("Konsola kaydediliyor…").into());
    let editing = d.get_pair_editing();
    let replace_path = c.edit.borrow().as_ref().map(|e| e.source.clone());
    let sent_account_b64 = account_id_to_base64(&account);
    let generation = c.generation.get();
    let weak = c.app.clone();
    let svc = c.service.clone();
    c.handle.spawn(async move {
        let result = match register(&host, &account, pin).await {
            Ok(h) => save_replacing(&dir, replace_path.as_deref(), &host, &account, &h)
                .map(|path| {
                    // "Ad" empty: the console's own name
                    save_name(&path, if name.is_empty() { &h.server_nickname } else { &name });
                    let id = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
                    (h.server_nickname.clone(), id)
                })
                .map_err(|e| (None, tr_args("Kaydedildi ama dosyaya yazılamadı: %1", &[&e]))),
            Err(e) => {
                let text = e.text();
                Err((Some(e), text))
            }
        };
        if result.is_ok() && let Some(svc) = svc {
            let _ = svc.save_psn_account(&sent_account_b64, "").await;
        }
        let _ = slint::invoke_from_event_loop(move || {
            let Some(c) = ctx() else { return };
            if c.generation.get() != generation {
                return;
            }
            let Some(app) = weak.upgrade() else { return };
            let d = app.global::<Diyalog>();
            d.set_pair_busy(false);
            match result {
                Ok((nick, id)) => {
                    *c.paired.borrow_mut() = id;
                    d.set_pair_pin(SharedString::new());
                    d.set_pair_step(if manual { STEP_DONE } else { STEP_LOGIN });
                    let shown = [d.get_pair_name().trim().to_string(), nick.clone()].into_iter().find(|n| !n.is_empty());
                    if let Some(shown) = shown {
                        d.set_pair_console(shown.into());
                    }
                    if d.get_pair_name().trim().is_empty() && !nick.is_empty() {
                        d.set_pair_name(nick.into());
                    }
                    d.set_pair_done(true);
                    d.set_pair_error(false);
                    d.set_pair_status(
                        tr(if editing { "Değişiklik kaydedildi" } else { "Kaydedildi. Konsol ana ekranda." }).into(),
                    );
                    crate::settings::refresh_consoles();
                    crate::live::refresh_view();
                }
                Err((why, text)) => {
                    let mut text = text;
                    if !manual && let Some(why) = why {
                        let seen = seen_host(&d.get_pair_host()).is_some();
                        let (step, plain) = failure_step(&why, seen);
                        if step == STEP_CODE {
                            refuse(&d);
                        } else {
                            go(&d, step);
                        }
                        text = tr(plain);
                        if step == STEP_CONSOLE && let Some(c) = ctx() {
                            start_search(&c);
                        }
                    } else {
                        refuse(&d);
                    }
                    d.set_pair_error(true);
                    d.set_pair_status(tr(&text).into());
                }
            }
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fake PS5 on loopback: answers SRC3 with RES3, reads the POST and replies `reply(cipher)`; the console's
    /// cipher is rebuilt from the same ambassador + PIN with oviora-proto (what the PS5 derives from the request)
    async fn fake_console(
        account: AccountId,
        pin: u32,
        reply: impl FnOnce(&oviora_proto::rpcrypt::RpCrypt) -> Vec<u8> + Send + 'static,
    ) -> Result<RegisteredHost, PairError> {
        let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (udp_addr, tcp_addr) = (udp.local_addr().unwrap(), tcp.local_addr().unwrap());
        let ambassador = [0x5au8; 16];
        let console = tokio::spawn(async move {
            let mut buf = [0u8; 64];
            let (n, from) = udp.recv_from(&mut buf).await.unwrap();
            assert_eq!(&buf[..n], b"SRC3\0");
            udp.send_to(b"RES3\0", from).await.unwrap();
            let (mut s, _) = tcp.accept().await.unwrap();
            let mut req = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                let n = s.read(&mut chunk).await.unwrap();
                req.extend_from_slice(&chunk[..n]);
                let Some(end) = find_http_header_end(&req) else { continue };
                let head = std::str::from_utf8(&req[..end]).unwrap().to_string();
                let len: usize =
                    head.lines().find_map(|l| l.strip_prefix("Content-Length: ")).unwrap().trim().parse().unwrap();
                if req.len() < end + len {
                    continue;
                }
                assert!(head.starts_with("POST /sie/ps5/rp/sess/rgst HTTP/1.1"));
                let mine = regist::build_regist_request(Target::Ps5_1, &ambassador, None, Some(&account), pin, None).unwrap();
                // The encrypted inner headers name the account: the console reads them with its own cipher
                let inner = mine.rpcrypt.decrypt(0, &req[end + regist::INNER_HEADER_OFFSET..end + len]);
                assert!(String::from_utf8_lossy(&inner).contains("Np-AccountId: AQIDBAUGBwg="));
                s.write_all(&reply(&mine.rpcrypt)).await.unwrap();
                return;
            }
        });
        let out = exchange(udp_addr, tcp_addr, &account, pin, ambassador).await;
        console.await.unwrap();
        out
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fake_console_pairs() {
        let host = fake_console([1, 2, 3, 4, 5, 6, 7, 8], 1234_5678, |crypt| {
            let plain: &[u8] = b"PS5-Nickname: Salon\r\nPS5-Mac: a1b2c3d4e5f6\r\nPS5-RegistKey: 3031323334353637\r\nRP-KeyType: 2\r\nRP-Key: 00112233445566778899aabbccddeeff\r\n";
            let enc = crypt.encrypt(0, plain);
            let mut out = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", enc.len()).into_bytes();
            out.extend_from_slice(&enc);
            out
        })
        .await
        .unwrap();
        assert_eq!(host.server_nickname, "Salon");
        assert_eq!(host.server_mac, [0xa1, 0xb2, 0xc3, 0xd4, 0xe5, 0xf6]);
        assert_eq!(&host.rp_regist_key[..8], b"01234567");
        assert_eq!(host.rp_key[15], 0xff);

        // The saved file reads back through oviora-rp (DPAPI + VRP), as stream.rs would
        let dir = std::env::temp_dir().join(format!("oviora-pair-test-{}", std::process::id()));
        let path = save(&dir, "192.168.1.20", &[1, 2, 3, 4, 5, 6, 7, 8], &host).unwrap();
        let back = oviora_rp::profile::load(&path).unwrap();
        assert_eq!(back.host, "192.168.1.20");
        assert_eq!(back.console_id, "a1b2c3d4e5f6");
        let t = back.lan_target();
        assert_eq!(t.regist_key, host.rp_regist_key);
        assert_eq!(t.morning, host.rp_key);
        // Same host again: the same file
        assert_eq!(save(&dir, "192.168.1.20", &[1, 2, 3, 4, 5, 6, 7, 8], &host).unwrap(), path);
        // Editing updates host and name without requiring a new PIN, keeping credentials intact
        let edited = save_edit(&path, &dir, "192.168.1.99", "Oda PS5").unwrap();
        assert_eq!(edited, path);
        let back2 = oviora_rp::profile::load(&path).unwrap();
        assert_eq!(back2.host, "192.168.1.99");
        assert_eq!(back2.console_id, "a1b2c3d4e5f6");
        assert_eq!(back2.lan_target().regist_key, host.rp_regist_key);
        assert_eq!(back2.lan_target().morning, host.rp_key);
        assert_eq!(saved_name(&path).as_deref(), Some("Oda PS5"));

        // The same PS5 with a second PSN account: its own file and its own entry
        let second = save(&dir, "192.168.1.99", &[8, 7, 6, 5, 4, 3, 2, 1], &host).unwrap();
        assert_ne!(second, path);
        let files = |own: &Path, installed: &Path| -> Vec<PathBuf> {
            let mut f: Vec<_> = pairings_in(Some(own), Some(installed)).into_iter().map(|p| p.file).collect();
            f.sort();
            f
        };
        let mut both = vec![path.clone(), second.clone()];
        both.sort();
        // `dir` as the installed app's folder: both are listed from there
        let own = dir.join("own");
        std::fs::create_dir_all(&own).unwrap();
        assert_eq!(files(&own, &dir), both);
        // A copy edited here takes its place; the other account stays
        let copy = save_edit(&path, &own, "192.168.1.50", "Salon").unwrap();
        let mut now = vec![copy.clone(), second.clone()];
        now.sort();
        assert_eq!(files(&own, &dir), now);
        // Removed here: gone from the list, the installed app's file stays
        forget_in(&copy, &own, Some(&dir));
        assert_eq!(files(&own, &dir), [second.clone()]);
        assert!(path.is_file() && !copy.exists());
        forget_in(&second, &own, Some(&dir));
        assert!(files(&own, &dir).is_empty() && second.is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn names_given_in_the_qt_app() {
        let prefs = serde_json::json!({ "consoleNames": { "aa": " Salon ", "bb": "" } });
        assert_eq!(qt_name(&prefs, "aa").as_deref(), Some("Salon"));
        assert_eq!(qt_name(&prefs, "bb"), None);
        assert_eq!(qt_name(&serde_json::json!({}), "aa"), None);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fake_console_refuses() {
        let err = fake_console([1, 2, 3, 4, 5, 6, 7, 8], 1234_5678, |_| {
            b"HTTP/1.1 403 Forbidden\r\nRP-Application-Reason: 80108b09\r\n\r\n".to_vec()
        })
        .await
        .unwrap_err();
        assert_eq!(err, PairError::Refused(Some(RpApplicationReason::RegistFailed)));
    }

    #[test]
    fn steps_skip_what_is_known() {
        assert_eq!(first_step(false, true), STEP_CONSOLE);
        assert_eq!(first_step(true, false), STEP_ACCOUNT);
        assert_eq!(first_step(true, true), STEP_CODE);
    }

    #[test]
    fn a_failure_goes_back_only_to_its_step() {
        // A wrong or expired code: a new code, not the console or the account again
        assert_eq!(failure_step(&PairError::Refused(Some(RpApplicationReason::RegistFailed)), true).0, STEP_CODE);
        assert_eq!(failure_step(&PairError::Refused(None), true).0, STEP_CODE);
        assert_eq!(failure_step(&PairError::Refused(Some(RpApplicationReason::InvalidPsnId)), true).0, STEP_ACCOUNT);
        // Silent though it is on the network: its pairing screen is closed
        assert_eq!(failure_step(&PairError::NoAnswer, true).0, STEP_CODE);
        assert_eq!(failure_step(&PairError::NoAnswer, false).0, STEP_CONSOLE);
        assert_eq!(failure_step(&PairError::Address, true).0, STEP_CONSOLE);
        assert_eq!(failure_step(&PairError::Timeout, true).0, STEP_CODE);
    }

    #[test]
    fn code_takes_digits_only() {
        assert_eq!(code_digits("1234 5678"), "12345678");
        assert_eq!(code_digits("12a3"), "123");
        assert_eq!(code_digits("1234567890"), "12345678");
        assert_eq!(code_digits(""), "");
    }

    #[test]
    fn accounts_are_listed_once_and_hidden_in_streamer_mode() {
        let a = |id: &str, name: &str| (id.to_string(), name.to_string());
        let one = account_id_to_base64(&[1, 2, 3, 4, 5, 6, 7, 8]);
        let two = account_id_to_base64(&[8, 7, 6, 5, 4, 3, 2, 1]);
        let linked = [a(&one, "")];
        let saved = [a(&one, "can_ps"), a(&two, "mert"), a("bozuk", "x")];
        let list = merge_accounts(&linked, &saved, false);
        assert_eq!(list, vec![a(&one, "can_ps"), a(&two, "mert")]);
        let hidden = merge_accounts(&linked, &saved, true);
        assert_eq!(hidden.len(), 2);
        assert!(hidden.iter().all(|(_, l)| !l.contains("can_ps") && !l.contains("mert")));
    }

    #[test]
    fn no_answer_is_reported() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let quiet = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let to = quiet.local_addr().unwrap();
            let err = register_at(to, to, &[0; 8], 1234_5678).await.unwrap_err();
            assert_eq!(err, PairError::NoAnswer);
        });
    }
}
