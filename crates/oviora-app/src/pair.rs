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
use oviora_remoteplay::{ProfileRecord, encode_profile};
use slint::{ComponentHandle, SharedString};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};
use zeroize::Zeroize;

use crate::live::PlayTarget;
use crate::{AppWindow, Diyalog};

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
            Self::Address => "Adres geçersiz. Konsolun IP adresini yaz (örneğin 192.168.1.20).".into(),
            Self::NoAnswer => "Konsol yanıt vermedi. Açık ve bu bilgisayarla aynı ağda olduğundan emin ol.".into(),
            Self::Network(e) => format!("Konsola bağlanılamadı ({e}). Adresi ve ağı kontrol edip yeniden dene."),
            Self::Refused(_) => {
                "Kaydedilemedi: kod ya da adres yanlış olabilir. Konsoldaki kodu ve adresi kontrol edip yeniden dene.".into()
            }
            Self::Protocol(_) => "Konsolun yanıtı anlaşılamadı. Kodu yenileyip yeniden dene.".into(),
            Self::Timeout => "Konsol zamanında yanıt vermedi. Kodu yenileyip yeniden dene.".into(),
        }
    }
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
pub struct SavedLan {
    pub name: String,
    pub host: String,
    pub console_id: String,
    pub wake: Option<u64>,
}

impl SavedLan {
    /// The same console as a discovered one: its address, or its id
    pub fn matches(&self, h: &oviora_proto::discovery::DiscoveryHost) -> bool {
        h.host_addr.as_deref().is_some_and(|a| a.eq_ignore_ascii_case(&self.host))
            || h.host_id.as_deref().is_some_and(|i| !i.is_empty() && i.eq_ignore_ascii_case(&self.console_id))
    }
}

/// The pairings of this app's folder, then the installed app's (one per address). Read again at most every 3 s:
/// the home page refreshes often and every file is a DPAPI decrypt.
pub fn saved_consoles() -> std::rc::Rc<Vec<SavedLan>> {
    thread_local! {
        static CACHE: std::cell::RefCell<Option<(std::time::Instant, std::rc::Rc<Vec<SavedLan>>)>> = const { std::cell::RefCell::new(None) };
    }
    CACHE.with(|cache| {
        if let Some((at, list)) = cache.borrow().as_ref() {
            if at.elapsed() < std::time::Duration::from_secs(3) {
                return list.clone();
            }
        }
        let mut out: Vec<SavedLan> = Vec::new();
        for dir in [own_dir(), oviora_rp::profile::default_dir()].into_iter().flatten() {
            for c in oviora_rp::profile::load_all(&dir) {
                if out.iter().any(|o| o.host.eq_ignore_ascii_case(&c.host)) {
                    continue;
                }
                let name = saved_name(&dir.join(format!("{}.dat", c.id))).unwrap_or_else(|| "PS5".to_string());
                out.push(SavedLan {
                    name,
                    host: c.host.clone(),
                    console_id: c.console_id.clone(),
                    wake: oviora_proto::discovery::wakeup_credential_from_regist_key(&c.lan_target().regist_key).ok(),
                });
            }
        }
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
    [own_dir(), oviora_rp::profile::default_dir()]
        .into_iter()
        .flatten()
        .any(|d| oviora_rp::profile::load_all(&d).iter().any(|c| c.host.eq_ignore_ascii_case(host)))
}

/// Saves a registration as `<dir>\<id>.dat` (ProfileStore.cpp saveProfile): the same host reuses its file, else
/// a fresh random id. Returns the file.
pub fn save(dir: &Path, host: &str, account: &AccountId, h: &RegisteredHost) -> Result<PathBuf, String> {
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
    let sealed = protect(&plain).ok_or_else(|| "şifrelenemedi".to_string())?;
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let existing = oviora_rp::profile::load_all(dir).into_iter().find(|c| c.host.eq_ignore_ascii_case(&record.host)).map(|c| c.id.clone());
    let id = match existing {
        Some(id) => id,
        None => {
            let mut raw = [0u8; 16];
            random(&mut raw).map_err(|_| "rastgele ad alınamadı".to_string())?;
            raw.iter().map(|b| format!("{b:02x}")).collect()
        }
    };
    let path = dir.join(format!("{id}.dat"));
    let temp = dir.join(format!("{id}.dat.{}.tmp", std::process::id()));
    std::fs::write(&temp, &sealed).map_err(|e| e.to_string())?;
    if let Err(e) = std::fs::rename(&temp, &path) {
        let _ = std::fs::remove_file(&temp);
        return Err(e.to_string());
    }
    Ok(path)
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

/// The name saved by `save_name`, if any
pub fn saved_name(profile: &Path) -> Option<String> {
    let name = std::fs::read_to_string(profile.with_extension("name")).ok()?;
    let name = name.trim();
    (!name.is_empty()).then(|| name.chars().take(64).collect())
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

struct Ctx {
    app: slint::Weak<AppWindow>,
    handle: tokio::runtime::Handle,
    service: Option<PlatformService>,
    play: Rc<dyn Fn(PlayTarget)>,
    /// "Kaydet ve oyna": the console to play once paired
    then: RefCell<Option<PlayTarget>>,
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
    d.on_pair_close(|| {
        let Some(c) = ctx() else { return };
        c.generation.set(c.generation.get() + 1);
        let done = app_get(&c, |d| d.get_pair_done());
        let then = c.then.borrow_mut().take();
        if let Some(app) = c.app.upgrade() {
            let d = app.global::<Diyalog>();
            d.set_pair_open(false);
            d.set_pair_busy(false);
            d.set_pair_pin(SharedString::new());
        }
        // "Oyna" after a successful pairing
        if let (true, Some(PlayTarget::Lan { name, address, host_id, ready, running_app, .. })) = (done, then) {
            (c.play)(PlayTarget::Lan { name, address, host_id, ready, running_app, registered: true });
        }
    });
}

fn app_get<T: Default>(c: &Ctx, f: impl FnOnce(&Diyalog) -> T) -> T {
    c.app.upgrade().map(|a| f(&a.global::<Diyalog>())).unwrap_or_default()
}

/// The PSN account linked to the Oviora account (base64), if any
fn linked_account() -> Option<String> {
    let c = ctx()?;
    let acc = c.service.as_ref()?.snapshot().account?;
    let id = acc.psn_account_id.trim().to_string();
    let parsed = account_id_from_base64(&id).or_else(|| account_id_from_decimal(&id))?;
    Some(account_id_to_base64(&parsed))
}

/// Opens the dialog; `then` a console to play once paired (live.rs "Kaydet ve oyna"), None from "Konsol ekle"
pub fn open(then: Option<PlayTarget>) {
    let Some(c) = ctx() else { return };
    let Some(app) = c.app.upgrade() else { return };
    c.generation.set(c.generation.get() + 1);
    let (name, host) = match &then {
        Some(PlayTarget::Lan { name, address, .. }) => (name.clone(), address.clone()),
        _ => (String::new(), String::new()),
    };
    *c.then.borrow_mut() = then;
    let linked = linked_account();
    let d = app.global::<Diyalog>();
    d.set_pair_name(name.into());
    d.set_pair_host(host.into());
    d.set_pair_account(linked.clone().unwrap_or_default().into());
    d.set_pair_linked(linked.is_some());
    d.set_pair_pin(SharedString::new());
    d.set_pair_busy(false);
    d.set_pair_done(false);
    d.set_pair_status(SharedString::new());
    d.set_pair_error(false);
    d.set_pair_play(c.then.borrow().is_some());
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
    let fail = |text: &str| {
        d.set_pair_status(text.into());
        d.set_pair_error(true);
    };
    if resolve(&host).is_err() {
        return fail("Adres geçersiz. Konsolun IP adresini yaz (örneğin 192.168.1.20).");
    }
    let Some(account) = account_id_from_base64(&account_text).or_else(|| account_id_from_decimal(&account_text)) else {
        return fail("Hesap kimliği geçersiz: base64 biçiminde (12 karakter) ya da sayısal olmalı.");
    };
    let Some(pin) = parse_pairing_pin(&pin_text) else {
        return fail("Kod 8 haneli olmalı; konsolun gösterdiği kodu yaz.");
    };
    pin_text.zeroize();
    d.set_pair_pin(SharedString::new());
    if read_only() {
        return fail("Bu oturum salt okunur açıldı (--read-only); kayıt yazılamaz.");
    }
    let Some(dir) = own_dir() else {
        return fail("Kayıt klasörü bulunamadı.");
    };
    d.set_pair_busy(true);
    d.set_pair_error(false);
    d.set_pair_status("Konsola kaydediliyor…".into());
    let name = d.get_pair_name().trim().to_string();
    let generation = c.generation.get();
    let weak = c.app.clone();
    c.handle.spawn(async move {
        let result = match register(&host, &account, pin).await {
            Ok(h) => save(&dir, &host, &account, &h)
                .map(|path| {
                    // "Ad" empty: the console's own name
                    save_name(&path, if name.is_empty() { &h.server_nickname } else { &name });
                    h.server_nickname.clone()
                })
                .map_err(|e| format!("Kaydedildi ama dosyaya yazılamadı: {e}")),
            Err(e) => Err(e.text()),
        };
        let _ = slint::invoke_from_event_loop(move || {
            let Some(c) = ctx() else { return };
            if c.generation.get() != generation {
                return;
            }
            let Some(app) = weak.upgrade() else { return };
            let d = app.global::<Diyalog>();
            d.set_pair_busy(false);
            match result {
                Ok(nick) => {
                    if d.get_pair_name().trim().is_empty() && !nick.is_empty() {
                        d.set_pair_name(nick.into());
                    }
                    d.set_pair_done(true);
                    d.set_pair_error(false);
                    d.set_pair_status("Kaydedildi. Konsol ana ekranda.".into());
                }
                Err(text) => {
                    d.set_pair_error(true);
                    d.set_pair_status(text.into());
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
        let _ = std::fs::remove_dir_all(&dir);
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
