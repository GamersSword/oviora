//! Real requests against a started server, all on 127.0.0.1.

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicU16, Ordering};
use std::time::Instant;

use tokio::runtime::Runtime;

use super::*;

const WAIT: Duration = Duration::from_secs(5);

/// Ports of its own for every test, away from a running app's
fn tune() -> Tune {
    static NEXT: AtomicU16 = AtomicU16::new(48100);
    let port = NEXT.fetch_add(PORT_TRIES + 10, Ordering::Relaxed);
    Tune { finder_port: port, first_port: port, loopback: true, ..Tune::default() }
}

fn runtime() -> Runtime {
    tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap()
}

struct Folder(PathBuf);

impl Folder {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("oviora-phone-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn ini(&self) -> String {
        fs::read_to_string(self.0.join("platform.ini")).unwrap_or_default()
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn server(name: &str) -> (Folder, Runtime, Screen) {
    let (folder, rt) = (Folder::new(name), runtime());
    let screen = Screen::tuned(folder.0.clone(), rt.handle().clone(), tune());
    screen.start();
    assert!(screen.snapshot().running);
    (folder, rt, screen)
}

fn split(url: &str) -> (String, String) {
    let (host, key) = url.strip_prefix("http://").unwrap().split_once("/?k=").unwrap();
    (host.to_string(), key.to_string())
}

fn connect(host: &str) -> TcpStream {
    let s = TcpStream::connect(host).unwrap();
    s.set_read_timeout(Some(WAIT)).unwrap();
    s
}

/// The whole answer to one raw request ("" when the server just closed)
fn raw(host: &str, request: &str) -> String {
    let mut s = connect(host);
    let _ = s.write_all(request.as_bytes());
    let mut all = Vec::new();
    let _ = s.read_to_end(&mut all);
    String::from_utf8(all).unwrap()
}

fn get(host: &str, target: &str) -> String {
    raw(host, &format!("GET {target} HTTP/1.1\r\nHost: {host}\r\n\r\n"))
}

fn expected(status: &str, kind: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

/// An open `/olay`
struct Phone {
    lines: BufReader<TcpStream>,
}

impl Phone {
    fn open(host: &str, key: &str) -> Self {
        let mut s = connect(host);
        write!(s, "GET /olay?k={key} HTTP/1.1\r\nHost: {host}\r\nAccept: text/event-stream\r\n\r\n").unwrap();
        let mut phone = Self { lines: BufReader::new(s) };
        let head = [
            "HTTP/1.1 200 OK\r\n",
            "Content-Type: text/event-stream; charset=utf-8\r\n",
            "Cache-Control: no-store\r\n",
            "X-Accel-Buffering: no\r\n",
            "Connection: keep-alive\r\n",
            "\r\n",
            "retry: 1000\n",
            "\n",
        ];
        for line in head {
            assert_eq!(phone.line(), line);
        }
        phone
    }

    /// "" at the end of the stream
    fn line(&mut self) -> String {
        let mut l = String::new();
        match self.lines.read_line(&mut l) {
            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => panic!("nothing came"),
            _ => l,
        }
    }

    fn event(&mut self) -> String {
        let l = self.line();
        assert_eq!(self.line(), "\n");
        l.strip_prefix("data: ").unwrap().trim_end().to_string()
    }
}

fn wait_for(screen: &Screen, what: impl Fn(&Snapshot) -> bool) {
    let start = Instant::now();
    while !what(&screen.snapshot()) {
        assert!(start.elapsed() < WAIT, "{:?}", screen.snapshot());
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn every_address() {
    let (_f, _rt, screen) = server("addresses");
    let shown = screen.snapshot();
    let (host, key) = split(&shown.url);
    assert!(host.starts_with("127.0.0.1:"));
    assert_eq!((key.len(), shown.code.len(), shown.clients, shown.error.as_str()), (16, 6, 0, ""));
    assert!(!format!("{shown:?}").contains(&key));

    let page = get(&host, &format!("/?k={key}"));
    assert_eq!(page, expected("200 OK", "text/html; charset=utf-8", &super::page(str::to_string)));
    assert!(page.contains("<div id=\"wait\">Altyazı bekleniyor…</div>") && page.contains("<button id=\"go\">Başlat</button>"));
    assert!(page.contains("<button id=\"full\">Tam ekran</button>") && page.ends_with("</script></body></html>"));
    screen.set_translator(|s| format!("<{s}>"));
    assert!(get(&host, &format!("/?k={key}")).contains("<button id=\"go\">&lt;Başlat&gt;</button>"));

    let pair = get(&host, &format!("/eslestir?c={}", shown.code));
    let id = screen.inner.lock().keys.id.clone();
    let body = format!("{{\"id\":\"{id}\",\"k\":\"{key}\",\"name\":{}}}", json(&net::pc_name()));
    assert_eq!(pair, expected("200 OK", "application/json", &body));

    let refused = expected("403 Forbidden", "text/plain; charset=utf-8", "Oviora");
    for target in ["/", "/?k=", "/?k=AAAAAAAAAAAAAAAA", "/olay", "/olay?k=AAAAAAAAAAAAAAAA", "/x"] {
        assert_eq!(get(&host, target), refused, "{target}");
    }
    assert_eq!(get(&host, &format!("/x?k={key}")), expected("404 Not Found", "text/plain", ""));
    let not_get = expected("405 Method Not Allowed", "text/plain", "");
    assert_eq!(raw(&host, &format!("POST /?k={key} HTTP/1.1\r\n\r\n")), not_get);
    assert_eq!(raw(&host, "GET /\r\n\r\n"), not_get);
    assert_eq!(raw(&host, &format!("GET / HTTP/1.1\r\nX: {}", "a".repeat(MAX_REQUEST))), "");
}

#[test]
fn request_in_pieces_and_never_finished() {
    let (folder, rt) = (Folder::new("pieces"), runtime());
    let tune = Tune { request_time: Duration::from_millis(400), ..tune() };
    let screen = Screen::tuned(folder.0.clone(), rt.handle().clone(), tune);
    screen.start();
    let (host, key) = split(&screen.snapshot().url);
    let mut s = connect(&host);
    for piece in ["GET /x?k=", &key, " HTTP/1.1\r\nHost: x\r\n", "\r\n"] {
        s.write_all(piece.as_bytes()).unwrap();
        std::thread::sleep(Duration::from_millis(20));
    }
    let mut all = String::new();
    s.read_to_string(&mut all).unwrap();
    assert!(all.starts_with("HTTP/1.1 404 "));

    let start = Instant::now();
    assert_eq!(raw(&host, "GET / HTTP/1.1\r\n"), "");
    assert!(start.elapsed() >= Duration::from_millis(300) && start.elapsed() < WAIT);
}

#[test]
fn ten_wrong_codes() {
    let (_f, _rt, screen) = server("wrong");
    let (host, _) = split(&screen.snapshot().url);
    let code = screen.snapshot().code;
    let (wrong, right) = (get(&host, "/eslestir?c=000000"), format!("/eslestir?c={code}"));
    assert_eq!(wrong, expected("403 Forbidden", "text/plain", ""));
    // A right code starts the count over
    assert!(get(&host, &right).starts_with("HTTP/1.1 200 "));
    for _ in 0..10 {
        assert!(get(&host, "/eslestir").starts_with("HTTP/1.1 403 "));
    }
    let too_many = expected("429 Too Many Requests", "text/plain", "");
    assert_eq!(get(&host, &right), too_many);
    // A new code does not open it either, ten minutes do
    screen.refresh_code();
    let (host, _) = split(&screen.snapshot().url);
    let right = format!("/eslestir?c={}", screen.snapshot().code);
    assert_eq!(get(&host, &right), too_many);
    for times in screen.inner.lock().wrong_codes.values_mut() {
        times.iter_mut().for_each(|t| *t -= WRONG_CODE_WINDOW_MS + 1000);
    }
    assert!(get(&host, &right).starts_with("HTTP/1.1 200 "));
}

#[test]
fn lines_and_client_count() {
    let (_f, rt, screen) = server("lines");
    let (host, key) = split(&screen.snapshot().url);
    let mut seen = screen.subscribe();
    let mut one = Phone::open(&host, &key);
    assert_eq!(one.event(), r#"{"n":0,"s":"","t":""}"#);
    rt.block_on(async { tokio::time::timeout(WAIT, seen.wait_for(|s| s.clients == 1)).await.unwrap().unwrap().clone() });

    screen.set_text("Merhaba \"dünya\"\nikinci\u{1}", "Hello");
    let line = "{\"n\":1,\"s\":\"Hello\",\"t\":\"Merhaba \\\"dünya\\\"\\nikinci\\u0001\"}";
    assert_eq!(one.event(), line);
    // The same line again is not sent; a phone that comes later starts with the line on screen
    screen.set_text("Merhaba \"dünya\"\nikinci\u{1}", "Hello");
    let mut two = Phone::open(&host, &key);
    assert_eq!(two.event(), line);
    wait_for(&screen, |s| s.clients == 2);
    screen.set_text("", "");
    for phone in [&mut one, &mut two] {
        assert_eq!(phone.event(), r#"{"n":2,"s":"","t":""}"#);
    }

    // Six at most
    let more: Vec<Phone> = (0..4).map(|_| Phone::open(&host, &key)).collect();
    wait_for(&screen, |s| s.clients == 6);
    assert_eq!(get(&host, &format!("/olay?k={key}")), expected("503 Service Unavailable", "text/plain", ""));
    drop(more);
    wait_for(&screen, |s| s.clients == 2);
    two.lines.get_ref().shutdown(Shutdown::Both).unwrap();
    wait_for(&screen, |s| s.clients == 1);
    drop(one);
    wait_for(&screen, |s| s.clients == 0);
}

#[test]
fn heartbeat() {
    let (folder, rt) = (Folder::new("beat"), runtime());
    let tune = Tune { heartbeat: Duration::from_millis(150), ..tune() };
    let screen = Screen::tuned(folder.0.clone(), rt.handle().clone(), tune);
    screen.start();
    let (host, key) = split(&screen.snapshot().url);
    let mut phone = Phone::open(&host, &key);
    phone.event();
    for _ in 0..3 {
        assert_eq!((phone.line().as_str(), phone.line().as_str()), (": \n", "\n"));
    }
    assert_eq!(Tune::default().heartbeat, Duration::from_secs(15));
}

#[test]
fn refresh_ends_old_access() {
    let (_f, _rt, screen) = server("refresh");
    let before = screen.snapshot();
    let (host, old) = split(&before.url);
    let id = screen.inner.lock().keys.id.clone();
    let mut phone = Phone::open(&host, &old);
    phone.event();
    screen.refresh_code();
    let after = screen.snapshot();
    let (new_host, new) = split(&after.url);
    assert!(after.running && after.clients == 0 && new != old);
    // The address stays, so only the key in it is new; the phone app knows this PC by its id
    assert_eq!((new_host.as_str(), screen.inner.lock().keys.id.as_str()), (host.as_str(), id.as_str()));
    assert_eq!(phone.line(), "");
    assert!(get(&host, &format!("/olay?k={old}")).starts_with("HTTP/1.1 403 "));
    if after.code != before.code {
        assert!(get(&host, &format!("/eslestir?c={}", before.code)).starts_with("HTTP/1.1 403 "));
    }
    assert!(get(&host, &format!("/eslestir?c={}", after.code)).contains(&new));
    Phone::open(&host, &new).event();
}

#[test]
fn stop_frees_the_port() {
    let (_f, _rt, screen) = server("port");
    let (host, key) = split(&screen.snapshot().url);
    for round in 0..30 {
        let mut phone = Phone::open(&host, &key);
        phone.event();
        if round % 2 == 0 {
            screen.stop();
            let s = screen.snapshot();
            assert!(!s.running && s.url.is_empty() && s.clients == 0 && s.code.len() == 6);
            screen.start();
        } else {
            screen.inner.close();
            screen.inner.listen(true);
        }
        assert_eq!(split(&screen.snapshot().url), (host.clone(), key.clone()), "round {round}");
        assert_eq!(phone.line(), "");
    }
    screen.stop();
    assert!(TcpStream::connect(&host).is_err());
}

#[test]
fn resume_and_what_is_kept() {
    let (folder, rt, ports) = (Folder::new("resume"), runtime(), tune());
    let other = "[yakamoz_server]\r\nuser=ali\r\n";
    fs::write(folder.0.join("platform.ini"), other).unwrap();
    let open = || Screen::tuned(folder.0.clone(), rt.handle().clone(), ports);

    let screen = open();
    screen.resume();
    assert_eq!((screen.snapshot(), folder.ini().as_str()), (Snapshot::default(), other));
    screen.start();
    let first = screen.snapshot();
    let (host, key) = split(&first.url);
    let ini = folder.ini();
    assert!(ini.starts_with(other) && ini.contains("[altyazi-ekrani]\r\non=true\r\n"));
    assert!(ini.contains(&format!("code={}\r\n", first.code)) && ini.replace('"', "").contains("\r\nkey=dpapi1:") == cfg!(windows));
    assert!(!ini.contains(&key) || !cfg!(windows));
    drop(screen);
    assert!(TcpStream::connect(&host).is_err());

    // The next run: the same address, key and code by itself, and nothing written
    let screen = open();
    screen.resume();
    assert_eq!((screen.snapshot(), folder.ini()), (first.clone(), ini));
    Phone::open(&host, &key).event();
    // A code renewed while stopped is the next start's
    screen.stop();
    assert!(folder.ini().contains("on=false"));
    screen.refresh_code();
    let renewed = screen.snapshot();
    assert!(!renewed.running && renewed.url.is_empty());
    drop(screen);

    let screen = open();
    screen.resume();
    assert!(!screen.snapshot().running);
    screen.start();
    assert_eq!(screen.snapshot().code, renewed.code);
    assert_ne!(split(&screen.snapshot().url).1, key);
    drop(screen);
    let files: Vec<_> = fs::read_dir(&folder.0).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert_eq!(files, ["platform.ini"]);
}

#[test]
fn unreadable_settings_are_left_alone() {
    let (folder, rt) = (Folder::new("damaged"), runtime());
    let damaged = b"[yakamoz_server]\r\nuser=\xff\xfe\r\n";
    fs::write(folder.0.join("platform.ini"), damaged).unwrap();
    let screen = Screen::tuned(folder.0.clone(), rt.handle().clone(), tune());
    screen.start();
    let before = screen.snapshot();
    assert!(before.running);
    screen.refresh_code();
    assert!(screen.snapshot().running && screen.snapshot().url != before.url);
    assert_eq!(fs::read(folder.0.join("platform.ini")).unwrap(), damaged);
}

#[test]
fn finder() {
    let (_f, _rt, screen) = server("finder");
    let (host, _) = split(&screen.snapshot().url);
    let (port, finder) = (host.rsplit(':').next().unwrap(), screen.inner.tune.finder_port);
    let phone = UdpSocket::bind("127.0.0.1:0").unwrap();
    phone.set_read_timeout(Some(WAIT)).unwrap();
    // Not the question: no answer; a phone that is gone when the answer comes does not end it
    phone.send_to(b"hello", ("127.0.0.1", finder)).unwrap();
    for _ in 0..5 {
        UdpSocket::bind("127.0.0.1:0").unwrap().send_to(b"OVIORA-ALTYAZI-ARA 1", ("127.0.0.1", finder)).unwrap();
    }
    std::thread::sleep(Duration::from_millis(100));
    phone.send_to(b"OVIORA-ALTYAZI-ARA 1", ("127.0.0.1", finder)).unwrap();
    let mut buf = [0u8; 2048];
    let (n, _) = phone.recv_from(&mut buf).unwrap();
    let id = screen.inner.lock().keys.id.clone();
    let answer = format!("{{\"id\":\"{id}\",\"name\":{},\"oviora\":\"altyazi\",\"port\":{port},\"v\":1}}", json(&net::pc_name()));
    assert_eq!(std::str::from_utf8(&buf[..n]).unwrap(), answer);
}

#[test]
fn no_free_port() {
    let (folder, rt, ports) = (Folder::new("ports"), runtime(), tune());
    let mut taken: Vec<_> = (0..PORT_TRIES).map(|i| std::net::TcpListener::bind(("127.0.0.1", ports.first_port + i)).unwrap()).collect();
    let screen = Screen::tuned(folder.0.clone(), rt.handle().clone(), ports);
    screen.start();
    let s = screen.snapshot();
    assert_eq!((s.running, s.url.as_str(), s.error.as_str()), (false, "", "Bağlantı noktası açılamadı."));
    // The next free one; the error goes
    drop(taken.remove(3));
    screen.start();
    let s = screen.snapshot();
    assert!(s.running && s.error.is_empty());
}

/// The way the app's own test run uses it: the real ports, on this PC only
#[test]
fn local_only_keeps_nothing() {
    let (folder, rt) = (Folder::new("local"), runtime());
    let screen = Screen::new(&folder.0, rt.handle().clone());
    screen.set_local_only(true);
    screen.start();
    let s = screen.snapshot();
    let (host, key) = split(&s.url);
    let port: u16 = host.strip_prefix("127.0.0.1:").unwrap().parse().unwrap();
    assert!((47823..47843).contains(&port));
    Phone::open(&host, &key).event();
    screen.refresh_code();
    screen.stop();
    assert_eq!(fs::read_dir(&folder.0).unwrap().count(), 0);
}
