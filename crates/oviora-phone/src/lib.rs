//! The translated subtitle on a phone (`src/platform/SubtitleScreen.cpp`, the same protocol, version 1). A small
//! HTTP server on this PC's home network pushes every new line at once over one open connection (server-sent
//! events). The phone app finds this PC with a UDP question and pairs once with the 6-digit code; any other
//! phone opens the page from the QR code of [`Snapshot::url`]. A kept key keeps other devices out.
//!
//! ```text
//! UDP 47823  "OVIORA-ALTYAZI-ARA 1"  ->  {"id":<this PC>,"name":<PC name>,"oviora":"altyazi","port":<TCP>,"v":1}
//! GET /eslestir?c=<code>  ->  {"id","k":<key>,"name"} (403 wrong code; 429 after 10 wrong ones in 10 minutes)
//! GET /olay?k=<key>       ->  text/event-stream, data: {"n":<serial>,"s":<original line>,"t":<translated line>}
//! GET /?k=<key>           ->  the page for a phone's browser
//! ```
#![deny(unsafe_code)]

mod http;
mod keys;
mod net;
mod store;
#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::future::poll_fn;
use std::net::{IpAddr, Ipv4Addr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::Poll;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::runtime::Handle;
use tokio::sync::{mpsc, watch};
use tokio::task::{AbortHandle, JoinSet};

use http::{html_escape, json, query_value, response};
use keys::{Keys, same};
use store::Store;

const PORT_TRIES: u16 = 20;
const MAX_PHONES: usize = 6;
/// Open connections at once, those still asking among them
const MAX_CONNECTIONS: usize = 64;
const MAX_REQUEST: usize = 8192;
const MAX_WRONG_CODES: usize = 10;
const WRONG_CODE_WINDOW_MS: i64 = 10 * 60 * 1000;
const QUESTION: &[u8] = b"OVIORA-ALTYAZI-ARA";

/// What the tests change; the app always runs with `default()`
#[derive(Clone, Copy)]
struct Tune {
    /// UDP: where the phone app asks
    finder_port: u16,
    /// TCP: the first free one from here (the address stays the same between runs unless taken)
    first_port: u16,
    heartbeat: Duration,
    /// A request that never finishes is dropped
    request_time: Duration,
    /// 127.0.0.1 only, but remembered as usual
    loopback: bool,
}

impl Default for Tune {
    fn default() -> Self {
        Self {
            finder_port: 47823,
            first_port: 47823,
            heartbeat: Duration::from_secs(15),
            request_time: Duration::from_secs(10),
            loopback: false,
        }
    }
}

/// What the interface shows
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Snapshot {
    pub running: bool,
    /// The 6 digits the phone app asks for once ("" before the first start); shown as "123 456"
    pub code: String,
    /// `http://<this PC>:<port>/?k=<key>`, also for the QR code; "" when stopped. Holds the key: never log it
    pub url: String,
    /// Phones with the page or the app open now
    pub clients: usize,
    /// Why the last start failed (already translated), or ""
    pub error: String,
}

impl std::fmt::Debug for Snapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Snapshot")
            .field("running", &self.running)
            .field("clients", &self.clients)
            .field("error", &self.error)
            .finish_non_exhaustive()
    }
}

/// The subtitle sharing of one running app. Every call may come from any thread and returns when it took effect;
/// `start`, `resume` and `refresh_code` take a few milliseconds (settings file, sockets).
pub struct Screen {
    inner: Arc<Inner>,
}

struct Inner {
    store: Store,
    handle: Handle,
    tune: Tune,
    /// One start / stop / refresh at a time; taken before `state`
    ops: Mutex<()>,
    state: Mutex<State>,
    shown: watch::Sender<Snapshot>,
}

struct State {
    /// The listening socket is owned here, so `stop` frees the port before it returns
    listener: Option<TcpListener>,
    /// The accepting task; the connections end with it
    task: Option<AbortHandle>,
    /// Grows at every close: a connection of an earlier run gets nothing any more
    run: u64,
    streams: Vec<(u64, mpsc::UnboundedSender<Arc<str>>)>,
    next_stream: u64,
    /// Per address: when a wrong code came (the last 10 minutes)
    wrong_codes: HashMap<IpAddr, Vec<i64>>,
    keys: Keys,
    url: String,
    error: String,
    text: String,
    source: String,
    serial: u64,
    local_only: bool,
    translate: fn(&str) -> String,
}

impl Screen {
    /// `store_dir`: the app's data folder; `platform.ini` in it keeps the key, the code and whether sharing was on.
    /// Nothing is read or opened before `start` or `resume`.
    pub fn new(store_dir: impl Into<PathBuf>, handle: Handle) -> Self {
        Self::tuned(store_dir.into(), handle, Tune::default())
    }

    fn tuned(store_dir: PathBuf, handle: Handle, tune: Tune) -> Self {
        let state = State {
            listener: None,
            task: None,
            run: 0,
            streams: Vec::new(),
            next_stream: 0,
            wrong_codes: HashMap::new(),
            keys: Keys::default(),
            url: String::new(),
            error: String::new(),
            text: String::new(),
            source: String::new(),
            serial: 0,
            local_only: false,
            translate: str::to_string,
        };
        Self {
            inner: Arc::new(Inner {
                store: Store::new(store_dir),
                handle,
                tune,
                ops: Mutex::new(()),
                state: Mutex::new(state),
                shown: watch::Sender::new(Snapshot::default()),
            }),
        }
    }

    /// The interface language for the page's three texts and the errors (the app's `i18n::tr`; the sources are
    /// Turkish and in the catalog). Asked again at every page, so a language change needs no call.
    pub fn set_translator(&self, translate: fn(&str) -> String) {
        self.inner.lock().translate = translate;
    }

    /// Starts serving and remembers it (the next `resume` serves again); Windows may ask to allow it once
    pub fn start(&self) {
        let _one = self.inner.ops();
        if !self.inner.lock().local_only {
            self.inner.store.set_on(true);
        }
        self.inner.listen(true);
    }

    /// At the app's start: serves again when it was left on
    pub fn resume(&self) {
        let _one = self.inner.ops();
        if self.inner.store.on() {
            self.inner.listen(true);
        }
    }

    /// Stops serving, drops every phone and remembers it
    pub fn stop(&self) {
        let _one = self.inner.ops();
        if !self.inner.lock().local_only {
            self.inner.store.set_on(false);
        }
        self.inner.close();
        self.inner.publish(&self.inner.lock());
    }

    /// A new key and code: paired phones must pair again
    pub fn refresh_code(&self) {
        let _one = self.inner.ops();
        let was = self.inner.lock().listener.is_some();
        self.inner.close();
        self.inner.load_keys(true);
        eprintln!("subtitle-screen: new pairing code and key");
        if was {
            self.inner.listen(false);
        } else {
            self.inner.publish(&self.inner.lock());
        }
    }

    /// The line on screen now ("" for none) and its original: pushed to every phone at once
    pub fn set_text(&self, translated: &str, source: &str) {
        let mut st = self.inner.lock();
        if st.text == translated && st.source == source {
            return;
        }
        st.text = translated.to_string();
        st.source = source.to_string();
        st.serial += 1;
        if !st.streams.is_empty() {
            st.push(st.event().into());
        }
    }

    /// Test runs: this PC only (127.0.0.1), so no firewall question comes up; nothing is remembered. Before `start`.
    pub fn set_local_only(&self, on: bool) {
        self.inner.lock().local_only = on;
    }

    pub fn snapshot(&self) -> Snapshot {
        self.inner.shown.borrow().clone()
    }

    /// Changes whenever the snapshot does; ends when the `Screen` is dropped
    pub fn subscribe(&self) -> watch::Receiver<Snapshot> {
        self.inner.shown.subscribe()
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        let _one = self.inner.ops();
        self.inner.close();
    }
}

impl State {
    fn event(&self) -> String {
        format!("data: {{\"n\":{},\"s\":{},\"t\":{}}}\n\n", self.serial, json(&self.source), json(&self.text))
    }

    fn push(&self, what: Arc<str>) {
        for (_, phone) in &self.streams {
            // A phone that just left takes itself off the list
            let _ = phone.send(what.clone());
        }
    }

    fn pairing_allowed(&mut self, ip: IpAddr) -> bool {
        let now = now_ms();
        self.wrong_codes.retain(|_, times| {
            times.retain(|&t| t >= now - WRONG_CODE_WINDOW_MS);
            !times.is_empty()
        });
        self.wrong_codes.get(&ip).is_none_or(|times| times.len() < MAX_WRONG_CODES)
    }
}

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

/// What a finished request gets
enum Answer {
    Reply(Vec<u8>),
    Stream(Phone, mpsc::UnboundedReceiver<Arc<str>>),
    /// The sharing was stopped meanwhile
    Nothing,
}

/// One phone on the list; off it when its connection ends
struct Phone {
    inner: Arc<Inner>,
    id: u64,
}

impl Drop for Phone {
    fn drop(&mut self) {
        let mut st = self.inner.lock();
        st.streams.retain(|(id, _)| *id != self.id);
        self.inner.publish(&st);
    }
}

impl Inner {
    fn ops(&self) -> MutexGuard<'_, ()> {
        self.ops.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn publish(&self, st: &State) {
        let now = Snapshot {
            running: st.listener.is_some(),
            code: st.keys.code.clone(),
            url: st.url.clone(),
            clients: st.streams.len(),
            error: st.error.clone(),
        };
        self.shown.send_if_modified(|shown| {
            let changed = *shown != now;
            *shown = now;
            changed
        });
    }

    fn load_keys(&self, renew: bool) {
        let mut st = self.lock();
        if st.local_only {
            if renew || st.keys.key.is_empty() {
                st.keys = Keys::new();
            }
            return;
        }
        drop(st);
        let keys = self.store.keys(renew);
        self.lock().keys = keys;
    }

    /// `load`: the kept key and code first (not right after new ones were made)
    fn listen(self: &Arc<Self>, load: bool) {
        if self.lock().listener.is_some() {
            return;
        }
        if load {
            self.load_keys(false);
        }
        let (loopback, translate) = {
            let st = self.lock();
            (st.local_only || self.tune.loopback, st.translate)
        };
        let ip = if loopback { Ipv4Addr::LOCALHOST } else { Ipv4Addr::UNSPECIFIED };
        // The sockets belong to the runtime they were made in
        let _runtime = self.handle.enter();
        let bound = (0..PORT_TRIES).find_map(|i| {
            let s = std::net::TcpListener::bind((ip, self.tune.first_port + i)).ok()?;
            s.set_nonblocking(true).ok()?;
            let port = s.local_addr().ok()?.port();
            Some((TcpListener::from_std(s).ok()?, port))
        });
        let host = if loopback { Some(ip) } else { net::home_address() };
        let ((listener, port), host) = match (bound, host) {
            (Some(b), Some(h)) => (b, h),
            (bound, _) => {
                let (log, text) = match bound {
                    None => ("no free port", "Bağlantı noktası açılamadı."),
                    Some(_) => ("no home network address", "Bu bilgisayar bir ev ağına bağlı görünmüyor."),
                };
                eprintln!("subtitle-screen: {log}");
                let text = translate(text);
                let mut st = self.lock();
                st.error = text;
                st.url.clear();
                self.publish(&st);
                return;
            }
        };
        // Another program on the finder's port: the app is then paired by address
        let finder = net::finder_socket(ip, self.tune.finder_port).and_then(UdpSocket::from_std);
        if finder.is_err() {
            eprintln!("subtitle-screen: the finder port is taken; the phone app cannot find this PC by itself");
        }
        // The address names the key: only where it is and its port go to the log
        eprintln!("subtitle-screen: serving on {host}:{port}");
        let mut st = self.lock();
        st.error.clear();
        st.url = format!("http://{host}:{port}/?k={}", st.keys.key);
        st.listener = Some(listener);
        st.task = Some(self.handle.spawn(self.clone().serve(st.run, finder.ok(), port)).abort_handle());
        self.publish(&st);
    }

    fn close(&self) {
        let mut st = self.lock();
        if st.listener.take().is_some() {
            eprintln!("subtitle-screen: stopped");
        }
        let task = st.task.take();
        st.run += 1;
        st.streams.clear();
        st.url.clear();
        // The ending connections take the lock themselves
        drop(st);
        if let Some(task) = task {
            task.abort();
        }
    }

    /// Accepts phones and keeps their streams alive, until `close` ends it with every connection
    async fn serve(self: Arc<Self>, run: u64, finder: Option<UdpSocket>, port: u16) {
        let mut tasks = JoinSet::new();
        if let Some(finder) = finder {
            tasks.spawn(self.clone().answer_finder(finder, port));
        }
        // A comment line now and then: phones and proxies keep an idle stream open
        let mut beat = tokio::time::interval_at(tokio::time::Instant::now() + self.tune.heartbeat, self.tune.heartbeat);
        loop {
            tokio::select! {
                phone = self.accept(run) => match phone {
                    // More than any home has: somebody holding connections open
                    Ok(_) if tasks.len() >= MAX_CONNECTIONS => {}
                    Ok((socket, from)) => {
                        tasks.spawn(self.clone().connection(run, socket, from.ip()));
                    }
                    // One phone's failed connect must not end the sharing
                    Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
                },
                Some(_) = tasks.join_next() => {}
                _ = beat.tick() => {
                    let st = self.lock();
                    if st.run == run {
                        st.push(": \n\n".into());
                    }
                }
            }
        }
    }

    async fn accept(&self, run: u64) -> std::io::Result<(TcpStream, std::net::SocketAddr)> {
        poll_fn(|cx| {
            let st = self.lock();
            match &st.listener {
                Some(l) if st.run == run => l.poll_accept(cx),
                // Closed: this task is being ended
                _ => Poll::Pending,
            }
        })
        .await
    }

    /// The phone app's question on the network: this PC's id, name and port, to the asker only
    async fn answer_finder(self: Arc<Self>, finder: UdpSocket, port: u16) {
        let mut buf = vec![0u8; 65536];
        loop {
            match finder.recv_from(&mut buf).await {
                Ok((n, from)) if buf[..n].starts_with(QUESTION) => {
                    let id = json(&self.lock().keys.id);
                    let name = json(&net::pc_name());
                    let answer = format!("{{\"id\":{id},\"name\":{name},\"oviora\":\"altyazi\",\"port\":{port},\"v\":1}}");
                    let _ = finder.send_to(answer.as_bytes(), from).await;
                }
                Ok(_) => {}
                // Windows reports an earlier answer nobody took as a receive error
                Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
            }
        }
    }

    async fn connection(self: Arc<Self>, run: u64, mut socket: TcpStream, ip: IpAddr) {
        let _ = socket.set_nodelay(true);
        let Ok(Some(request)) = tokio::time::timeout(self.tune.request_time, read_request(&mut socket)).await else {
            return;
        };
        match self.answer(run, &request, ip) {
            Answer::Reply(bytes) => {
                if socket.write_all(&bytes).await.is_ok() {
                    let _ = socket.shutdown().await;
                }
            }
            Answer::Stream(phone, mut lines) => {
                let (mut from_phone, mut to_phone) = socket.split();
                let write = async {
                    while let Some(line) = lines.recv().await {
                        if to_phone.write_all(line.as_bytes()).await.is_err() {
                            break;
                        }
                    }
                };
                // What a phone sends is ignored; its end of the connection closing ends the stream
                let read = async {
                    let mut buf = [0u8; 1024];
                    while matches!(from_phone.read(&mut buf).await, Ok(n) if n > 0) {}
                };
                tokio::select! {
                    _ = write => {}
                    _ = read => {}
                }
                drop(phone);
            }
            Answer::Nothing => {}
        }
    }

    fn answer(self: &Arc<Self>, run: u64, request: &[u8], ip: IpAddr) -> Answer {
        let reply = |status, kind, body: &str| Answer::Reply(response(status, kind, body));
        let Some((path, query)) = http::target(request) else {
            return reply("405 Method Not Allowed", "text/plain", "");
        };
        let mut st = self.lock();
        if st.run != run {
            return Answer::Nothing;
        }
        // The phone app pairs once with the code shown on this PC and keeps the key it gets
        if path == b"/eslestir" {
            if !st.pairing_allowed(ip) {
                return reply("429 Too Many Requests", "text/plain", "");
            }
            if !same(&query_value(query, "c"), st.keys.code.as_bytes()) {
                st.wrong_codes.entry(ip).or_default().push(now_ms());
                eprintln!("subtitle-screen: wrong pairing code");
                return reply("403 Forbidden", "text/plain", "");
            }
            st.wrong_codes.remove(&ip);
            eprintln!("subtitle-screen: phone paired");
            let (id, key, name) = (json(&st.keys.id), json(&st.keys.key), json(&net::pc_name()));
            return reply("200 OK", "application/json", &format!("{{\"id\":{id},\"k\":{key},\"name\":{name}}}"));
        }
        if !same(&query_value(query, "k"), st.keys.key.as_bytes()) {
            return reply("403 Forbidden", "text/plain; charset=utf-8", "Oviora");
        }
        match path {
            b"/" => {
                let translate = st.translate;
                drop(st);
                reply("200 OK", "text/html; charset=utf-8", &page(translate))
            }
            b"/olay" => {
                if st.streams.len() >= MAX_PHONES {
                    return reply("503 Service Unavailable", "text/plain", "");
                }
                let (lines, rx) = mpsc::unbounded_channel();
                // The line on screen now first
                let _ = lines.send(format!("{}{}", http::STREAM_HEAD, st.event()).into());
                let id = st.next_stream;
                st.next_stream += 1;
                st.streams.push((id, lines));
                eprintln!("subtitle-screen: phone connected ({} open)", st.streams.len());
                self.publish(&st);
                Answer::Stream(Phone { inner: self.clone(), id }, rx)
            }
            _ => reply("404 Not Found", "text/plain", ""),
        }
    }
}

/// Up to the empty line; `None`: too long, or the phone left
async fn read_request(socket: &mut TcpStream) -> Option<Vec<u8>> {
    let mut request = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let n = socket.read(&mut buf).await.ok().filter(|&n| n > 0)?;
        request.extend_from_slice(&buf[..n]);
        if request.len() > MAX_REQUEST {
            return None;
        }
        if request.windows(4).any(|w| w == b"\r\n\r\n") {
            return Some(request);
        }
    }
}

/// A browser's page (phones without the Oviora app). Translated words go into the HTML only, escaped
fn page(translate: fn(&str) -> String) -> String {
    let text = |s| html_escape(&translate(s));
    include_str!("page.html")
        .replace("\r\n", "\n")
        .replace("%WAIT%", &text("Altyazı bekleniyor…"))
        .replace("%FULL%", &text("Tam ekran"))
        .replace("%START%", &text("Başlat"))
}
