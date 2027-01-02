//! PlatformService against a local mock HTTPS server (self-signed certificate, pinned by its SHA-256):
//! sign-in, stored sessions, polling, errors, E2E messages between two clients, leases, update fallback.
//! No live server is contacted.
#![cfg(feature = "service")]

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use oviora_platform::http::ApiClient;
use oviora_platform::server::{ConnectionCode, cert_sha256_hex};
use oviora_platform::service::{PlatformEvent, PlatformService, ServerLink, ServiceConfig, SessionState, Timing};
use oviora_platform::store::DataStore;
use oviora_platform::update_check::UpdateStatus;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::broadcast;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::{self, pki_types::PrivateKeyDer, pki_types::PrivatePkcs8KeyDer};

const VERSION: &str = "2026.12.13-1200";

// ---------------------------------------------------------------- mock server

#[derive(Default)]
struct Backend {
    /// Every request: (action, body, user-agent, content-type).
    log: Vec<(String, Value, String, String)>,
    tokens: HashMap<String, String>,
    keys: HashMap<String, Vec<Value>>,
    messages: Vec<Value>,
    next_id: i64,
    /// Answer `me` with relogin once.
    kill_token: bool,
    groups_404: bool,
    me_500: bool,
    kick_on_poll: bool,
}

impl Backend {
    fn count(&self, action: &str) -> usize {
        self.log.iter().filter(|(a, ..)| a == action).count()
    }

    fn handle(&mut self, body: Value, ua: String, ct: String) -> (u16, Value) {
        let action = body["a"].as_str().unwrap_or("").to_string();
        self.log.push((action.clone(), body.clone(), ua, ct));
        let token = body["token"].as_str().unwrap_or("").to_string();
        let user = self.tokens.get(&token).cloned();
        let need_user = !matches!(action.as_str(), "login" | "register");
        if need_user && user.is_none() {
            return (401, json!({ "error": "Oturum geçersiz.", "relogin": true }));
        }
        let user = user.unwrap_or_default();
        match action.as_str() {
            "login" => {
                let name = body["user"].as_str().unwrap_or("");
                if body["pass"] != "dogru-sifre" {
                    return (403, json!({ "error": "Kullanıcı adı ya da şifre yanlış." }));
                }
                let tok = format!("tok-{name}");
                self.tokens.insert(tok.clone(), name.to_string());
                (200, json!({ "token": tok, "user": name }))
            }
            "psn_relay_http" => match body["op"].as_str().unwrap_or("") {
                "create" => (200, json!({ "status": 201, "body": "{}" })),
                "view" => (200, json!({ "status": 0, "body": "", "error": "Sony'ye ulaşılamadı." })),
                _ => (403, json!({ "error": "Bu oturum artık geçerli değil." })),
            },
            "me" => {
                if self.me_500 {
                    return (500, json!(null));
                }
                if self.kill_token {
                    self.kill_token = false;
                    self.tokens.remove(&token);
                    return (401, json!({ "error": "Başka bir yerden çıkış yapıldı.", "relogin": true }));
                }
                (
                    200,
                    json!({
                        "user": user,
                        "psn": true,
                        "psn_account": "123",
                        "psn_links": [{ "id": 7, "n": 1, "name": "PSN 1", "primary": true, "consoles": 1 }],
                        "psn_links_max": 3,
                        "consoles": [{ "duid": "AABB", "name": "Salon PS5", "ps5": "p1", "mine": true, "shared": ["bob"], "psn_link": 7 }],
                        "available": [
                            { "duid": "AABB", "name": "Salon PS5", "host": user, "mine": true, "busy": "" },
                            { "duid": "CCDD", "name": "Bob PS5", "host": "bob", "mine": false, "busy": "" }
                        ],
                        "friends": [{ "name": "bob", "online": true, "shares": ["Bob PS5"],
                            "presence": { "state": "playing", "game": "Astro Bot", "host": "", "own": true, "since": 0 } }],
                        "incoming": [], "outgoing": []
                    }),
                )
            }
            "groups" => {
                if self.groups_404 {
                    return (404, json!({ "error": "unknown action" }));
                }
                (200, json!({ "groups": [{ "id": 5, "name": "Ekip", "owner": "alice", "mine": true,
                    "members": [{ "name": "alice", "me": user == "alice" }, { "name": "bob", "me": user == "bob" }] }] }))
            }
            "events" => (200, json!({ "events": [{ "id": 3, "type": "friend_request", "from": "carol", "t": 1_700_000_000 }], "last": 3 })),
            "e2e_key_put" => {
                let list = self.keys.entry(user.clone()).or_default();
                list.retain(|k| k["device"] != body["device"]);
                list.push(json!({ "device": body["device"], "pub": body["pub"] }));
                (200, json!({ "ok": true }))
            }
            "e2e_keys" => {
                let mut out = serde_json::Map::new();
                for u in body["users"].as_array().into_iter().flatten() {
                    let u = u.as_str().unwrap_or("").to_lowercase();
                    if let Some(k) = self.keys.get(&u) {
                        out.insert(u, Value::Array(k.clone()));
                    }
                }
                (200, json!({ "keys": out }))
            }
            "msg_send" => {
                self.next_id += 1;
                let id = self.next_id;
                let all = body["items"].as_array().cloned().unwrap_or_default();
                for item in all {
                    let to = item["user"].as_str().map(str::to_string).or_else(|| body["to"].as_str().map(str::to_string)).unwrap_or_default();
                    self.messages.push(json!({ "id": id, "from": user, "to": to, "from_device": body["from_device"],
                        "device": item["device"], "mid": body["mid"], "group": body["group"].as_i64().unwrap_or(0),
                        "eph": item["eph"], "nonce": item["nonce"], "ct": item["ct"], "at": 1_700_000_100 }));
                }
                (200, json!({ "id": id, "at": 1_700_000_100 }))
            }
            "msg_fetch" => {
                let since = body["since"].as_f64().unwrap_or(0.0) as i64;
                let device = body["device"].as_str().unwrap_or("");
                let list: Vec<Value> = self
                    .messages
                    .iter()
                    .filter(|m| m["device"] == device && m["id"].as_i64().unwrap_or(0) > since)
                    .cloned()
                    .collect();
                (200, json!({ "messages": list }))
            }
            "msg_read" => (200, json!({ "ok": true })),
            "lease" => (200, json!({ "mode": "psn", "token": "psn-secret", "account_id": "acc", "duid": body["duid"], "nickname": "bob", "relay": true })),
            "poll" => {
                if self.kick_on_poll {
                    (200, json!({ "kick": true, "reason": "time", "text": "Süren doldu." }))
                } else {
                    (200, json!({ "remaining_s": 500, "allowed_games": [] }))
                }
            }
            "ended" => (200, json!({ "ok": true })),
            "update" => (200, json!({ "none": true })),
            _ => (400, json!({ "error": "unknown action" })),
        }
    }
}

struct Mock {
    url: String,
    fingerprint: String,
    backend: Arc<Mutex<Backend>>,
}

impl Mock {
    fn code(&self) -> ConnectionCode {
        ConnectionCode {
            server_url: self.url.clone(),
            cert_fp: self.fingerprint.clone(),
            publisher_pub: String::new(),
        }
    }

    fn backend(&self) -> std::sync::MutexGuard<'_, Backend> {
        self.backend.lock().unwrap()
    }
}

async fn read_request<S: tokio::io::AsyncRead + Unpin>(s: &mut S) -> Option<(HashMap<String, String>, Vec<u8>)> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let head_end = loop {
        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break p;
        }
        let n = s.read(&mut tmp).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
    let mut headers = HashMap::new();
    for line in head.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_lowercase(), v.trim().to_string());
        }
    }
    let len: usize = headers.get("content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
    let mut body = buf[head_end + 4..].to_vec();
    while body.len() < len {
        let n = s.read(&mut tmp).await.ok()?;
        if n == 0 {
            return None;
        }
        body.extend_from_slice(&tmp[..n]);
    }
    Some((headers, body))
}

async fn start_mock() -> Mock {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let cert = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()]).unwrap();
    let der = cert.cert.der().clone();
    let fingerprint = cert_sha256_hex(der.as_ref());
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der()));
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(rustls::crypto::aws_lc_rs::default_provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![der], key)
        .unwrap();
    let acceptor = TlsAcceptor::from(Arc::new(config));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("https://127.0.0.1:{}/yakamoz/api.php", listener.local_addr().unwrap().port());
    let backend = Arc::new(Mutex::new(Backend::default()));
    let b = backend.clone();
    tokio::spawn(async move {
        loop {
            let Ok((tcp, _)) = listener.accept().await else { return };
            let acceptor = acceptor.clone();
            let b = b.clone();
            tokio::spawn(async move {
                let Ok(mut tls) = acceptor.accept(tcp).await else { return };
                while let Some((headers, body)) = read_request(&mut tls).await {
                    let req: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                    let (status, reply) = b.lock().unwrap().handle(
                        req,
                        headers.get("user-agent").cloned().unwrap_or_default(),
                        headers.get("content-type").cloned().unwrap_or_default(),
                    );
                    let text = if reply.is_null() { String::new() } else { reply.to_string() };
                    let reason = match status {
                        200 => "OK",
                        401 => "Unauthorized",
                        403 => "Forbidden",
                        404 => "Not Found",
                        500 => "Internal Server Error",
                        _ => "Bad Request",
                    };
                    let resp = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{text}",
                        text.len()
                    );
                    if tls.write_all(resp.as_bytes()).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    Mock { url, fingerprint, backend }
}

// ---------------------------------------------------------------- helpers

fn temp_dir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("oviora-platform-svc-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn config(mock: &Mock, dir: &PathBuf) -> ServiceConfig {
    let mut cfg = ServiceConfig::new(dir);
    cfg.app_dir = None;
    cfg.server = Some(mock.code());
    cfg.installed_version = Some(VERSION.to_string());
    cfg.messaging = false;
    cfg.update_checks = false;
    cfg.discord = false;
    cfg.github_api_url = "https://127.0.0.1:1/releases/latest".to_string();
    cfg.timing = Timing {
        account: Duration::from_millis(150),
        link_recheck: Duration::from_millis(50),
        first_update: Duration::from_secs(3600),
        update: Duration::from_secs(3600),
        messages: Duration::from_millis(150),
        messages_open: Duration::from_millis(100),
        session_poll: Duration::from_millis(100),
        lease_wait: Duration::from_millis(100),
        lease_wait_max: Duration::from_secs(5),
    };
    cfg
}

async fn wait_event(rx: &mut broadcast::Receiver<PlatformEvent>, mut pred: impl FnMut(&PlatformEvent) -> bool) -> PlatformEvent {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match rx.recv().await {
                Ok(e) if pred(&e) => return e,
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(e) => panic!("events closed: {e}"),
            }
        }
    })
    .await
    .expect("event did not come")
}

async fn wait_until(mut cond: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while !cond() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("condition not reached");
}

// ---------------------------------------------------------------- tests

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pinning_headers_and_envelope() {
    let mock = start_mock().await;
    mock.backend().tokens.insert("t1".into(), "alice".into());
    let api = ApiClient::new(&mock.url, &mock.fingerprint).unwrap();
    let reply = api.post("me", Default::default(), VERSION, "t1").await;
    assert!(reply.ok(), "{:?}", reply.error);
    assert_eq!(reply.json["user"], "alice");
    {
        let b = mock.backend();
        let (action, body, ua, ct) = b.log.last().unwrap();
        assert_eq!(action, "me");
        assert_eq!(body["client"], format!("win:{VERSION}"));
        assert_eq!(body["token"], "t1");
        assert_eq!(ua, "Mozilla/5.0");
        assert_eq!(ct, "application/json");
    }

    // Another certificate's fingerprint: the connection is refused before anything is sent
    let before = mock.backend().log.len();
    let wrong = ApiClient::new(&mock.url, &"00".repeat(32)).unwrap();
    let reply = wrong.post("me", Default::default(), VERSION, "t1").await;
    let err = reply.error.unwrap();
    assert!(err.starts_with("Sunucuya ulaşılamadı ("), "{err}");
    assert_eq!(mock.backend().log.len(), before);

    // The system verifier (no pin) does not trust a self-signed certificate either
    let unpinned = ApiClient::new(&mock.url, "").unwrap();
    assert!(unpinned.post("me", Default::default(), VERSION, "t1").await.error.is_some());
    assert!(ApiClient::new("http://127.0.0.1/api.php", "").is_err());

    // A secret goes in spliced, never as a JSON value built elsewhere
    let reply = api.post_secret("psn_wide_link", Default::default(), VERSION, "t1", "npsso", b"abcdefghijklmnop").await;
    assert_eq!(reply.http_status, 400);
    assert_eq!(mock.backend().log.last().unwrap().1["npsso"], "abcdefghijklmnop");
}

/// A line in front of the mock that swallows its first connections, and can cut one after the request went through.
/// Returns the mock's address through it and how many connections came.
async fn bad_line(mock: &Mock, swallowed: usize, cut: bool) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
    let to = mock.url.trim_start_matches("https://").split('/').next().unwrap().to_owned();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = mock.url.replace(&to, &listener.local_addr().unwrap().to_string());
    let seen = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = seen.clone();
    let backend = mock.backend.clone();
    tokio::spawn(async move {
        let mut kept = Vec::new();
        loop {
            let Ok((mut tcp, _)) = listener.accept().await else { return };
            if count.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < swallowed {
                kept.push(tcp);
                continue;
            }
            let (to, backend) = (to.clone(), backend.clone());
            tokio::spawn(async move {
                let mut out = tokio::net::TcpStream::connect(to).await.unwrap();
                let arrived = async {
                    while !cut || backend.lock().unwrap().log.is_empty() {
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    }
                };
                tokio::select! {
                    _ = tokio::io::copy_bidirectional(&mut tcp, &mut out) => {}
                    () = arrived => {}
                }
            });
        }
    });
    (url, seen)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn relay_answers_tell_a_refusal_from_a_lost_request() {
    use oviora_platform::service::RelayHttpError::{Refused, Unreached};
    let mock = start_mock().await;
    let dir = temp_dir("relay-http");
    let service = PlatformService::start(config(&mock, &dir)).unwrap();
    service.login("alice", "dogru-sifre", "").await.unwrap();
    let relay = service.psn_relay("s1");
    assert_eq!(relay.http("create", None, None).await, Ok((201, "{}".into())));
    assert!(matches!(relay.http("view", None, None).await, Err(Unreached(_))));
    assert_eq!(relay.http("leave", None, None).await, Err(Refused("Bu oturum artık geçerli değil.".into())));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lost_connection_is_opened_again_but_a_sent_request_is_not_repeated() {
    use std::sync::atomic::Ordering::SeqCst;
    // The first connection never answers (as on a line that loses packets): the second one carries the request, once
    let mock = start_mock().await;
    mock.backend().tokens.insert("t1".into(), "alice".into());
    let (url, seen) = bad_line(&mock, 1, false).await;
    let started = std::time::Instant::now();
    let reply = ApiClient::new(&url, &mock.fingerprint).unwrap().post("me", Default::default(), VERSION, "t1").await;
    assert!(reply.ok(), "{:?}", reply.error);
    assert!(started.elapsed() < Duration::from_secs(9), "{:?}", started.elapsed());
    assert_eq!((seen.load(SeqCst), mock.backend().count("me")), (2, 1));

    // Cut after the server took the request: an error, never a second request
    let mock = start_mock().await;
    mock.backend().tokens.insert("t1".into(), "alice".into());
    let (url, seen) = bad_line(&mock, 0, true).await;
    let _ = ApiClient::new(&url, &mock.fingerprint).unwrap().post("me", Default::default(), VERSION, "t1").await;
    assert_eq!((seen.load(SeqCst), mock.backend().count("me")), (1, 1));

    // Nobody there: said soon
    let started = std::time::Instant::now();
    let reply = ApiClient::new("https://127.0.0.1:9/api.php", "").unwrap().post("me", Default::default(), VERSION, "").await;
    assert!(reply.unreachable());
    assert!(started.elapsed() < Duration::from_secs(12), "{:?}", started.elapsed());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sign_in_polls_and_stores_the_session() {
    let mock = start_mock().await;
    let dir = temp_dir("signin");
    let service = PlatformService::start(config(&mock, &dir)).unwrap();
    let mut rx = service.subscribe();
    assert!(service.snapshot().configured);
    assert!(!service.snapshot().signed_in);

    // Wrong password: the server's text, the C++ dialog title, nothing stored
    let err = service.login("alice", "yanlis", "").await.unwrap_err();
    assert_eq!(err, "Kullanıcı adı ya da şifre yanlış.");
    let e = wait_event(&mut rx, |e| matches!(e, PlatformEvent::Message { .. })).await;
    assert_eq!(e, PlatformEvent::Message { title: "Giriş yapılamadı".into(), text: err });

    service.login("alice", "dogru-sifre", "").await.unwrap();
    wait_event(&mut rx, |e| matches!(e, PlatformEvent::SignedIn { user } if user == "alice")).await;
    let e = wait_event(&mut rx, |e| matches!(e, PlatformEvent::AccountChanged(_))).await;
    let PlatformEvent::AccountChanged(c) = e else { unreachable!() };
    assert!(c.consoles && c.available && c.friends && c.psn_links);
    wait_until(|| service.snapshot().groups.is_some() && !service.snapshot().notifications.is_empty()).await;

    let snap = service.snapshot();
    assert!(snap.signed_in);
    let account = snap.account.unwrap();
    assert_eq!(account.consoles.len(), 1);
    assert_eq!(account.available.len(), 2);
    assert_eq!(account.psn_links[0].id, 7);
    assert_eq!(account.friends[0].presence.state, "playing");
    assert_eq!(snap.groups.unwrap().groups[0].name, "Ekip");
    assert_eq!(snap.notifications[0].event_type, "friend_request");
    // Nothing seen on this PC before: listed, not announced
    assert_eq!(snap.unread_notifications, 0);

    // The token is on disk, DPAPI-protected, and the events cursor too
    let stored = DataStore::new(&dir, None, true).load_session();
    assert_eq!(stored.user, "alice");
    assert_eq!(stored.token.as_str(), "tok-alice");
    let ini = std::fs::read_to_string(dir.join("platform.ini")).unwrap();
    if cfg!(windows) {
        assert!(!ini.contains("tok-alice"));
        assert!(ini.contains("dpapi1:"));
    }
    wait_until(|| DataStore::new(&dir, None, true).events_last() == 3).await;

    // Polling: me again within a few ticks; an unchanged account emits nothing new
    let n = mock.backend().count("me");
    wait_until(|| mock.backend().count("me") >= n + 2).await;
    service.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stored_session_relogin_and_errors() {
    let mock = start_mock().await;
    let dir = temp_dir("stored");
    mock.backend().tokens.insert("tok-alice".into(), "alice".into());
    DataStore::new(&dir, None, false).save_session(&mock.url, "tok-alice", "alice").unwrap();

    // A stored login polls at once
    let service = PlatformService::start(config(&mock, &dir)).unwrap();
    let mut rx = service.subscribe();
    assert!(service.snapshot().signed_in);
    wait_until(|| service.snapshot().account.is_some()).await;

    // HTTP 500 without an error text: Qt's transport error inside the Turkish message
    mock.backend().me_500 = true;
    let err = service.refresh_account().await.unwrap_err();
    assert_eq!(err, "Sunucuya ulaşılamadı (server replied: 500 Internal Server Error)");
    mock.backend().me_500 = false;

    // The server ended the login: signed out with its reason, token gone from disk
    mock.backend().kill_token = true;
    let _ = service.refresh_account().await;
    let e = wait_event(&mut rx, |e| matches!(e, PlatformEvent::SignedOut { .. })).await;
    assert_eq!(e, PlatformEvent::SignedOut { reason: Some("Başka bir yerden çıkış yapıldı.".into()) });
    wait_event(&mut rx, |e| matches!(e, PlatformEvent::Message { title, .. } if title == "Oturum kapandı")).await;
    assert!(!service.snapshot().signed_in);
    assert!(service.snapshot().account.is_none());
    assert!(DataStore::new(&dir, None, true).load_session().token.is_empty());
    service.shutdown();

    // A login stored for another server is not used
    let dir2 = temp_dir("stored-other");
    DataStore::new(&dir2, None, false).save_session("https://10.0.0.1/api.php", "tok-alice", "alice").unwrap();
    let other = PlatformService::start(config(&mock, &dir2)).unwrap();
    assert!(!other.snapshot().signed_in);
    other.shutdown();
}

/// Lost and found again: told once each way, the account kept; one lost request alone is not told
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn link_lost_and_back() {
    let mock = start_mock().await;
    let dir = temp_dir("link");
    mock.backend().tokens.insert("tok-alice".into(), "alice".into());
    DataStore::new(&dir, None, false).save_session(&mock.url, "tok-alice", "alice").unwrap();
    let mut cfg = config(&mock, &dir);
    cfg.timing.account = Duration::from_millis(400);
    let service = PlatformService::start(cfg).unwrap();
    let mut rx = service.subscribe();
    wait_until(|| service.snapshot().link == ServerLink::Online).await;

    // A single miss: asked again after 50 ms, the answer comes, nothing is told
    mock.backend().me_500 = true;
    let _ = service.refresh_account().await;
    mock.backend().me_500 = false;
    wait_until(|| mock.backend().count("me") >= 4).await;
    assert_eq!(service.snapshot().link, ServerLink::Online);
    while let Ok(e) = rx.try_recv() {
        assert!(!matches!(e, PlatformEvent::LinkChanged(ServerLink::Offline)), "{e:?}");
    }

    mock.backend().me_500 = true;
    wait_event(&mut rx, |e| *e == PlatformEvent::LinkChanged(ServerLink::Offline)).await;
    assert!(service.snapshot().account.is_some());
    service.retry_link().await;
    assert_eq!(service.snapshot().link, ServerLink::Offline);
    mock.backend().me_500 = false;
    wait_event(&mut rx, |e| *e == PlatformEvent::LinkChanged(ServerLink::Online)).await;
    service.shutdown();
}

/// Nothing listens there: told with the first try, no account to show
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn link_never_there() {
    let mock = start_mock().await;
    let dir = temp_dir("link-none");
    let free = TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap().port();
    let mut code = mock.code();
    code.server_url = format!("https://127.0.0.1:{free}/yakamoz/api.php");
    DataStore::new(&dir, None, false).save_session(&code.server_url, "tok-alice", "alice").unwrap();
    let mut cfg = config(&mock, &dir);
    cfg.server = Some(code);
    let service = PlatformService::start(cfg).unwrap();
    assert_eq!(service.snapshot().link, ServerLink::Connecting);
    wait_until(|| service.snapshot().link == ServerLink::Offline).await;
    let s = service.snapshot();
    assert!(s.signed_in && s.account.is_none());
    service.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn groups_unsupported_and_read_only() {
    let mock = start_mock().await;
    mock.backend().groups_404 = true;
    mock.backend().tokens.insert("tok-alice".into(), "alice".into());
    let dir = temp_dir("readonly");
    DataStore::new(&dir, None, false).save_session(&mock.url, "tok-alice", "alice").unwrap();
    let before = std::fs::read(dir.join("platform.ini")).unwrap();

    let mut cfg = config(&mock, &dir);
    cfg.read_only = true;
    let service = PlatformService::start(cfg).unwrap();
    wait_until(|| service.snapshot().account.is_some()).await;
    let n = mock.backend().count("me");
    wait_until(|| mock.backend().count("me") >= n + 2).await;
    // An older server without groups is asked once per sign-in
    assert_eq!(mock.backend().count("groups"), 1);
    service.shutdown();
    // Read-only: the data folder is exactly as it was (no events cursor, no token rewrite, no key)
    assert_eq!(std::fs::read(dir.join("platform.ini")).unwrap(), before);
    assert!(!dir.join("mesajlar.dat").exists());
    assert_eq!(mock.backend().count("e2e_key_put"), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e2e_messages_between_two_clients() {
    let mock = start_mock().await;
    let start = |name: &str| {
        let dir = temp_dir(&format!("msg-{name}"));
        let mut cfg = config(&mock, &dir);
        cfg.messaging = true;
        (PlatformService::start(cfg).unwrap(), dir)
    };
    let (alice, alice_dir) = start("alice");
    let (bob, _bob_dir) = start("bob");
    let mut bob_rx = bob.subscribe();
    alice.login("alice", "dogru-sifre", "").await.unwrap();
    bob.login("bob", "dogru-sifre", "").await.unwrap();
    wait_until(|| alice.snapshot().messages.ready && bob.snapshot().messages.ready).await;

    alice.send_message("bob", "merhaba bob").await.unwrap();
    let e = wait_event(&mut bob_rx, |e| matches!(e, PlatformEvent::IncomingMessage { .. })).await;
    assert_eq!(
        e,
        PlatformEvent::IncomingMessage { from: "alice".into(), preview: "merhaba bob".into(), group: 0, group_name: String::new() }
    );
    let conv = bob.conversation("alice", 0);
    assert_eq!(conv.len(), 1);
    assert_eq!(conv[0].message.text, "merhaba bob");
    assert!(!conv[0].message.failed);
    assert_eq!(bob.snapshot().messages.unread_total, 1);
    bob.open_chat("alice");
    wait_until(|| bob.snapshot().messages.unread_total == 0).await;

    // Alice's copy: sent (server id), kept DPAPI-sealed on disk
    let mine = alice.conversation("bob", 0);
    assert_eq!(mine.len(), 1);
    assert!(mine[0].message.id > 0);
    let sealed = std::fs::read_to_string(alice_dir.join("mesajlar.dat")).unwrap();
    assert!(!sealed.contains("merhaba bob") || !cfg!(windows));

    // Group message: one copy per member device
    bob.close_chat();
    alice.send_group_message(5, "ekibe selam").await.unwrap();
    let e = wait_event(&mut bob_rx, |e| matches!(e, PlatformEvent::IncomingMessage { group: 5, .. })).await;
    assert_eq!(
        e,
        PlatformEvent::IncomingMessage { from: "alice".into(), preview: "ekibe selam".into(), group: 5, group_name: "Ekip".into() }
    );

    // A friend without a key: failed, with the C++ text
    let err = alice.send_message("carol", "selam").await.unwrap_err();
    assert!(err.contains("henüz mesajlaşmayı açmamış"), "{err}");
    alice.shutdown();
    bob.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lease_poll_kick_and_update_fallback() {
    let mock = start_mock().await;
    let dir = temp_dir("lease");
    let service = PlatformService::start(config(&mock, &dir)).unwrap();
    let mut rx = service.subscribe();
    service.login("alice", "dogru-sifre", "").await.unwrap();

    let grant = service.connect_to("bob", "CCDD").await.unwrap();
    assert_eq!(grant.psn_token.as_str(), "psn-secret");
    assert_eq!(grant.duid, "CCDD");
    assert_eq!(grant.target, 1_000_100);
    assert!(!grant.relay_sid.is_empty());
    assert!(!format!("{grant:?}").contains("psn-secret"));
    assert_eq!(service.snapshot().session.state, SessionState::Playing);
    wait_until(|| service.snapshot().session.remaining_s == 500).await;
    // 500 s left: the 10-minute warning
    wait_event(&mut rx, |e| matches!(e, PlatformEvent::Message { title, .. } if title == "Süre azalıyor")).await;

    mock.backend().kick_on_poll = true;
    let e = wait_event(&mut rx, |e| matches!(e, PlatformEvent::SessionKicked { .. })).await;
    assert_eq!(e, PlatformEvent::SessionKicked { rest: false, title: "Oturum sonlandırıldı".into(), text: "Süren doldu.".into() });
    assert_eq!(service.snapshot().session.state, SessionState::Idle);
    wait_until(|| mock.backend().count("ended") == 1).await;

    // GitHub unreachable: the server's update action answers (no release published)
    let status = service.check_update().await;
    assert_eq!(status, UpdateStatus::None { text: "Henüz yayınlanmış bir güncelleme yok.".into() });
    service.shutdown();
}

// ---------------------------------------------------------------- paket: update download and install

/// A zip with every entry deflated on its own (what github_surum.py writes) and its central directory.
fn build_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central = Vec::new();
    for (name, data) in entries {
        let packed = miniz_oxide::deflate::compress_to_vec(data, 6);
        let crc = oviora_platform::crc32(data);
        let offset = out.len() as u32;
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&8u16.to_le_bytes());
        out.extend_from_slice(&[0, 0, 0, 0]);
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&(packed.len() as u32).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(&packed);
        central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&8u16.to_le_bytes());
        central.extend_from_slice(&[0, 0, 0, 0]);
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&(packed.len() as u32).to_le_bytes());
        central.extend_from_slice(&(data.len() as u32).to_le_bytes());
        central.extend_from_slice(&(name.len() as u16).to_le_bytes());
        central.extend_from_slice(&[0; 12]);
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name.as_bytes());
    }
    let dir_at = out.len() as u32;
    let n = entries.len() as u16;
    out.extend_from_slice(&central);
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&[0, 0, 0, 0]);
    out.extend_from_slice(&n.to_le_bytes());
    out.extend_from_slice(&n.to_le_bytes());
    out.extend_from_slice(&(central.len() as u32).to_le_bytes());
    out.extend_from_slice(&dir_at.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

/// A release zip as github_surum.py makes it: Oviora/<files> + the signed list. Returns (zip, public key).
fn signed_release_zip(version: &str, files: &[(&str, &[u8])], key_seed: u8) -> (Vec<u8>, String) {
    use ed25519_dalek::Signer;
    let list: Vec<Value> = files
        .iter()
        .map(|(p, d)| json!({ "path": p, "sha256": oviora_platform::util::sha256_hex(d), "size": d.len() }))
        .collect();
    let manifest =
        json!({ "version": version, "notes": "Güncelleme yolu denendi.", "files": list, "history": [] }).to_string();
    let key = ed25519_dalek::SigningKey::from_bytes(&[key_seed; 32]);
    let sig = oviora_platform::util::to_base64(&key.sign(manifest.as_bytes()).to_bytes());
    let public = oviora_platform::util::to_base64(&key.verifying_key().to_bytes());
    let names: Vec<String> = files.iter().map(|(p, _)| format!("Oviora/{p}")).collect();
    let mut entries: Vec<(&str, &[u8])> = names.iter().map(String::as_str).zip(files.iter().map(|(_, d)| *d)).collect();
    entries.push(("Oviora/surum-dosyalari.json", manifest.as_bytes()));
    entries.push(("Oviora/surum-dosyalari.sig", sig.as_bytes()));
    (build_zip(&entries), public)
}

/// A local stand-in for GitHub (plain HTTP): `/latest` (the releases API) and `/zip` (Range requests only).
async fn start_fake_github(zip: Vec<u8>, version: &str) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let latest = json!({ "assets": [{ "name": format!("Oviora-{version}.zip"),
        "browser_download_url": format!("{base}/zip"), "size": zip.len() }] })
    .to_string();
    let zip = Arc::new(zip);
    tokio::spawn(async move {
        loop {
            let Ok((mut tcp, _)) = listener.accept().await else { return };
            let (zip, latest) = (zip.clone(), latest.clone());
            tokio::spawn(async move {
                while let Some((headers, _)) = read_request(&mut tcp).await {
                    let range = headers.get("range").cloned().unwrap_or_default();
                    let (status, body) = if let Some(r) = range.strip_prefix("bytes=") {
                        let (a, b) = r.split_once('-').unwrap();
                        let a: usize = a.parse().unwrap();
                        let b: usize = b.parse::<usize>().unwrap().min(zip.len() - 1);
                        ("206 Partial Content", zip[a..=b].to_vec())
                    } else {
                        ("200 OK", latest.as_bytes().to_vec())
                    };
                    let head = format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\n\r\n", body.len());
                    if tcp.write_all(head.as_bytes()).await.is_err() || tcp.write_all(&body).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    format!("{base}/latest")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn update_downloads_verifies_and_installs() {
    use oviora_platform::service::ApplyOutcome;
    const NEW: &str = "2026.12.15-2000";
    let mock = start_mock().await;
    let dir = temp_dir("upd-data");
    let app = temp_dir("upd-app");
    std::fs::write(app.join("Oviora.exe"), b"old program").unwrap();
    std::fs::create_dir_all(app.join("shaders")).unwrap();
    std::fs::write(app.join("shaders/a.dxil"), b"same shader").unwrap();
    let files: [(&str, &[u8]); 3] = [
        ("Oviora.exe", b"new program"),
        ("shaders/a.dxil", b"same shader"),
        ("runtime/config/new.json", b"{\"x\":1}"),
    ];
    let (zip, public) = signed_release_zip(NEW, &files, 7);

    // A build without installing: the release is only named
    let mut cfg = config(&mock, &dir);
    cfg.app_dir = Some(app.clone());
    cfg.github_api_url = start_fake_github(zip.clone(), NEW).await;
    cfg.github_publisher_pub = public.clone();
    let service = PlatformService::start(cfg.clone()).unwrap();
    service.login("alice", "dogru-sifre", "").await.unwrap();
    let status = service.check_update().await;
    assert_eq!(
        status,
        UpdateStatus::None { text: format!("Sunucudaki sürüm: {NEW} (bu derlemede güncelleme kapalı).") }
    );
    assert_eq!(service.apply_update(false), ApplyOutcome::NotReady);
    service.shutdown();

    // Signed with another key: nothing is fetched
    let mut bad = cfg.clone();
    bad.update_install = true;
    bad.github_publisher_pub = signed_release_zip(NEW, &files, 9).1;
    let service = PlatformService::start(bad).unwrap();
    wait_until(|| service.snapshot().signed_in).await;
    let status = service.check_update().await;
    assert_eq!(status, UpdateStatus::Error { text: "Güncellemenin imzası doğrulanamadı, kurulmadı.".into() });
    assert!(!app.join("_guncelleme").exists());
    service.shutdown();

    // The shipped program: the two changed files are staged, then installed while it "runs"
    cfg.update_install = true;
    let service = PlatformService::start(cfg.clone()).unwrap();
    wait_until(|| service.snapshot().signed_in).await;
    let mut rx = service.subscribe();
    let status = service.check_update().await;
    assert_eq!(
        status,
        UpdateStatus::Ready { version: NEW.into(), text: format!("Sürüm {NEW} indirildi. Yeniden başlatınca kurulur.") }
    );
    wait_event(&mut rx, |e| {
        matches!(e, PlatformEvent::UpdateChanged(UpdateStatus::Downloading { done, total, .. }) if done == total)
    })
    .await;
    assert_eq!(std::fs::read(app.join("_guncelleme/Oviora.exe")).unwrap(), b"new program");
    assert!(app.join("_guncelleme/runtime/config/new.json").is_file());
    assert!(!app.join("_guncelleme/shaders/a.dxil").exists(), "an unchanged file is not fetched");
    // Checking again while staged changes nothing
    assert!(matches!(service.check_update().await, UpdateStatus::Ready { .. }));
    // A game runs: it waits (said once)
    assert_eq!(service.apply_update(true), ApplyOutcome::Waiting);
    wait_event(&mut rx, |e| matches!(e, PlatformEvent::Message { text, .. } if text == "Oyun bitince kurulacak.")).await;
    assert_eq!(service.apply_update(true), ApplyOutcome::Waiting);
    match service.apply_update(false) {
        ApplyOutcome::Installed { version, moved, restart } => {
            assert_eq!(version, NEW);
            assert_eq!(moved, 2);
            assert_eq!(restart, app.join("Oviora.exe"));
        }
        other => panic!("not installed: {other:?}"),
    }
    assert_eq!(std::fs::read(app.join("Oviora.exe")).unwrap(), b"new program");
    assert_eq!(std::fs::read(app.join("Oviora.exe.eski")).unwrap(), b"old program");
    assert!(!app.join("_guncelleme").exists());
    service.shutdown();

    // The next start: the installed version is the new one, "Bu sürümde" once, the old files go
    let mut next = cfg.clone();
    next.installed_version = None;
    assert_eq!(DataStore::new(&dir, Some(app.clone()), false).installed_version(), NEW);
    let service = PlatformService::start(next).unwrap();
    assert_eq!(service.take_whats_new(), Some(("Güncelleme yolu denendi.".to_string(), 1)));
    assert_eq!(service.take_whats_new(), None);
    assert_eq!(oviora_platform::update_install::cleanup_old_files(&app), 1);
    // Same release again: nothing to fetch
    wait_until(|| service.snapshot().signed_in).await;
    let status = service.check_update().await;
    assert_eq!(status, UpdateStatus::None { text: format!("Oviora güncel (sürüm {NEW}).") });
    service.shutdown();
}

/// The server's move from the IP to the domain: a login stored under the old address stays, a `sunucu.txt` with the
/// old address leads to the domain; a login for some other server is still dropped. No request is made here.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn old_address_goes_on_at_the_domain() {
    use oviora_platform::store::{DEFAULT_SERVER_URL, DataStore, OLD_SERVER_URL};
    let start = |dir: &PathBuf| {
        let mut cfg = ServiceConfig::new(dir);
        cfg.app_dir = None;
        cfg.messaging = false;
        cfg.update_checks = false;
        cfg.discord = false;
        cfg.read_only = false;
        cfg.installed_version = Some(VERSION.to_string());
        cfg.timing.account = Duration::from_secs(3600);
        cfg
    };
    for (name, file, srv, kept) in [
        ("old", false, OLD_SERVER_URL, true),
        ("old-file", true, OLD_SERVER_URL, true),
        ("new", false, DEFAULT_SERVER_URL, true),
        ("other", false, "https://192.0.2.1/yakamoz/api.php", false),
    ] {
        let dir = temp_dir(&format!("move-{name}"));
        let store = DataStore::new(&dir, None, false);
        store.save_session(srv, "not-a-real-token", "ali").unwrap();
        if file {
            let json = format!("{{\"v\":3,\"srv\":\"{OLD_SERVER_URL}\",\"fp\":\"{}\",\"pub\":\"k\"}}", "ab".repeat(32));
            let code = oviora_platform::util::to_base64(json.as_bytes()).replace('+', "-").replace('/', "_");
            std::fs::write(dir.join("sunucu.txt"), format!("YAKAMOZ-SUNUCU-{}", code.trim_end_matches('='))).unwrap();
        }
        let cfg = start(&dir);
        // Looked at before the first request could come back
        let service = PlatformService::start(cfg).unwrap();
        let snap = service.snapshot();
        service.shutdown();
        assert_eq!(snap.server_url, DEFAULT_SERVER_URL, "{name}");
        assert_eq!(snap.signed_in, kept, "{name}");
        let saved = store.load_session();
        assert_eq!(saved.server_url, DEFAULT_SERVER_URL, "{name}");
        assert_eq!(saved.token.as_str(), if kept { "not-a-real-token" } else { "" }, "{name}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
